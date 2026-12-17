//! `openai_responses` adapter: `POST {base}/responses` (§7.1).
//!
//! §23.2 lists the Responses API as `[TBV]` for phase 1: the shapes below follow the
//! documented event names, and the golden fixtures in `tests/fixtures/` are the
//! contract this adapter is verified against. Live verification is recorded in
//! `STATUS.md` when an endpoint is available.

use std::collections::BTreeMap;

use dg_types::{
    Block, ChatRequest, Endpoint, ErrorClass, ModelError, ModelId, Opaque, Protocol, RawUsage,
    RemoteModel, Role, StopReason, StreamEvent,
};
use serde_json::{Value, json};

use crate::convert::{ToolNameMap, block_to_text_line, merge_patch, path_get_u64};
use crate::quirks::{self, join_url};

/// Responses path appended to the endpoint base URL.
const RESPONSES_PATH: &str = "/responses";

/// Builds the native request body.
pub fn build_body(ep: &Endpoint, req: &ChatRequest) -> Result<Value, ModelError> {
    let quirks = &ep.quirks;
    let mut names = ToolNameMap::new();
    let mut items: Vec<Value> = Vec::new();
    for message in &req.messages {
        match message.role {
            Role::User => {
                let mut content: Vec<Value> = Vec::new();
                for block in &message.blocks {
                    match block {
                        Block::ToolResult {
                            call_id,
                            content: parts,
                            is_error,
                        } => {
                            let mut text = crate::convert::blocks_to_text(parts);
                            if *is_error {
                                text = format!("ERROR: {text}");
                            }
                            items.push(json!({
                                "type": "function_call_output",
                                "call_id": call_id,
                                "output": text,
                            }));
                        }
                        other => {
                            if let Some(line) = block_to_text_line(other) {
                                content.push(json!({"type": "input_text", "text": line}));
                            }
                        }
                    }
                }
                if !content.is_empty() {
                    push_message(&mut items, "user", content, "input_text");
                }
            }
            Role::Assistant => {
                let mut content: Vec<Value> = Vec::new();
                for block in &message.blocks {
                    match block {
                        Block::Text { text, .. } => {
                            content.push(json!({"type": "output_text", "text": text}));
                        }
                        Block::ToolUse {
                            call_id,
                            name,
                            input,
                        } => items.push(json!({
                            "type": "function_call",
                            "call_id": call_id,
                            "name": names.native(name),
                            "arguments": serde_json::to_string(input).unwrap_or_else(|_| "{}".to_owned()),
                        })),
                        Block::Reasoning { text, opaque } => {
                            if let Some(opaque) = opaque {
                                let mut item = opaque.data.clone();
                                if !item.is_object() {
                                    item = json!({});
                                }
                                item["type"] = json!("reasoning");
                                if let Some(text) = text
                                    && item.get("summary").is_none()
                                {
                                    item["summary"] =
                                        json!([{"type": "summary_text", "text": text}]);
                                }
                                items.push(item);
                            }
                        }
                        other => {
                            if let Some(line) = block_to_text_line(other) {
                                content.push(json!({"type": "output_text", "text": line}));
                            }
                        }
                    }
                }
                if !content.is_empty() {
                    push_message(&mut items, "assistant", content, "output_text");
                }
            }
        }
    }

    let mut body = json!({"model": req.model, "input": Value::Array(items), "stream": true});
    if !req.system.is_empty() {
        body["instructions"] = json!(req.system.join("\n\n"));
    }
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": names.native(&tool.name),
                    "description": tool.description,
                    "parameters": tool.json_schema,
                })
            })
            .collect();
        body["tools"] = Value::Array(tools);
    }
    if let Some(max) = req.max_output {
        body["max_output_tokens"] = json!(max);
    }
    if let Some(temperature) = req.temperature {
        body["temperature"] = json!(temperature);
    }

    merge_patch(&mut body, &req.extra);
    crate::convert::remove_keys(&mut body, &quirks::dropped_params(quirks));
    Ok(body)
}

/// Streaming endpoint URL.
#[must_use]
pub fn stream_url(ep: &Endpoint, _req: &ChatRequest) -> String {
    join_url(&ep.base_url, RESPONSES_PATH)
}

/// Model-listing URL (§7.3, same `/models` endpoint as chat).
#[must_use]
pub fn models_url(ep: &Endpoint) -> String {
    join_url(&ep.base_url, &quirks::models_path(&ep.quirks))
}

/// Parses a model list response.
#[must_use]
pub fn parse_models(value: &Value) -> Vec<RemoteModel> {
    crate::openai_chat::parse_models(value)
}

/// Appends a message item, merging consecutive same-role items (§6.6).
fn push_message(out: &mut Vec<Value>, role: &str, content: Vec<Value>, part_type: &str) {
    let mergeable = out.last().is_some_and(|last| {
        last.get("role").and_then(Value::as_str) == Some(role)
            && last.get("type").is_none()
            && last
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|parts| {
                    parts
                        .first()
                        .and_then(|p| p.get("type"))
                        .and_then(Value::as_str)
                        == Some(part_type)
                })
    });
    if mergeable {
        let last = out.last_mut().expect("checked above");
        if let Some(existing) = last.get_mut("content").and_then(Value::as_array_mut) {
            existing.extend(content);
        }
    } else {
        out.push(json!({"role": role, "content": Value::Array(content)}));
    }
}

/// Incremental stream decoder.
pub struct Decoder {
    names: ToolNameMap,
    endpoint_id: dg_types::EndpointId,
    model_id: ModelId,
    usage: RawUsage,
    stop: Option<StopReason>,
    indexes: BTreeMap<u32, String>,
    reasoning_items: BTreeMap<u32, Value>,
    saw_tool_call: bool,
    done: bool,
}

