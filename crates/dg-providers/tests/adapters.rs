//! Golden-fixture tests for the four protocol adapters (§20.4).
//!
//! Each fixture is a recorded SSE body; it is fed through the SSE parser and the
//! protocol decoder in deliberately awkward chunks so chunk boundaries inside lines
//! and inside UTF-8 sequences are exercised too.

use std::time::Duration;

use dg_providers::stream::decode_chunks;
use dg_providers::{anthropic, gemini, openai_chat, openai_responses};
use dg_types::{
    Block, ChatRequest, Effort, Endpoint, Message, ModelId, Protocol, Quirks, RawUsage, Role,
    StopReason, TextKind, ToolSpec,
};

fn endpoint(protocol: Protocol, quirks: Quirks) -> Endpoint {
    Endpoint {
        id: dg_types::EndpointId::new("01HQTESTENDPOINT0000000000"),
        name: "test".to_owned(),
        protocol,
        base_url: "https://api.example.test".to_owned(),
        headers: serde_json::json!({}),
        quirks,
        enabled: true,
    }
}

fn tool(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.to_owned(),
        description: format!("{name} tool"),
        json_schema: serde_json::json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
            "additionalProperties": false
        }),
        concurrency: dg_types::Concurrency::Parallel,
        default_timeout_s: 10,
    }
}

fn request(protocol: Protocol) -> ChatRequest {
    let mut req = ChatRequest::new(match protocol {
        Protocol::Gemini => "gemini-3.5-flash-lite",
        Protocol::Anthropic => "claude-haiku-5-5",
        Protocol::OpenaiResponses => "gpt-5.1-mini",
        Protocol::OpenaiChat => "deepseek-v4-flash",
    });
    req.system = vec!["You are DigitalGhost.".to_owned()];
    req.tools = vec![
        tool("read_file"),
        tool("list_dir"),
        tool("glob"),
        tool("shell_run"),
    ];
    req.messages = vec![
        Message::user_text("Please inspect the project."),
        Message {
            id: 0,
            role: Role::Assistant,
            blocks: vec![Block::ToolUse {
                call_id: "call_prev".to_owned(),
                name: "read_file".to_owned(),
                input: serde_json::json!({"path": "src/app.py"}),
            }],
            state: dg_types::MsgState::Complete,
        },
        Message {
            id: 0,
            role: Role::User,
            blocks: vec![Block::ToolResult {
                call_id: "call_prev".to_owned(),
                content: vec![Block::text("print('hi')")],
                is_error: false,
            }],
            state: dg_types::MsgState::Complete,
        },
    ];
    req
}

fn fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(&path).unwrap_or_else(|e| panic!("read fixture {path}: {e}"))
}

/// Splits raw bytes into small chunks to force parser boundary handling.
fn chunked(bytes: &[u8], size: usize) -> Vec<Vec<u8>> {
    bytes.chunks(size.max(1)).map(<[u8]>::to_vec).collect()
}

#[tokio::test]
async fn openai_chat_fixture_assembles_text_reasoning_tool_call_and_usage() {
    let ep = endpoint(Protocol::OpenaiChat, Quirks::default());
    let req = request(Protocol::OpenaiChat);
    let assembled = decode_chunks(
        Protocol::OpenaiChat,
        &ep,
        &req,
        chunked(&fixture("openai_chat.sse"), 7),
        Duration::from_secs(5),
    )
    .await
    .expect("fixture decodes");

    assert_eq!(assembled.text, "Reading the file.");
    assert_eq!(
        assembled.reasoning.as_deref(),
        Some("Let me think about it")
    );
    assert_eq!(assembled.tool_calls.len(), 1);
    let call = &assembled.tool_calls[0];
    assert_eq!(call.call_id, "call_abc123");
    assert_eq!(call.name, "read_file");
    assert_eq!(call.arguments["path"], "src/app.py");
    assert_eq!(call.arguments["offset"], 1);
    assert!(!call.invalid_args);
    assert_eq!(
        assembled.usage,
        Some(RawUsage {
            input_uncached: 400,
            cache_read: 800,
            cache_write: 0,
            output: 150,
            reasoning: 40,
        })
    );
    assert_eq!(assembled.stop, StopReason::ToolUse);
}

