//! `anthropic` adapter: `POST {base}/v1/messages` (§7.1, §7.2, §6.4).

use std::collections::BTreeMap;

use dg_types::{
    Block, ChatRequest, Endpoint, ErrorClass, ModelError, ModelId, Opaque, Protocol, RawUsage,
    RemoteModel, Role, StopReason, StreamEvent,
};
use serde_json::{Value, json};

use crate::convert::{
    ToolNameMap, block_to_text_line, merge_patch, path_get_u64, synthetic_call_id,
};
use crate::errors::detect_rejected_param;
use crate::quirks::{self, join_url};

/// Chat path appended to the endpoint base URL.
const MESSAGES_PATH: &str = "/v1/messages";

/// Model-listing path (§7.3).
const MODELS_PATH: &str = "/v1/models";

/// Fallback `max_tokens` when the caller has no preference (Anthropic requires it).
const DEFAULT_MAX_TOKENS: u32 = 4096;

/// Extra output budget added on top of `budget_tokens` when thinking is enabled
/// (§7.4: `max_tokens` must be greater than `budget_tokens`).
const THINKING_HEADROOM: u32 = 1024;

/// Builds the native request body.
pub fn build_body(ep: &Endpoint, req: &ChatRequest) -> Result<Value, ModelError> {
    let quirks = &ep.quirks;
    let breakpoints =
        req.cache.breakpoints && quirks::uses_cache_breakpoints(Protocol::Anthropic, quirks);
    let mut names = ToolNameMap::new();

    let mut body = json!({
        "model": req.model,
        "stream": true,
        "max_tokens": req.max_output.unwrap_or(DEFAULT_MAX_TOKENS),
    });

    if !req.system.is_empty() {
        let mut blocks: Vec<Value> = req
            .system
            .iter()
            .map(|text| json!({"type": "text", "text": text}))
            .collect();
        if breakpoints && let Some(last) = blocks.last_mut() {
            last["cache_control"] = ephemeral();
        }
        body["system"] = Value::Array(blocks);
    }

    if !req.tools.is_empty() {
        let mut tools: Vec<Value> = req
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": names.native(&tool.name),
                    "description": tool.description,
                    "input_schema": tool.json_schema,
                })
            })
            .collect();
        if breakpoints && let Some(last) = tools.last_mut() {
            last["cache_control"] = ephemeral();
        }
        body["tools"] = Value::Array(tools);
    }

    body["messages"] = Value::Array(convert_messages(req, &mut names, breakpoints));
    if let Some(temperature) = req.temperature {
        body["temperature"] = json!(temperature);
    }

    // Final merge-patch: effort_map + extra_body + step params (§7.2).
    merge_patch(&mut body, &req.extra);

    // Thinking constraints (§7.4).
    let thinking_enabled = body
        .pointer("/thinking/type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind == "enabled");
    if thinking_enabled {
        if let Some(budget) = body
            .pointer("/thinking/budget_tokens")
            .and_then(Value::as_u64)
        {
            let budget = u32::try_from(budget).unwrap_or(u32::MAX);
            let current = body
                .get("max_tokens")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(DEFAULT_MAX_TOKENS);
            body["max_tokens"] = json!(current.max(budget.saturating_add(THINKING_HEADROOM)));
        }
        // Incompatible with extended thinking.
        if let Some(map) = body.as_object_mut() {
            map.remove("temperature");
            map.remove("top_p");
            map.remove("top_k");
        }
    }

    crate::convert::remove_keys(&mut body, &quirks::dropped_params(quirks));
    Ok(body)
}

fn ephemeral() -> Value {
    json!({"type": "ephemeral"})
}

/// Streaming endpoint URL.
#[must_use]
pub fn stream_url(ep: &Endpoint, _req: &ChatRequest) -> String {
    join_url(&ep.base_url, MESSAGES_PATH)
}

/// Model-listing URL.
#[must_use]
pub fn models_url(ep: &Endpoint) -> String {
    join_url(&ep.base_url, MODELS_PATH)
}

