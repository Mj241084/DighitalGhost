//! Provider-facing contracts shared across crates (§7.2, §7.4).

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::ErrorClass;
use crate::event::{DeltaSink, EventSink};
use crate::ids::{EndpointId, KeyId, ModelId, RunId, SessionId, TurnId};
use crate::message::{Block, Message, Opaque};
use crate::usage::RawUsage;

/// Supported LLM protocols (§7.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    OpenaiChat,
    OpenaiResponses,
    Anthropic,
    Gemini,
}

impl Protocol {
    /// Database / config string.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OpenaiChat => "openai_chat",
            Self::OpenaiResponses => "openai_responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }

    /// Parses a protocol name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "openai_chat" => Self::OpenaiChat,
            "openai_responses" => Self::OpenaiResponses,
            "anthropic" => Self::Anthropic,
            "gemini" => Self::Gemini,
            _ => return None,
        })
    }

    /// Default base URL shown when adding an endpoint (§7.1).
    #[must_use]
    pub fn default_base_url(&self) -> &'static str {
        match self {
            Self::OpenaiChat | Self::OpenaiResponses => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com",
            Self::Gemini => "https://generativelanguage.googleapis.com",
        }
    }

    /// Default `effort_levels` for a model of this protocol (§7.4).
    #[must_use]
    pub fn default_effort_levels(&self) -> Vec<Effort> {
        match self {
            Self::OpenaiChat | Self::OpenaiResponses | Self::Gemini => {
                vec![Effort::Low, Effort::Medium, Effort::High]
            }
            Self::Anthropic => vec![
                Effort::Off,
                Effort::Low,
                Effort::Medium,
                Effort::High,
                Effort::Max,
            ],
        }
    }

    /// Default effort → JSON merge-patch mapping (§7.4).
    #[must_use]
    pub fn default_effort_map(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        match self {
            Self::OpenaiChat => {
                for e in ["low", "medium", "high"] {
                    map.insert(e.to_owned(), serde_json::json!({ "reasoning_effort": e }));
                }
            }
            Self::OpenaiResponses => {
                for e in ["low", "medium", "high"] {
                    map.insert(
                        e.to_owned(),
                        serde_json::json!({ "reasoning": { "effort": e } }),
                    );
                }
            }
            Self::Anthropic => {
                for (e, budget) in [
                    ("low", 2048),
                    ("medium", 8192),
                    ("high", 16384),
                    ("max", 32000),
                ] {
                    map.insert(
                        e.to_owned(),
                        serde_json::json!({ "thinking": { "type": "enabled", "budget_tokens": budget } }),
                    );
                }
                map.insert(
                    "off".to_owned(),
                    serde_json::json!({ "thinking": { "type": "disabled" } }),
                );
            }
            Self::Gemini => {
                for (e, budget) in [("low", 1024), ("medium", 8192), ("high", 24576)] {
                    map.insert(
                        e.to_owned(),
                        serde_json::json!({ "generationConfig": { "thinkingConfig": { "thinkingBudget": budget } } }),
                    );
                }
            }
        }
        serde_json::Value::Object(map)
    }
}

/// Normalized thinking effort level (§7.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Max,
    Default,
}

impl Effort {
    /// Stable string used in DB and config.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
            Self::Default => "default",
        }
    }

    /// Parses an effort name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "off" => Self::Off,
            "minimal" => Self::Minimal,
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            "max" => Self::Max,
            "default" => Self::Default,
            _ => return None,
        })
    }
}

/// Tool concurrency class (§6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Concurrency {
    Parallel,
    #[default]
    Serial,
    Exclusive,
}

/// Tool description sent to providers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub json_schema: serde_json::Value,
    pub concurrency: Concurrency,
    pub default_timeout_s: u64,
}

/// Cache hint flags (§6.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CacheHints {
    pub breakpoints: bool,
}

/// Canonical request sent to a provider adapter (§7.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatRequest {
    /// Remote model id.
    pub model: String,
    pub system: Vec<String>,
    pub tools: Vec<ToolSpec>,
    pub messages: Vec<Message>,
    pub effort: Option<Effort>,
    pub max_output: Option<u32>,
    pub temperature: Option<f32>,
    pub cache: CacheHints,
    /// Final JSON merge-patch: effort_map + extra_body + step params.
    pub extra: serde_json::Value,
}

impl ChatRequest {
    /// Minimal request with a single model id.
    #[must_use]
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            system: Vec::new(),
            tools: Vec::new(),
            messages: Vec::new(),
            effort: None,
            max_output: None,
            temperature: None,
            cache: CacheHints::default(),
            extra: serde_json::Value::Object(serde_json::Map::new()),
        }
    }
}

/// Events yielded by a provider stream (§7.2).
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ReasoningOpaque(Opaque),
    ToolCallStart {
        index: u32,
        call_id: String,
        name: String,
    },
    ToolCallArgsDelta {
        index: u32,
        fragment: String,
    },
    ToolCallEnd {
        index: u32,
    },
    Usage(RawUsage),
    Done {
        stop: StopReason,
    },
}

/// Stop reason normalized across protocols.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    StopSequence,
    ContentFilter,
    Other(String),
}

/// A fully assembled tool call from a model response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub call_id: String,
    pub name: String,
    /// Parsed JSON arguments (`Null` when parsing failed).
    pub arguments: serde_json::Value,
    /// Raw argument text exactly as streamed.
    pub raw_arguments: String,
    /// True when the streamed arguments were not valid JSON.
    #[serde(default)]
    pub invalid_args: bool,
}