#[tokio::test]
async fn anthropic_fixture_replays_thinking_signature_and_tool_input() {
    let ep = endpoint(Protocol::Anthropic, Quirks::default());
    let req = request(Protocol::Anthropic);
    let assembled = decode_chunks(
        Protocol::Anthropic,
        &ep,
        &req,
        chunked(&fixture("anthropic.sse"), 11),
        Duration::from_secs(5),
    )
    .await
    .expect("fixture decodes");

    assert_eq!(assembled.text, "Listing the directory now.");
    assert_eq!(
        assembled.reasoning.as_deref(),
        Some("The user wants the file listings.")
    );
    assert_eq!(assembled.opaques.len(), 1);
    let opaque = &assembled.opaques[0];
    assert_eq!(opaque.protocol, Protocol::Anthropic);
    assert_eq!(opaque.data["signature"], "sig-abc");
    assert_eq!(opaque.data["thinking"], "The user wants the file listings.");
    assert_eq!(assembled.tool_calls.len(), 1);
    assert_eq!(assembled.tool_calls[0].call_id, "toolu_1");
    assert_eq!(assembled.tool_calls[0].name, "list_dir");
    assert_eq!(assembled.tool_calls[0].arguments["path"], "src");
    assert_eq!(
        assembled.usage,
        Some(RawUsage {
            input_uncached: 1000,
            cache_read: 600,
            cache_write: 100,
            output: 210,
            reasoning: 0,
        })
    );
    assert_eq!(assembled.stop, StopReason::ToolUse);
}

#[tokio::test]
async fn anthropic_router_without_signature_delta_emits_no_opaque() {
    // 0-B recorded that the user's router never sends `signature_delta`; the decoder
    // must still finish cleanly (§23.6).
    let body = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"hmm\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let ep = endpoint(Protocol::Anthropic, Quirks::default());
    let req = request(Protocol::Anthropic);
    let assembled = decode_chunks(
        Protocol::Anthropic,
        &ep,
        &req,
        chunked(body.as_bytes(), 13),
        Duration::from_secs(5),
    )
    .await
    .expect("decodes");
    assert_eq!(assembled.reasoning.as_deref(), Some("hmm"));
    assert!(assembled.opaques.is_empty());
    assert_eq!(assembled.stop, StopReason::EndTurn);
    assert_eq!(assembled.usage.map(|u| u.output), Some(5));
}

#[tokio::test]
async fn gemini_fixture_maps_thought_signature_and_function_call() {
    let ep = endpoint(Protocol::Gemini, Quirks::default());
    let req = request(Protocol::Gemini);
    let assembled = decode_chunks(
        Protocol::Gemini,
        &ep,
        &req,
        chunked(&fixture("gemini.sse"), 5),
        Duration::from_secs(5),
    )
    .await
    .expect("fixture decodes");

    assert!(
        assembled
            .reasoning
            .as_deref()
            .unwrap_or_default()
            .contains("signature part")
    );
    assert_eq!(assembled.text, "Checking the repo");
    assert_eq!(assembled.opaques.len(), 1);
    assert_eq!(assembled.opaques[0].protocol, Protocol::Gemini);
    assert_eq!(assembled.opaques[0].data["thoughtSignature"], "Chkhandling");
    assert_eq!(assembled.tool_calls.len(), 1);
    assert_eq!(assembled.tool_calls[0].name, "glob");
    assert_eq!(assembled.tool_calls[0].arguments["pattern"], "**/*.rs");
    assert!(assembled.tool_calls[0].call_id.starts_with("call_"));
    assert_eq!(
        assembled.usage,
        Some(RawUsage {
            input_uncached: 100,
            cache_read: 20,
            cache_write: 0,
            output: 26,
            reasoning: 8,
        })
    );
    assert_eq!(assembled.stop, StopReason::ToolUse);
}

