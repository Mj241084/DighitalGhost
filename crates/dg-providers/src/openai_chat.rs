//! `openai_chat` adapter: `POST {base}/chat/completions` (§7.1, §7.2).

use dg_types::{
    Block, ChatRequest, Endpoint, ErrorClass, ModelError, RawUsage, RemoteModel, Role, StopReason,
    StreamEvent, ToolSpec,
};
use serde_json::{Value, json};

use crate::convert::{
    ToolNameMap, block_to_text_line, merge_patch, path_get_u64, synthetic_call_id,
};
use crate::quirks::{self, join_url};

/// Request path appended to the endpoint base URL.
const CHAT_PATH: &str = "/chat/completions";

/// Builds the native request body.
pub fn build_body(ep: &Endpoint, req: &ChatRequest) -> Result<Value, ModelError> {
    let quirks = &ep.quirks;
    let mut names = ToolNameMap::new();
    let mut messages: Vec<Value> = Vec::new();
    if !req.system.is_empty() {
        let role = quirks
            .system_role
            .clone()
            .unwrap_or_else(|| "system".to_owned());
        messages.push(json!({"role": role, "content": req.system.join("\n\n")}));
    }
    messages.extend(convert_messages(req, &mut names));

    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "stream": true,
    });
    if quirks.stream_usage.unwrap_or(true) {
        body["stream_options"] = json!({"include_usage": true});
    }
    if !req.tools.is_empty() {
        body["tools"] = tools_json(&req.tools, &mut names);
    }
    if let Some(max) = req.max_output {
        let field = quirks
            .max_tokens_field
            .clone()
            .unwrap_or_else(|| "max_tokens".to_owned());
        body[field.as_str()] = json!(max);
    }
    if let Some(temperature) = req.temperature {
        body["temperature"] = json!(temperature);
    }
    if let Some(parallel) = quirks.parallel_tool_calls {
        body["parallel_tool_calls"] = json!(parallel);
    }
    merge_patch(&mut body, &req.extra);
    crate::convert::remove_keys(&mut body, &quirks::dropped_params(quirks));
    Ok(body)
}

/// Streaming endpoint URL.
#[must_use]
pub fn stream_url(ep: &Endpoint, _req: &ChatRequest) -> String {
    join_url(&ep.base_url, CHAT_PATH)
}

/// Model-listing URL (§7.3).
#[must_use]
pub fn models_url(ep: &Endpoint) -> String {
    join_url(&ep.base_url, &quirks::models_path(&ep.quirks))
}

/// Parses a model list response (`data[].id`).
#[must_use]
pub fn parse_models(value: &Value) -> Vec<RemoteModel> {
    value
        .get("data")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("id").and_then(Value::as_str))
                .map(|id| RemoteModel {
                    remote_id: id.to_owned(),
                    display_name: None,
                    context_window: None,
                    max_output: None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn tools_json(tools: &[ToolSpec], names: &mut ToolNameMap) -> Value {
    Value::Array(
        tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": names.native(&tool.name),
                        "description": tool.description,
                        "parameters": tool.json_schema,
                    }
                })
            })
            .collect(),
    )
}