/// Parses a paginated model list (`data[]` plus `has_more` / `last_id`).
#[must_use]
pub fn parse_models(value: &Value) -> (Vec<RemoteModel>, Option<String>) {
    let models = value
        .get("data")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let id = item.get("id").and_then(Value::as_str)?;
                    Some(RemoteModel {
                        remote_id: id.to_owned(),
                        display_name: item
                            .get("display_name")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        context_window: None,
                        max_output: None,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let next = if value.get("has_more").and_then(Value::as_bool) == Some(true) {
        value
            .get("last_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    } else {
        None
    };
    (models, next)
}

fn convert_messages(req: &ChatRequest, names: &mut ToolNameMap, breakpoints: bool) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for message in &req.messages {
        let mut blocks: Vec<Value> = Vec::new();
        match message.role {
            Role::Assistant => {
                for block in &message.blocks {
                    match block {
                        Block::Text { text, .. } => {
                            blocks.push(json!({"type": "text", "text": text}))
                        }
                        Block::Reasoning { text, opaque } => {
                            // §6.2/§7.4: thinking blocks are replayed unmodified with their
                            // signature, otherwise dropped.
                            if let (Some(text), Some(opaque)) = (text, opaque) {
                                let signature = opaque
                                    .data
                                    .get("signature")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                if !signature.is_empty() {
                                    blocks.push(json!({
                                        "type": "thinking",
                                        "thinking": text,
                                        "signature": signature,
                                    }));
                                }
                            }
                        }
                        Block::ToolUse {
                            call_id,
                            name,
                            input,
                        } => blocks.push(json!({
                            "type": "tool_use",
                            "id": call_id,
                            "name": names.native(name),
                            "input": input,
                        })),
                        Block::ToolResult { .. } => {}
                        other => {
                            if let Some(line) = block_to_text_line(other) {
                                blocks.push(json!({"type": "text", "text": line}));
                            }
                        }
                    }
                }
            }
            Role::User => {
                for block in &message.blocks {
                    match block {
                        Block::ToolResult {
                            call_id,
                            content,
                            is_error,
                        } => {
                            let mut inner: Vec<Value> = Vec::new();
                            for part in content {
                                if let Some(text) = block_to_text_line(part) {
                                    inner.push(json!({"type": "text", "text": text}));
                                }
                            }
                            if inner.is_empty() {
                                inner.push(json!({"type": "text", "text": "(empty result)"}));
                            }
                            blocks.push(json!({
                                "type": "tool_result",
                                "tool_use_id": call_id,
                                "content": inner,
                                "is_error": is_error,
                            }));
                        }
                        other => {
                            if let Some(line) = block_to_text_line(other) {
                                blocks.push(json!({"type": "text", "text": line}));
                            }
                        }
                    }
                }
            }
        }
        if blocks.is_empty() {
            // Anthropic rejects empty content arrays.
            continue;
        }
        if breakpoints && let Some(last) = blocks.last_mut() {
            last["cache_control"] = ephemeral();
        }
        push_content_message(&mut out, role_name(message.role), blocks);
    }
    out
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
    }
}

/// Appends a message, merging consecutive same-role messages (§6.6).
fn push_content_message(out: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    let mergeable = out.last().is_some_and(|last| {
        last.get("role").and_then(Value::as_str) == Some(role)
            && last.get("content").and_then(Value::as_array).is_some()
    });
    if mergeable {
        let last = out.last_mut().expect("checked above");
        if let Some(existing) = last.get_mut("content").and_then(Value::as_array_mut) {
            existing.extend(blocks);
        }
    } else {
        out.push(json!({"role": role, "content": Value::Array(blocks)}));
    }
}

/// Incremental stream decoder.
pub struct Decoder {
    names: ToolNameMap,
    endpoint_id: dg_types::EndpointId,
    model_id: ModelId,
    blocks: BTreeMap<u32, BlockState>,
    usage: RawUsage,
    stop: Option<StopReason>,
    done: bool,
}

#[derive(Debug, Default)]
struct BlockState {
    kind: String,
    thinking: String,
    signature: String,
    call_id: String,
    name: String,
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
            blocks: BTreeMap::new(),
            usage: RawUsage::default(),
            stop: None,
            done: false,
        }
    }

    /// Handles one SSE event (event name plus data).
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
            "ping" => Vec::new(),
            "error" => vec![Err(error_from_value(&value))],
            "message_start" => {
                if let Some(usage) = value.pointer("/message/usage") {
                    self.merge_usage(usage);
                    return vec![Ok(StreamEvent::Usage(self.usage))];
                }
                Vec::new()
            }
            "content_block_start" => self.content_block_start(&value),
            "content_block_delta" => self.content_block_delta(&value),
            "content_block_stop" => self.content_block_stop(&value),
            "message_delta" => {
                let mut out = Vec::new();
                if let Some(reason) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop = Some(stop_reason(reason));
                }
                if let Some(usage) = value.get("usage") {
                    self.merge_usage(usage);
                    out.push(Ok(StreamEvent::Usage(self.usage)));
                }
                out
            }
            "message_stop" => self.finish(),
            _ => Vec::new(),
        }
    }

    fn content_block_start(&mut self, value: &Value) -> Vec<Result<StreamEvent, ModelError>> {
        let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
        let block = value.get("content_block").cloned().unwrap_or(json!({}));
        let block_type = block
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("text")
            .to_owned();
        let mut state = BlockState {
            kind: block_type.clone(),
            ..Default::default()
        };
        let mut out = Vec::new();
        if block_type == "tool_use" {
            state.call_id = block
                .get("id")
                .and_then(Value::as_str)
                .map_or_else(synthetic_call_id, ToOwned::to_owned);
            state.name = block
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            out.push(Ok(StreamEvent::ToolCallStart {
                index,
                call_id: state.call_id.clone(),
                name: self.names.canonical(&state.name),
            }));
        }
        self.blocks.insert(index, state);
        out
    }

    fn content_block_delta(&mut self, value: &Value) -> Vec<Result<StreamEvent, ModelError>> {
        let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
        let delta = value.get("delta").cloned().unwrap_or(json!({}));
        let kind = delta.get("type").and_then(Value::as_str).unwrap_or("");
        let mut out = Vec::new();
        match kind {
            "text_delta" => {
                if let Some(text) = delta.get("text").and_then(Value::as_str) {
                    out.push(Ok(StreamEvent::TextDelta(text.to_owned())));
                }
            }
            "thinking_delta" => {
                if let Some(text) = delta.get("thinking").and_then(Value::as_str) {
                    if let Some(state) = self.blocks.get_mut(&index) {
                        state.thinking.push_str(text);
                    }
                    out.push(Ok(StreamEvent::ReasoningDelta(text.to_owned())));
                }
            }
            "signature_delta" => {
                if let Some(signature) = delta.get("signature").and_then(Value::as_str)
                    && let Some(state) = self.blocks.get_mut(&index)
                {
                    state.signature.push_str(signature);
                }
            }
            "input_json_delta" => {
                if let Some(fragment) = delta.get("partial_json").and_then(Value::as_str) {
                    out.push(Ok(StreamEvent::ToolCallArgsDelta {
                        index,
                        fragment: fragment.to_owned(),
                    }));
                }
            }
            _ => {}
        }
        out
    }

    fn content_block_stop(&mut self, value: &Value) -> Vec<Result<StreamEvent, ModelError>> {
        let index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as u32;
        let Some(state) = self.blocks.remove(&index) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if state.kind == "tool_use" {
            out.push(Ok(StreamEvent::ToolCallEnd { index }));
        } else if state.kind == "thinking" && !state.signature.is_empty() {
            out.push(Ok(StreamEvent::ReasoningOpaque(Opaque {
                endpoint_id: self.endpoint_id.clone(),
                model_id: self.model_id.clone(),
                protocol: Protocol::Anthropic,
                data: json!({"thinking": state.thinking, "signature": state.signature}),
            })));
        }
        out
    }

    fn merge_usage(&mut self, usage: &Value) {
        let input = path_get_u64(usage, "input_tokens").unwrap_or(self.usage.input_uncached);
        let cache_read =
            path_get_u64(usage, "cache_read_input_tokens").unwrap_or(self.usage.cache_read);
        let cache_write =
            path_get_u64(usage, "cache_creation_input_tokens").unwrap_or(self.usage.cache_write);
        let output = path_get_u64(usage, "output_tokens").unwrap_or(self.usage.output);
        self.usage = RawUsage {
            input_uncached: input,
            cache_read,
            cache_write,
            output,
            // Anthropic reports thinking tokens inside `output_tokens`.
            reasoning: 0,
        };
    }

    /// Flushes end-of-stream state.
    pub fn finish(&mut self) -> Vec<Result<StreamEvent, ModelError>> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        let mut out = Vec::new();
        let indexes: Vec<u32> = self.blocks.keys().copied().collect();
        for index in indexes {
            if let Some(state) = self.blocks.remove(&index)
                && state.kind == "tool_use"
            {
                out.push(Ok(StreamEvent::ToolCallEnd { index }));
            }
        }
        out.push(Ok(StreamEvent::Done {
            stop: self.stop.clone().unwrap_or(StopReason::EndTurn),
        }));
        out
    }
}