#[tokio::test]
async fn openai_responses_fixture_assembles_text_reasoning_item_and_tool_call() {
    let ep = endpoint(Protocol::OpenaiResponses, Quirks::default());
    let req = request(Protocol::OpenaiResponses);
    let assembled = decode_chunks(
        Protocol::OpenaiResponses,
        &ep,
        &req,
        chunked(&fixture("openai_responses.sse"), 9),
        Duration::from_secs(5),
    )
    .await
    .expect("fixture decodes");

    assert_eq!(assembled.text, "Running the test suite.");
    assert_eq!(
        assembled.reasoning.as_deref(),
        Some("Need to check the tests first.")
    );
    assert_eq!(assembled.opaques.len(), 1);
    assert_eq!(assembled.opaques[0].protocol, Protocol::OpenaiResponses);
    assert_eq!(assembled.opaques[0].data["encrypted_content"], "enc-xyz");
    assert_eq!(assembled.tool_calls.len(), 1);
    assert_eq!(assembled.tool_calls[0].call_id, "call_1");
    assert_eq!(assembled.tool_calls[0].name, "shell_run");
    assert_eq!(assembled.tool_calls[0].arguments["command"], "cargo test");
    assert_eq!(
        assembled.usage,
        Some(RawUsage {
            input_uncached: 600,
            cache_read: 300,
            cache_write: 0,
            output: 120,
            reasoning: 25,
        })
    );
    assert_eq!(assembled.stop, StopReason::ToolUse);
}

#[tokio::test]
async fn malformed_tool_arguments_are_flagged_not_fatal() {
    let body = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c9\",",
        "\"function\":{\"name\":\"read_file\",\"arguments\":\"{oops\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let ep = endpoint(Protocol::OpenaiChat, Quirks::default());
    let req = request(Protocol::OpenaiChat);
    let assembled = decode_chunks(
        Protocol::OpenaiChat,
        &ep,
        &req,
        vec![body.as_bytes().to_vec()],
        Duration::from_secs(5),
    )
    .await
    .expect("decodes");
    assert_eq!(assembled.tool_calls.len(), 1);
    assert!(assembled.tool_calls[0].invalid_args);
    assert_eq!(assembled.tool_calls[0].raw_arguments, "{oops");
    assert_eq!(assembled.tool_calls[0].arguments, serde_json::Value::Null);
}

#[test]
fn openai_chat_body_uses_tool_messages_and_merges_same_role_messages() {
    let ep = endpoint(Protocol::OpenaiChat, Quirks::default());
    let mut req = request(Protocol::OpenaiChat);
    req.messages
        .insert(1, Message::user_text("Second thought."));
    req.effort = Some(Effort::High);
    req.max_output = Some(1234);
    let body = openai_chat::build_body(&ep, &req).expect("body");

    let messages = body["messages"].as_array().expect("messages");
    assert_eq!(messages[0]["role"], "system");
    // Consecutive user messages are merged (§6.6).
    assert_eq!(messages[1]["role"], "user");
    assert!(
        messages[1]["content"]
            .as_str()
            .expect("text content")
            .contains("Second thought.")
    );
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(
        messages[2]["tool_calls"][0]["function"]["name"],
        "read_file"
    );
    assert_eq!(messages[3]["role"], "tool");
    assert_eq!(messages[3]["tool_call_id"], "call_prev");
    assert_eq!(body["max_tokens"], 1234);
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
}

#[test]
fn anthropic_body_raises_max_tokens_above_the_thinking_budget() {
    let ep = endpoint(Protocol::Anthropic, Quirks::default());
    let mut req = request(Protocol::Anthropic);
    req.effort = Some(Effort::High);
    req.max_output = Some(4096);
    req.temperature = Some(0.7);
    req.cache.breakpoints = true;
    // Effort patch is applied by the executor into `extra` (§7.2).
    req.extra = anthropic_effort_patch(Effort::High);
    let body = anthropic::build_body(&ep, &req).expect("body");

    assert_eq!(body["thinking"]["budget_tokens"], 16384);
    assert_eq!(body["max_tokens"], 16384 + 1024);
    assert!(
        body.get("temperature").is_none(),
        "temperature is dropped with thinking"
    );
    // Cache breakpoints on the system block and on the last message block (§6.4).
    assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
    let messages = body["messages"].as_array().expect("messages");
    let last = messages.last().expect("last message");
    let blocks = last["content"].as_array().expect("blocks");
    assert_eq!(blocks[0]["type"], "tool_result");
    assert_eq!(blocks[0]["tool_use_id"], "call_prev");
    assert_eq!(blocks[0]["cache_control"]["type"], "ephemeral");
    // Tool results stay in a user message and the assistant keeps a tool_use block.
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"][0]["type"], "tool_use");
}