/// Assembled model response returned by [`ModelCaller`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelResponse {
    pub text: String,
    pub reasoning: Option<String>,
    pub opaques: Vec<Opaque>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Option<RawUsage>,
    pub stop: StopReason,
    pub latency_ms: u64,
    pub usage_id: Option<i64>,
    pub model_id: Option<ModelId>,
    pub endpoint_id: Option<EndpointId>,
    pub key_id: Option<String>,
}

impl ModelResponse {
    /// Builds canonical assistant blocks from this response.
    #[must_use]
    pub fn to_blocks(&self) -> Vec<Block> {
        let mut blocks = Vec::new();
        if self.reasoning.is_some() || !self.opaques.is_empty() {
            let opaque = self.opaques.first().cloned();
            blocks.push(Block::Reasoning {
                text: self.reasoning.clone(),
                opaque,
            });
        }
        if !self.text.is_empty() {
            blocks.push(Block::text(self.text.clone()));
        }
        for call in &self.tool_calls {
            blocks.push(Block::ToolUse {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                input: call.arguments.clone(),
            });
        }
        blocks
    }
}

/// Provider / executor failure with its §7.6 class.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelError {
    pub class: ErrorClass,
    pub message: String,
    pub retry_after_s: Option<u64>,
    pub status: Option<u16>,
    /// Parameter name when the provider rejected an unsupported parameter.
    pub rejected_param: Option<String>,
}

impl ModelError {
    /// Creates an error of the given class.
    #[must_use]
    pub fn new(class: ErrorClass, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
            retry_after_s: None,
            status: None,
            rejected_param: None,
        }
    }

    /// Attaches an HTTP status code.
    #[must_use]
    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    /// Attaches a `Retry-After` hint in seconds.
    #[must_use]
    pub fn with_retry_after(mut self, seconds: u64) -> Self {
        self.retry_after_s = Some(seconds);
        self
    }

    /// Marks the error as caused by an unsupported request parameter.
    #[must_use]
    pub fn with_rejected_param(mut self, param: impl Into<String>) -> Self {
        self.rejected_param = Some(param.into());
        self
    }
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class.as_str(), self.message)
    }
}

impl std::error::Error for ModelError {}

/// Endpoint quirks (§7.1). Unknown keys are preserved in `extra`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Quirks {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_usage: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_fields: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drop_params: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_body: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_idle_timeout_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_version: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub learned_drop: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_base_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Endpoint row used by provider adapters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Endpoint {
    pub id: EndpointId,
    pub name: String,
    pub protocol: Protocol,
    pub base_url: String,
    #[serde(default)]
    pub headers: serde_json::Value,
    #[serde(default)]
    pub quirks: Quirks,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

/// Model row used by the executor and context manager.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelConfig {
    pub id: ModelId,
    pub endpoint_id: EndpointId,
    pub remote_id: String,
    pub display_name: Option<String>,
    pub context_window: Option<u32>,
    pub max_output: Option<u32>,
    pub supports_tools: bool,
    pub supports_vision: bool,
    pub supports_reasoning: bool,
    pub effort_levels: Vec<Effort>,
    pub effort_map: serde_json::Value,
    pub prices: crate::usage::Prices,
    pub hidden: bool,
}

/// Model metadata returned by a provider's list-models endpoint (§7.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteModel {
    pub remote_id: String,
    pub display_name: Option<String>,
    pub context_window: Option<u32>,
    pub max_output: Option<u32>,
}

/// What a [`ModelCaller`] invocation targets (§7.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallTarget {
    Profile(String),
    Model {
        model: ModelId,
        effort: Option<Effort>,
    },
}

/// Per-call execution context passed to [`ModelCaller::call`].
pub struct CallCtx {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub turn_id: Option<TurnId>,
    pub profile: String,
    pub call_id: String,
    pub cancel: CancellationToken,
    pub timeout_s: Option<u64>,
    pub events: Arc<dyn EventSink>,
    pub deltas: Option<Arc<dyn DeltaSink>>,
    pub is_main: bool,
}

impl Clone for CallCtx {
    fn clone(&self) -> Self {
        Self {
            session_id: self.session_id.clone(),
            run_id: self.run_id.clone(),
            turn_id: self.turn_id.clone(),
            profile: self.profile.clone(),
            call_id: self.call_id.clone(),
            cancel: self.cancel.clone(),
            timeout_s: self.timeout_s,
            events: Arc::clone(&self.events),
            deltas: self.deltas.clone(),
            is_main: self.is_main,
        }
    }
}

/// Consumer-facing model invocation contract, including retry/fallback (§7.2).
#[async_trait]
pub trait ModelCaller: Send + Sync {
    /// Executes a model call for `target` with retry/fallback semantics.
    async fn call(
        &self,
        target: CallTarget,
        req: ChatRequest,
        ctx: CallCtx,
    ) -> Result<ModelResponse, ModelError>;
}

/// Provider adapter contract (§7.2).
#[async_trait]
pub trait Provider: Send + Sync {
    /// Protocol implemented by this adapter.
    fn protocol(&self) -> Protocol;

    /// Lists remote models for the endpoint.
    async fn list_models(&self, ep: &Endpoint, key: &str) -> Result<Vec<RemoteModel>, ModelError>;

    /// Starts a streaming chat request.
    async fn stream(
        &self,
        ep: &Endpoint,
        key: &str,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<StreamEvent>, ModelError>;
}

/// Boxed stream alias used by [`Provider::stream`].
pub type BoxStream<T> =
    std::pin::Pin<Box<dyn futures_core::Stream<Item = Result<T, ModelError>> + Send>>;

/// Key reference for usage and health bookkeeping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRef {
    pub id: KeyId,
    pub label: String,
}