/// Canonical → native message conversion, merging consecutive same-role messages
/// (§6.6: merging is each adapter's explicit job).
fn convert_messages(req: &ChatRequest, names: &mut ToolNameMap) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for message in &req.messages {
        match message.role {
            Role::Assistant => {
                let mut content = String::new();
                let mut tool_calls = Vec::new();
                for block in &message.blocks {
                    match block {
                        Block::ToolUse {
                            call_id,
                            name,
                            input,
                        } => tool_calls.push(json!({
                            "id": call_id,
                            "type": "function",
                            "function": {
                                "name": names.native(name),
                                "arguments": serde_json::to_string(input).unwrap_or_else(|_| "{}".to_owned()),
                            }
                        })),
                        // §6.2: reasoning text is display-only and never replayed.
                        Block::Reasoning { .. } | Block::ToolResult { .. } => {}
                        other => {
                            if let Some(line) = block_to_text_line(other) {
                                push_line(&mut content, &line);
                            }
                        }
                    }
                }
                if tool_calls.is_empty() {
                    if !content.is_empty() {
                        push_text_message(&mut out, "assistant", &content);
                    }
                } else {
                    out.push(json!({
                        "role": "assistant",
                        "content": if content.is_empty() { Value::Null } else { json!(content) },
                        "tool_calls": tool_calls,
                    }));
                }
            }
            Role::User => {
                let mut text = String::new();
                let mut tool_messages = Vec::new();
                for block in &message.blocks {
                    match block {
                        Block::ToolResult {
                            call_id,
                            content,
                            is_error,
                        } => {
                            let mut body = crate::convert::blocks_to_text(content);
                            if body.is_empty() {
                                body = if *is_error {
                                    "(tool error)".to_owned()
                                } else {
                                    "(empty result)".to_owned()
                                };
                            }
                            tool_messages.push(json!({
                                "role": "tool",
                                "tool_call_id": call_id,
                                "content": body,
                            }));
                        }
                        other => {
                            if let Some(line) = block_to_text_line(other) {
                                push_line(&mut text, &line);
                            }
                        }
                    }
                }
                // Tool results must directly follow the assistant tool_calls message.
                out.extend(tool_messages);
                if !text.is_empty() {
                    push_text_message(&mut out, "user", &text);
                }
            }
        }
    }
    out
}

fn push_line(target: &mut String, line: &str) {
    if !target.is_empty() {
        target.push('\n');
    }
    target.push_str(line);
}

fn push_text_message(out: &mut Vec<Value>, role: &str, text: &str) {
    let mergeable = out.last().is_some_and(|last| {
        last.get("role").and_then(Value::as_str) == Some(role)
            && last.get("tool_calls").is_none()
            && last.get("content").is_some_and(Value::is_string)
    });
    if mergeable {
        let last = out.last_mut().expect("checked above");
        let existing = last
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        last["content"] = json!(format!("{existing}\n\n{text}"));
    } else {
        out.push(json!({"role": role, "content": text}));
    }
}

/// Incremental stream decoder.
pub struct Decoder {
    names: ToolNameMap,
    quirks: dg_types::Quirks,
    usage: RawUsage,
    stop: Option<StopReason>,
    tool_indexes: Vec<u32>,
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
            quirks: ep.quirks.clone(),
            usage: RawUsage::default(),
            stop: None,
            tool_indexes: Vec::new(),
            done: false,
        }
    }

    /// Handles one SSE payload.
    pub fn handle(&mut self, data: &str) -> Vec<Result<StreamEvent, ModelError>> {
        if data.trim() == "[DONE]" {
            return self.finish();
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            // Keep-alives and router noise are ignored rather than failing the call.
            return Vec::new();
        };
        if let Some(error) = value.get("error") {
            return vec![Err(error_from_value(error))];
        }
        let mut out = Vec::new();
        let choice = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first());
        if let Some(choice) = choice {
            if let Some(delta) = choice.get("delta") {
                self.handle_delta(delta, &mut out);
            }
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                self.stop = Some(stop_reason(reason));
                for index in std::mem::take(&mut self.tool_indexes) {
                    out.push(Ok(StreamEvent::ToolCallEnd { index }));
                }
            }
        }
        if let Some(usage) = value.get("usage").filter(|u| u.is_object()) {
            self.usage = usage_from(usage, &self.quirks);
            out.push(Ok(StreamEvent::Usage(self.usage)));
        }
        out
    }

    fn handle_delta(&mut self, delta: &Value, out: &mut Vec<Result<StreamEvent, ModelError>>) {
        if let Some(text) = delta.get("content").and_then(Value::as_str)
            && !text.is_empty()
        {
            out.push(Ok(StreamEvent::TextDelta(text.to_owned())));
        }
        let reasoning_field = self
            .quirks
            .reasoning_field
            .clone()
            .unwrap_or_else(|| "reasoning_content".to_owned());
        let reasoning = delta
            .get(&reasoning_field)
            .and_then(Value::as_str)
            .or_else(|| delta.get("reasoning").and_then(Value::as_str));
        if let Some(text) = reasoning
            && !text.is_empty()
        {
            out.push(Ok(StreamEvent::ReasoningDelta(text.to_owned())));
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (position, call) in calls.iter().enumerate() {
                let index = call
                    .get("index")
                    .and_then(Value::as_u64)
                    .unwrap_or(position as u64) as u32;
                let function = call.get("function").cloned().unwrap_or(json!({}));
                let name = function.get("name").and_then(Value::as_str).unwrap_or("");
                if !name.is_empty() {
                    let call_id = call
                        .get("id")
                        .and_then(Value::as_str)
                        .map_or_else(synthetic_call_id, ToOwned::to_owned);
                    if !self.tool_indexes.contains(&index) {
                        self.tool_indexes.push(index);
                    }
                    out.push(Ok(StreamEvent::ToolCallStart {
                        index,
                        call_id,
                        name: self.names.canonical(name),
                    }));
                }
                if let Some(fragment) = function.get("arguments").and_then(Value::as_str)
                    && !fragment.is_empty()
                {
                    out.push(Ok(StreamEvent::ToolCallArgsDelta {
                        index,
                        fragment: fragment.to_owned(),
                    }));
                }
            }
        }
    }

    /// Flushes end-of-stream state.
    pub fn finish(&mut self) -> Vec<Result<StreamEvent, ModelError>> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        let mut out = Vec::new();
        for index in std::mem::take(&mut self.tool_indexes) {
            out.push(Ok(StreamEvent::ToolCallEnd { index }));
        }
        out.push(Ok(StreamEvent::Done {
            stop: self.stop.clone().unwrap_or(StopReason::EndTurn),
        }));
        out
    }
}

