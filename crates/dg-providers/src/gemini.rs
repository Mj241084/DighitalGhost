//! `gemini` adapter (AI Studio): `POST {base}/v1beta/models/{model}:streamGenerateContent?alt=sse`
//! (§7.1, §7.2). `[TBV]` in §23.2 is limited to `thoughtsTokenCount` billing and
//! `responseSchema`, both of which the 0-B spike verified against a live endpoint.

use std::collections::BTreeMap;

use dg_types::{
    Block, ChatRequest, Endpoint, ErrorClass, ModelError, ModelId, Opaque, Protocol, RawUsage,
    RemoteModel, Role, StopReason, StreamEvent,
};
use serde_json::{Value, json};

use crate::convert::{ToolNameMap, block_to_text_line, merge_patch, path_get_u64};
use crate::quirks::join_url;

/// Generate-content API version.
const API_VERSION: &str = "/v1beta";

/// Builds the native request body.
pub fn build_body(ep: &Endpoint, req: &ChatRequest) -> Result<Value, ModelError> {
    let quirks = &ep.quirks;
    // Tool results must reference the function *name*, so collect the mapping first.
    let mut names = ToolNameMap::new();
    let mut call_names: BTreeMap<String, String> = BTreeMap::new();
    for message in &req.messages {
        for block in &message.blocks {
            if let Block::ToolUse { call_id, name, .. } = block {
                call_names.insert(call_id.clone(), names.native(name));
            }
        }
    }

    let mut body = json!({"contents": Value::Array(convert_contents(req, &call_names))});
    if !req.system.is_empty() {
        body["systemInstruction"] = json!({"parts": req.system.iter().map(|text| json!({"text": text})).collect::<Vec<_>>()});
    }
    if !req.tools.is_empty() {
        let declarations: Vec<Value> = req
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": names.native(&tool.name),
                    "description": tool.description,
                    "parameters": tool.json_schema,
                })
            })
            .collect();
        body["tools"] = json!([{"functionDeclarations": declarations}]);
    }

    let mut generation = serde_json::Map::new();
    if let Some(max) = req.max_output {
        generation.insert("maxOutputTokens".to_owned(), json!(max));
    }
    if let Some(temperature) = req.temperature {
        generation.insert("temperature".to_owned(), json!(temperature));
    }
    if !generation.is_empty() {
        body["generationConfig"] = Value::Object(generation);
    }

    merge_patch(&mut body, &req.extra);
    crate::convert::remove_keys(&mut body, &crate::quirks::dropped_params(quirks));
    Ok(body)
}

/// Streaming endpoint URL (query parameters are added by the transport).
#[must_use]
pub fn stream_url(ep: &Endpoint, req: &ChatRequest) -> String {
    join_url(
        &ep.base_url,
        &format!("{API_VERSION}/models/{}:streamGenerateContent", req.model),
    )
}

/// Model-listing URL.
#[must_use]
pub fn models_url(ep: &Endpoint) -> String {
    join_url(&ep.base_url, &format!("{API_VERSION}/models"))
}