fn anthropic_effort_patch(effort: Effort) -> serde_json::Value {
    let mut extra = serde_json::json!({});
    dg_providers::convert::merge_patch(
        &mut extra,
        &Protocol::Anthropic.default_effort_map()[effort.as_str()],
    );
    extra
}

#[test]
fn gemini_body_references_function_names_for_results() {
    let ep = endpoint(Protocol::Gemini, Quirks::default());
    let req = request(Protocol::Gemini);
    let body = gemini::build_body(&ep, &req).expect("body");
    let contents = body["contents"].as_array().expect("contents");
    assert_eq!(contents[1]["role"], "model");
    assert_eq!(contents[1]["parts"][0]["functionCall"]["name"], "read_file");
    let tool_result = &contents[2]["parts"][0]["functionResponse"];
    assert_eq!(tool_result["name"], "read_file");
    assert_eq!(tool_result["response"]["result"], "print('hi')");
    assert_eq!(contents[2]["role"], "user");
    assert_eq!(
        body["systemInstruction"]["parts"][0]["text"],
        "You are DigitalGhost."
    );
    assert_eq!(
        body["tools"][0]["functionDeclarations"][0]["name"],
        "read_file"
    );
}

#[test]
fn gemini_body_replays_thought_signature() {
    let ep = endpoint(Protocol::Gemini, Quirks::default());
    let mut req = request(Protocol::Gemini);
    req.messages = vec![Message {
        id: 0,
        role: Role::Assistant,
        blocks: vec![Block::Reasoning {
            text: Some("thinking here".to_owned()),
            opaque: Some(dg_types::Opaque {
                endpoint_id: ep.id.clone(),
                model_id: ModelId::new("gemini-3.5-flash-lite"),
                protocol: Protocol::Gemini,
                data: serde_json::json!({
                    "thoughtSignature": "sig-1",
                    "part": {"thought": true, "text": "thinking here"}
                }),
            }),
        }],
        state: dg_types::MsgState::Complete,
    }];
    let body = gemini::build_body(&ep, &req).expect("body");
    let part = &body["contents"][0]["parts"][0];
    assert_eq!(part["thought"], true);
    assert_eq!(part["thoughtSignature"], "sig-1");
    assert_eq!(part["text"], "thinking here");
}

#[test]
fn openai_responses_body_emits_function_call_items() {
    let ep = endpoint(Protocol::OpenaiResponses, Quirks::default());
    let req = request(Protocol::OpenaiResponses);
    let body = openai_responses::build_body(&ep, &req).expect("body");
    let input = body["input"].as_array().expect("input");
    assert_eq!(input[0]["role"], "user");
    assert_eq!(input[1]["type"], "function_call");
    assert_eq!(input[1]["call_id"], "call_prev");
    assert_eq!(input[2]["type"], "function_call_output");
    assert_eq!(input[2]["output"], "print('hi')");
    assert_eq!(body["instructions"], "You are DigitalGhost.");
    assert_eq!(body["tools"][0]["type"], "function");
}

#[test]
fn quirks_drop_learned_params_before_sending() {
    let quirks = Quirks {
        drop_params: vec!["temperature".to_owned()],
        learned_drop: vec!["parallel_tool_calls".to_owned()],
        auth: Some("query:key".to_owned()),
        ..Quirks::default()
    };
    let ep = endpoint(Protocol::OpenaiChat, quirks);
    let mut req = request(Protocol::OpenaiChat);
    req.temperature = Some(0.5);
    let body = openai_chat::build_body(&ep, &req).expect("body");
    assert!(body.get("temperature").is_none());
    assert!(body.get("parallel_tool_calls").is_none());
}