/// Builds a classified error from an OpenAI-style `error` object.
#[must_use]
pub fn error_from_value(error: &Value) -> ModelError {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown provider error");
    let code = error
        .get("code")
        .or_else(|| error.get("type"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let lower = format!("{code} {message}").to_lowercase();
    let class = if crate::errors::looks_like_context_length(&lower) {
        ErrorClass::ContextLength
    } else if crate::errors::looks_like_content_filter(&lower) {
        ErrorClass::ContentFilter
    } else if crate::errors::looks_like_quota(&lower) {
        ErrorClass::Quota
    } else {
        ErrorClass::Unknown
    };
    ModelError::new(class, message.to_owned())
}

/// Maps a provider finish reason to a normalized stop reason.
#[must_use]
pub fn stop_reason(reason: &str) -> StopReason {
    match reason {
        "stop" => StopReason::EndTurn,
        "tool_calls" | "function_call" => StopReason::ToolUse,
        "length" => StopReason::MaxTokens,
        "content_filter" => StopReason::ContentFilter,
        other => StopReason::Other(other.to_owned()),
    }
}

/// Normalizes an OpenAI-style usage object (§7.5), honoring `quirks.cache_fields`.
#[must_use]
pub fn usage_from(value: &Value, quirks: &dg_types::Quirks) -> RawUsage {
    let read = |key: &str, standard: &str| -> u64 {
        if let Some(pointer) = quirks
            .cache_fields
            .as_ref()
            .and_then(|fields| fields.get(key))
            .and_then(Value::as_str)
            && let Some(found) = path_get_u64(value, pointer)
        {
            return found;
        }
        path_get_u64(value, standard).unwrap_or(0)
    };
    let prompt = read("input", "prompt_tokens");
    let cached = read("cache_read", "prompt_tokens_details.cached_tokens");
    let cache_write = read("cache_write", "");
    let output = read("output", "completion_tokens");
    let reasoning = read("reasoning", "completion_tokens_details.reasoning_tokens");
    RawUsage {
        input_uncached: prompt.saturating_sub(cached).saturating_sub(cache_write),
        cache_read: cached,
        cache_write,
        output,
        reasoning,
    }
}