/// Builds a classified error from an Anthropic error object.
#[must_use]
pub fn error_from_value(value: &Value) -> ModelError {
    let error = value.get("error").unwrap_or(value);
    let kind = error.get("type").and_then(Value::as_str).unwrap_or("");
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown provider error");
    let class = match kind {
        "overloaded_error" => ErrorClass::Overloaded,
        "rate_limit_error" => ErrorClass::RateLimit,
        "authentication_error" | "permission_error" => ErrorClass::Auth,
        "not_found_error" => ErrorClass::BadRequest,
        "invalid_request_error" => {
            let lower = message.to_lowercase();
            if crate::errors::looks_like_context_length(&lower) {
                ErrorClass::ContextLength
            } else {
                ErrorClass::BadRequest
            }
        }
        "api_error" => ErrorClass::Overloaded,
        _ => {
            let lower = message.to_lowercase();
            if crate::errors::looks_like_context_length(&lower) {
                ErrorClass::ContextLength
            } else if crate::errors::looks_like_content_filter(&lower) {
                ErrorClass::ContentFilter
            } else {
                ErrorClass::Unknown
            }
        }
    };
    let mut error = ModelError::new(class, message.to_owned());
    if class == ErrorClass::BadRequest
        && let Some(param) = detect_rejected_param(message)
    {
        error = error.with_rejected_param(param);
    }
    error
}

/// Maps an Anthropic stop reason to a normalized one.
#[must_use]
pub fn stop_reason(reason: &str) -> StopReason {
    match reason {
        "end_turn" => StopReason::EndTurn,
        "stop_sequence" => StopReason::StopSequence,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "refusal" => StopReason::ContentFilter,
        other => StopReason::Other(other.to_owned()),
    }
}