#[test]
fn text_kind_summary_blocks_survive_conversion() {
    let ep = endpoint(Protocol::OpenaiChat, Quirks::default());
    let mut req = request(Protocol::OpenaiChat);
    req.messages = vec![
        Message {
            id: 0,
            role: Role::User,
            blocks: vec![Block::Text {
                text: "Summary of the session so far".to_owned(),
                kind: TextKind::Summary,
            }],
            state: dg_types::MsgState::Complete,
        },
        Message::user_text("next question"),
    ];
    let body = openai_chat::build_body(&ep, &req).expect("body");
    let messages = body["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2, "system + merged user");
    assert!(
        messages[1]["content"]
            .as_str()
            .expect("text")
            .contains("Summary of the session so far")
    );
}

/// §21 #13d — across all four protocols, `Summary + user`, `interrupted + user`, and
/// `reminder after ToolResult` never produce consecutive same-role messages.
#[test]
fn role_merging_has_no_consecutive_same_role_across_all_protocols() {
    fn assert_no_consecutive_roles(label: &str, roles: &[&str]) {
        for pair in roles.windows(2) {
            assert_ne!(
                pair[0], pair[1],
                "{label}: found consecutive role {:?} in {roles:?}",
                pair[0]
            );
        }
    }

    let cases: Vec<(&str, Vec<Message>)> = vec![
        (
            "summary_plus_user",
            vec![
                Message {
                    id: 0,
                    role: Role::User,
                    blocks: vec![Block::Text {
                        text: "SUMMARY-TEXT".to_owned(),
                        kind: TextKind::Summary,
                    }],
                    state: dg_types::MsgState::Complete,
                },
                Message::user_text("follow up"),
            ],
        ),
        (
            "interrupted_plus_user",
            vec![
                Message::user_text("first question"),
                Message {
                    id: 0,
                    role: Role::Assistant,
                    blocks: vec![Block::text("partial reply")],
                    state: dg_types::MsgState::Interrupted,
                },
                Message::user_text("continue please"),
            ],
        ),
        (
            "reminder_after_tool_result",
            vec![
                Message::user_text("inspect"),
                Message {
                    id: 0,
                    role: Role::Assistant,
                    blocks: vec![Block::ToolUse {
                        call_id: "c1".to_owned(),
                        name: "read_file".to_owned(),
                        input: serde_json::json!({"path": "a.txt"}),
                    }],
                    state: dg_types::MsgState::Complete,
                },
                Message {
                    id: 0,
                    role: Role::User,
                    blocks: vec![Block::ToolResult {
                        call_id: "c1".to_owned(),
                        content: vec![Block::text("hello")],
                        is_error: false,
                    }],
                    state: dg_types::MsgState::Complete,
                },
                Message {
                    id: 0,
                    role: Role::User,
                    blocks: vec![Block::Text {
                        text: "REMINDER: file changed".to_owned(),
                        kind: TextKind::Reminder,
                    }],
                    state: dg_types::MsgState::Complete,
                },
            ],
        ),
    ];

    for (case_name, messages) in cases {
        for protocol in [
            Protocol::OpenaiChat,
            Protocol::Anthropic,
            Protocol::Gemini,
            Protocol::OpenaiResponses,
        ] {
            let ep = endpoint(protocol, Quirks::default());
            let mut req = request(protocol);
            req.messages = messages.clone();
            let label = format!("{case_name}/{protocol:?}");
            match protocol {
                Protocol::OpenaiChat => {
                    let body = openai_chat::build_body(&ep, &req).expect("openai_chat body");
                    let roles: Vec<&str> = body["messages"]
                        .as_array()
                        .expect("messages")
                        .iter()
                        .filter_map(|m| m["role"].as_str())
                        .collect();
                    assert_no_consecutive_roles(&label, &roles);
                }
                Protocol::Anthropic => {
                    let body = anthropic::build_body(&ep, &req).expect("anthropic body");
                    let roles: Vec<&str> = body["messages"]
                        .as_array()
                        .expect("messages")
                        .iter()
                        .filter_map(|m| m["role"].as_str())
                        .collect();
                    assert_no_consecutive_roles(&label, &roles);
                }
                Protocol::Gemini => {
                    let body = gemini::build_body(&ep, &req).expect("gemini body");
                    let roles: Vec<&str> = body["contents"]
                        .as_array()
                        .expect("contents")
                        .iter()
                        .filter_map(|m| m["role"].as_str())
                        .collect();
                    assert_no_consecutive_roles(&label, &roles);
                }
                Protocol::OpenaiResponses => {
                    let body =
                        openai_responses::build_body(&ep, &req).expect("openai_responses body");
                    let roles: Vec<&str> = body["input"]
                        .as_array()
                        .expect("input")
                        .iter()
                        .filter_map(|m| m["role"].as_str().or_else(|| m["type"].as_str()))
                        .collect();
                    assert_no_consecutive_roles(&label, &roles);
                }
            }
        }
    }
}