/// Parses a model list page; returns `(models, next_page_token)`.
#[must_use]
pub fn parse_models(value: &Value) -> (Vec<RemoteModel>, Option<String>) {
    let models = value
        .get("models")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| supports_generate_content(item))
                .filter_map(|item| {
                    let name = item.get("name").and_then(Value::as_str)?;
                    Some(RemoteModel {
                        remote_id: name.strip_prefix("models/").unwrap_or(name).to_owned(),
                        display_name: item
                            .get("displayName")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        context_window: item
                            .get("inputTokenLimit")
                            .and_then(Value::as_u64)
                            .and_then(|v| u32::try_from(v).ok()),
                        max_output: item
                            .get("outputTokenLimit")
                            .and_then(Value::as_u64)
                            .and_then(|v| u32::try_from(v).ok()),
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let next = value
        .get("nextPageToken")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    (models, next)
}

fn supports_generate_content(item: &Value) -> bool {
    match item.get("supportedGenerationMethods") {
        Some(Value::Array(methods)) => methods
            .iter()
            .any(|m| m.as_str().is_some_and(|name| name == "generateContent")),
        _ => true,
    }
}

fn convert_contents(req: &ChatRequest, call_names: &BTreeMap<String, String>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for message in &req.messages {
        let role = match message.role {
            Role::User => "user",
            Role::Assistant => "model",
        };
        let mut parts: Vec<Value> = Vec::new();
        for block in &message.blocks {
            match block {
                Block::ToolUse {
                    call_id,
                    name,
                    input,
                } => {
                    let native = call_names
                        .get(call_id)
                        .cloned()
                        .unwrap_or_else(|| name.clone());
                    parts.push(json!({"functionCall": {"name": native, "args": input}}));
                }
                Block::ToolResult {
                    call_id,
                    content,
                    is_error,
                } => {
                    let name = call_names
                        .get(call_id)
                        .cloned()
                        .unwrap_or_else(|| call_id.clone());
                    let text = crate::convert::blocks_to_text(content);
                    let mut response = json!({"result": text});
                    if *is_error {
                        response["error"] = json!(true);
                    }
                    parts.push(json!({"functionResponse": {"name": name, "response": response}}));
                }
                Block::Reasoning { text, opaque } => {
                    let mut part = json!({"thought": true});
                    if let Some(text) = text {
                        part["text"] = json!(text);
                    }
                    if let Some(opaque) = opaque
                        && let Some(signature) = opaque.data.get("thoughtSignature")
                    {
                        part["thoughtSignature"] = signature.clone();
                    }
                    if part.get("text").is_some() || part.get("thoughtSignature").is_some() {
                        parts.push(part);
                    }
                }
                other => {
                    if let Some(line) = block_to_text_line(other) {
                        parts.push(json!({"text": line}));
                    }
                }
            }
        }
        if parts.is_empty() {
            continue;
        }
        push_content(&mut out, role, parts);
    }
    out
}

/// Appends a content entry, merging consecutive same-role entries (§6.6).
fn push_content(out: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    let mergeable = out.last().is_some_and(|last| {
        last.get("role").and_then(Value::as_str) == Some(role)
            && last.get("parts").and_then(Value::as_array).is_some()
    });
    if mergeable {
        let last = out.last_mut().expect("checked above");
        if let Some(existing) = last.get_mut("parts").and_then(Value::as_array_mut) {
            existing.extend(parts);
        }
    } else {
        out.push(json!({"role": role, "parts": Value::Array(parts)}));
    }
}

/// Incremental stream decoder.
pub struct Decoder {
    names: ToolNameMap,
    endpoint_id: dg_types::EndpointId,
    model_id: ModelId,
    tool_index: u32,
    usage: RawUsage,
    stop: Option<StopReason>,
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
            tool_index: 0,
            usage: RawUsage::default(),
            stop: None,
            saw_tool_call: false,
            done: false,
        }
    }

    /// Handles one SSE payload.
    pub fn handle(&mut self, data: &str) -> Vec<Result<StreamEvent, ModelError>> {
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return Vec::new();
        };
        if let Some(error) = value.get("error") {
            return vec![Err(self.error_from_value(error))];
        }
        let mut out = Vec::new();
        if let Some(reason) = value
            .pointer("/promptFeedback/blockReason")
            .and_then(Value::as_str)
        {
            return vec![Err(ModelError::new(
                ErrorClass::ContentFilter,
                format!("prompt blocked by Gemini safety filters ({reason})"),
            ))];
        }
        if let Some(candidate) = value
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        {
            if let Some(parts) = candidate
                .pointer("/content/parts")
                .and_then(Value::as_array)
            {
                for part in parts {
                    self.handle_part(part, &mut out);
                }
            }
            if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                self.stop = Some(stop_reason(reason));
            }
        }
        if let Some(metadata) = value.get("usageMetadata") {
            self.merge_usage(metadata);
            out.push(Ok(StreamEvent::Usage(self.usage)));
        }
        out
    }

    fn handle_part(&mut self, part: &Value, out: &mut Vec<Result<StreamEvent, ModelError>>) {
        let thought = part
            .get("thought")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            if thought {
                out.push(Ok(StreamEvent::ReasoningDelta(text.to_owned())));
            } else {
                out.push(Ok(StreamEvent::TextDelta(text.to_owned())));
            }
        }
        if let Some(signature) = part.get("thoughtSignature") {
            let mut data = part.clone();
            if let Some(map) = data.as_object_mut() {
                map.remove("thoughtSignature");
            }
            out.push(Ok(StreamEvent::ReasoningOpaque(Opaque {
                endpoint_id: self.endpoint_id.clone(),
                model_id: self.model_id.clone(),
                protocol: Protocol::Gemini,
                data: json!({
                    "thoughtSignature": signature.clone(),
                    "part": data,
                }),
            })));
        }
        if let Some(call) = part.get("functionCall") {
            let index = self.tool_index;
            self.tool_index += 1;
            self.saw_tool_call = true;
            let name = call
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let args = call.get("args").cloned().unwrap_or(json!({}));
            out.push(Ok(StreamEvent::ToolCallStart {
                index,
                call_id: crate::convert::synthetic_call_id(),
                name: self.names.canonical(&name),
            }));
            out.push(Ok(StreamEvent::ToolCallArgsDelta {
                index,
                fragment: serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_owned()),
            }));
            out.push(Ok(StreamEvent::ToolCallEnd { index }));
        }
    }

    fn merge_usage(&mut self, metadata: &Value) {
        let prompt =
            path_get_u64(metadata, "promptTokenCount").unwrap_or(self.usage.input_uncached);
        let cached =
            path_get_u64(metadata, "cachedContentTokenCount").unwrap_or(self.usage.cache_read);
        let candidates =
            path_get_u64(metadata, "candidatesTokenCount").unwrap_or(self.usage.output);
        let thoughts = path_get_u64(metadata, "thoughtsTokenCount").unwrap_or(self.usage.reasoning);
        self.usage = RawUsage {
            input_uncached: prompt.saturating_sub(cached),
            cache_read: cached,
            cache_write: 0,
            output: candidates.saturating_add(thoughts),
            reasoning: thoughts,
        };
    }

    fn error_from_value(&self, error: &Value) -> ModelError {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown provider error");
        let status = error.get("status").and_then(Value::as_str).unwrap_or("");
        let code = error.get("code").and_then(Value::as_u64).unwrap_or(0);
        let lower = message.to_lowercase();
        let class = match (code, status) {
            (401, _) | (403, _) => ErrorClass::Auth,
            (429, _) => ErrorClass::RateLimit,
            (_, "UNAUTHENTICATED") | (_, "PERMISSION_DENIED") => ErrorClass::Auth,
            (_, "RESOURCE_EXHAUSTED") => ErrorClass::RateLimit,
            (_, "UNAVAILABLE") | (_, "INTERNAL") => ErrorClass::Overloaded,
            _ if crate::errors::looks_like_context_length(&lower) => ErrorClass::ContextLength,
            _ if crate::errors::looks_like_content_filter(&lower) => ErrorClass::ContentFilter,
            _ if lower.contains("api key not valid") || lower.contains("api_key_invalid") => {
                ErrorClass::Auth
            }
            _ => ErrorClass::Unknown,
        };
        ModelError::new(class, message.to_owned())
    }

    /// Flushes end-of-stream state.
    pub fn finish(&mut self) -> Vec<Result<StreamEvent, ModelError>> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        // A response that carried function calls is a tool-use turn even when the
        // provider reports `STOP` (§6.1 uses tool calls, UI uses the stop reason).
        let stop = if self.saw_tool_call {
            StopReason::ToolUse
        } else {
            self.stop.clone().unwrap_or(StopReason::EndTurn)
        };
        vec![Ok(StreamEvent::Done { stop })]
    }
}

/// Maps a Gemini finish reason to a normalized stop reason.
#[must_use]
pub fn stop_reason(reason: &str) -> StopReason {
    match reason {
        "STOP" => StopReason::EndTurn,
        "MAX_TOKENS" => StopReason::MaxTokens,
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" => {
            StopReason::ContentFilter
        }
        "MALFORMED_FUNCTION_CALL" => StopReason::Other(reason.to_owned()),
        other => StopReason::Other(other.to_owned()),
    }
}