impl Decoder {
    /// Creates a decoder for one stream.
    #[must_use]
    pub fn new(ep: &Endpoint, req: &ChatRequest) -> Self {
        let mut names = ToolNameMap::new();
        for tool in &req.tools {
            names.native(&tool.name);
        }
        Self {
            names,
            endpoint_id: ep.id.clone(),
            model_id: ModelId::new(req.model.clone()),
            usage: RawUsage::default(),
            stop: None,
            indexes: BTreeMap::new(),
            reasoning_items: BTreeMap::new(),
            saw_tool_call: false,
            done: false,
        }
    }

    /// Handles one SSE event (name plus data).
    pub fn handle(&mut self, event: &str, data: &str) -> Vec<Result<StreamEvent, ModelError>> {
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return Vec::new();
        };
        let kind = if event.is_empty() {
            value.get("type").and_then(Value::as_str).unwrap_or("")
        } else {
            event
        };
        match kind {
            "response.output_text.delta" | "response.refusal.delta" => value
                .get("delta")
                .and_then(Value::as_str)
                .map_or_else(Vec::new, |delta| {
                    vec![Ok(StreamEvent::TextDelta(delta.to_owned()))]
                }),
            "response.reasoning_summary_text.delta"
            | "response.reasoning_text.delta"
            | "response.reasoning.delta" => value
                .get("delta")
                .and_then(Value::as_str)
                .map_or_else(Vec::new, |delta| {
                    vec![Ok(StreamEvent::ReasoningDelta(delta.to_owned()))]
                }),
            "response.output_item.added" | "response.output_item.done" => {
                self.output_item(kind, &value)
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let index = value
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                value
                    .get("delta")
                    .and_then(Value::as_str)
                    .map_or_else(Vec::new, |delta| {
                        vec![Ok(StreamEvent::ToolCallArgsDelta {
                            index,
                            fragment: delta.to_owned(),
                        })]
                    })
            }
            "response.completed" | "response.incomplete" => {
                let mut out = Vec::new();
                if let Some(usage) = value.pointer("/response/usage") {
                    self.usage = usage_from(usage);
                    out.push(Ok(StreamEvent::Usage(self.usage)));
                }
                self.stop = Some(if self.saw_tool_call {
                    StopReason::ToolUse
                } else if kind == "response.incomplete" {
                    StopReason::MaxTokens
                } else {
                    StopReason::EndTurn
                });
                out.extend(self.finish());
                out
            }
            "response.failed" => {
                let message = value
                    .pointer("/response/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("response failed");
                vec![Err(ModelError::new(
                    ErrorClass::Unknown,
                    message.to_owned(),
                ))]
            }
            "error" => {
                let message = value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("stream error");
                vec![Err(ModelError::new(
                    ErrorClass::Unknown,
                    message.to_owned(),
                ))]
            }
            _ => Vec::new(),
        }
    }

    fn output_item(&mut self, kind: &str, value: &Value) -> Vec<Result<StreamEvent, ModelError>> {
        let index = value
            .get("output_index")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        let item = value.get("item").cloned().unwrap_or(json!({}));
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        let mut out = Vec::new();
        match (item_type, kind) {
            ("function_call", "response.output_item.added") => {
                let call_id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .map_or_else(crate::convert::synthetic_call_id, ToOwned::to_owned);
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                self.indexes.insert(index, call_id.clone());
                self.saw_tool_call = true;
                out.push(Ok(StreamEvent::ToolCallStart {
                    index,
                    call_id,
                    name: self.names.canonical(&name),
                }));
            }
            ("function_call", _) => {
                out.push(Ok(StreamEvent::ToolCallEnd { index }));
            }
            ("reasoning", _) => {
                let encrypted = item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let summary = item.get("summary").cloned();
                if kind == "response.output_item.done" {
                    if let Some(id) = id.clone() {
                        let mut data = json!({"id": id});
                        if let Some(encrypted) = encrypted {
                            data["encrypted_content"] = json!(encrypted);
                        }
                        if let Some(summary) = self.reasoning_items.remove(&index).or(summary) {
                            data["summary"] = summary;
                        }
                        out.push(Ok(StreamEvent::ReasoningOpaque(Opaque {
                            endpoint_id: self.endpoint_id.clone(),
                            model_id: self.model_id.clone(),
                            protocol: Protocol::OpenaiResponses,
                            data,
                        })));
                    }
                } else if let Some(summary) = summary {
                    self.reasoning_items.insert(index, summary);
                }
            }
            _ => {}
        }
        out
    }

    /// Flushes end-of-stream state.
    pub fn finish(&mut self) -> Vec<Result<StreamEvent, ModelError>> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        let mut out = Vec::new();
        for (index, _) in std::mem::take(&mut self.indexes) {
            out.push(Ok(StreamEvent::ToolCallEnd { index }));
        }
        out.push(Ok(StreamEvent::Done {
            stop: self.stop.clone().unwrap_or(StopReason::EndTurn),
        }));
        out
    }
}

/// Normalizes a Responses usage object (§7.5).
#[must_use]
pub fn usage_from(value: &Value) -> RawUsage {
    let input = path_get_u64(value, "input_tokens").unwrap_or(0);
    let cached = path_get_u64(value, "input_tokens_details.cached_tokens").unwrap_or(0);
    let output = path_get_u64(value, "output_tokens").unwrap_or(0);
    let reasoning = path_get_u64(value, "output_tokens_details.reasoning_tokens").unwrap_or(0);
    RawUsage {
        input_uncached: input.saturating_sub(cached),
        cache_read: cached,
        cache_write: 0,
        output,
        reasoning,
    }
}
