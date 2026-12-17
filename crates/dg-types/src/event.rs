//! Event model (§5.1, §5.3) and the emitter trait used by lower layers.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::ids::{
    CompactionId, ImageId, MessageId, ProjectId, ReqId, RunId, SessionId, ShellId, TurnId, UsageId,
};

/// Who initiated an action. Used in events and permission decisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Origin {
    Ui,
    Telegram { bot: String, user_id: i64 },
    Rule,
    Timeout,
    System,
}

impl Origin {
    /// Short stable label for logs and `decided_by`.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Ui => "ui".to_owned(),
            Self::Telegram { bot, .. } => format!("telegram:{bot}"),
            Self::Rule => "rule".to_owned(),
            Self::Timeout => "timeout".to_owned(),
            Self::System => "system".to_owned(),
        }
    }
}

/// Persistent event payloads (§5.3). Serialized with an internal `kind` tag;
/// `Event` flattens the payload so fields sit alongside `seq`/`ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventKind {
    SessionCreated {
        project_id: ProjectId,
        mode: String,
        model_id: Option<String>,
    },
    TurnStarted {
        turn_id: TurnId,
        idx: u32,
        origin: Origin,
        text_preview: String,
    },
    TurnFinished {
        status: String,
        steps: u32,
        duration_ms: u64,
        wait_ms: u64,
    },
    UserMessage {
        message_id: MessageId,
        text: String,
        #[serde(default)]
        attachments: Vec<serde_json::Value>,
        origin: Origin,
    },
    AssistantTextDelta {
        delta: String,
    },
    ReasoningDelta {
        delta: String,
    },
    AssistantMessage {
        message_id: MessageId,
        text: String,
        tool_call_count: u32,
        model_id: Option<String>,
    },
    ToolCallRequested {
        call_id: String,
        tool: String,
        args: serde_json::Value,
    },
    ToolCallStarted {
        call_id: String,
    },
    ToolOutputDelta {
        call_id: String,
        chunk: String,
    },
    ToolCallFinished {
        call_id: String,
        status: String,
        summary: String,
        result_ref: Option<String>,
        truncated: bool,
        duration_ms: u64,
    },
    FileChanged {
        call_id: String,
        path: String,
        op: String,
        added: u32,
        removed: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff_ref: Option<String>,
    },
    PermissionRequested {
        req_id: ReqId,
        call_id: String,
        tool: String,
        category: String,
        summary: String,
        detail: String,
        risk_reason: String,
    },
    PermissionResolved {
        req_id: ReqId,
        decision: String,
        scope: Option<String>,
        by: Origin,
    },
    QuestionAsked {
        req_id: ReqId,
        questions: serde_json::Value,
    },
    QuestionAnswered {
        req_id: ReqId,
        answers: serde_json::Value,
        by: Origin,
    },
    ModelCallStarted {
        call_id: String,
        profile: String,
        endpoint: String,
        model: String,
        attempt: u32,
    },
    ModelCallFinished {
        call_id: String,
        usage_id: Option<UsageId>,
        ok: bool,
        error_class: Option<String>,
        latency_ms: u64,
    },
    FallbackSwitched {
        profile: String,
        from: String,
        to: String,
        reason: String,
    },
    ModelSwitched {
        from: Option<String>,
        to: String,
        effort: Option<String>,
        by: Origin,
    },
    UsageRecorded {
        usage_id: UsageId,
        calls: u64,
        input_tokens: u64,
        output_tokens: u64,
        cost_usd: f64,
        unpriced_calls: u64,
    },
    AgentSpawned {
        agent_id: String,
        profile: String,
        mode: String,
        task_preview: String,
    },
    AgentReport {
        agent_id: String,
        line: String,
    },
    AgentFinished {
        agent_id: String,
        status: String,
        summary_preview: String,
        report_path: Option<String>,
    },
    ShellStarted {
        shell_id: ShellId,
        shell_kind: String,
        command: String,
        cwd: String,
    },
    ShellOutputDelta {
        shell_id: ShellId,
        chunk: String,
    },
    ShellExited {
        shell_id: ShellId,
        exit_code: Option<i32>,
        reason: String,
    },
    RemoteCommand {
        shell_id: ShellId,
        command: String,
        origin: Origin,
    },
    ContextCompacted {
        compaction_id: CompactionId,
        tokens_before: u64,
        tokens_after: u64,
    },
    ContextWarning {
        percent_used: f32,
    },
    ImageRegistered {
        image_id: ImageId,
        source: String,
        description: Option<String>,
    },
    InboundMessage {
        origin: Origin,
        text_preview: String,
        #[serde(default)]
        attachments: Vec<serde_json::Value>,
    },
    ExternalChange {
        paths: Vec<String>,
    },
    McpStatus {
        server: String,
        status: String,
        error: Option<String>,
    },
    RunTainted {
        run_id: RunId,
        source: String,
    },
    NetworkState {
        scope: String,
        id: String,
        state: String,
        since: i64,
    },
    SettingsChanged {
        area: String,
    },
    Notice {
        level: String,
        text: String,
    },
    Error {
        scope: String,
        message: String,
        retryable: bool,
    },
}

impl EventKind {
    /// Stable snake_case kind name stored in `events.kind`.
    #[must_use]
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::SessionCreated { .. } => "session_created",
            Self::TurnStarted { .. } => "turn_started",
            Self::TurnFinished { .. } => "turn_finished",
            Self::UserMessage { .. } => "user_message",
            Self::AssistantTextDelta { .. } => "assistant_text_delta",
            Self::ReasoningDelta { .. } => "reasoning_delta",
            Self::AssistantMessage { .. } => "assistant_message",
            Self::ToolCallRequested { .. } => "tool_call_requested",
            Self::ToolCallStarted { .. } => "tool_call_started",
            Self::ToolOutputDelta { .. } => "tool_output_delta",
            Self::ToolCallFinished { .. } => "tool_call_finished",
            Self::FileChanged { .. } => "file_changed",
            Self::PermissionRequested { .. } => "permission_requested",
            Self::PermissionResolved { .. } => "permission_resolved",
            Self::QuestionAsked { .. } => "question_asked",
            Self::QuestionAnswered { .. } => "question_answered",
            Self::ModelCallStarted { .. } => "model_call_started",
            Self::ModelCallFinished { .. } => "model_call_finished",
            Self::FallbackSwitched { .. } => "fallback_switched",
            Self::ModelSwitched { .. } => "model_switched",
            Self::UsageRecorded { .. } => "usage_recorded",
            Self::AgentSpawned { .. } => "agent_spawned",
            Self::AgentReport { .. } => "agent_report",
            Self::AgentFinished { .. } => "agent_finished",
            Self::ShellStarted { .. } => "shell_started",
            Self::ShellOutputDelta { .. } => "shell_output_delta",
            Self::ShellExited { .. } => "shell_exited",
            Self::RemoteCommand { .. } => "remote_command",
            Self::ContextCompacted { .. } => "context_compacted",
            Self::ContextWarning { .. } => "context_warning",
            Self::ImageRegistered { .. } => "image_registered",
            Self::InboundMessage { .. } => "inbound_message",
            Self::ExternalChange { .. } => "external_change",
            Self::McpStatus { .. } => "mcp_status",
            Self::RunTainted { .. } => "run_tainted",
            Self::NetworkState { .. } => "network_state",
            Self::SettingsChanged { .. } => "settings_changed",
            Self::Notice { .. } => "notice",
            Self::Error { .. } => "error",
        }
    }

    /// True for ephemeral events (`seq = 0`, never persisted) (§5.2).
    #[must_use]
    pub fn is_ephemeral(&self) -> bool {
        matches!(
            self,
            Self::AssistantTextDelta { .. }
                | Self::ReasoningDelta { .. }
                | Self::ToolOutputDelta { .. }
                | Self::ShellOutputDelta { .. }
        )
    }
}

/// Event envelope (§5.1). `seq == 0` marks an ephemeral event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub ts: i64,
    pub session_id: SessionId,
    pub run_id: Option<RunId>,
    pub turn_id: Option<TurnId>,
    #[serde(flatten)]
    pub kind: EventKind,
}

impl Event {
    /// Creates an ephemeral event (seq 0).
    #[must_use]
    pub fn ephemeral(
        session_id: SessionId,
        run_id: Option<RunId>,
        turn_id: Option<TurnId>,
        kind: EventKind,
    ) -> Self {
        Self {
            seq: 0,
            ts: crate::now_ms(),
            session_id,
            run_id,
            turn_id,
            kind,
        }
    }
}

/// Sink used by lower layers (providers, tools, agents) to publish events
/// without depending on `dg-bus`.
pub trait EventSink: Send + Sync {
    /// Publishes a persistent (or, for ephemeral kinds, transient) event.
    fn emit(
        &self,
        session_id: &SessionId,
        run_id: Option<&RunId>,
        turn_id: Option<&TurnId>,
        kind: EventKind,
    );
}

/// Shared event sink handle.
pub type SharedEventSink = Arc<dyn EventSink>;

/// Streaming delta observer for ephemeral token/tool output events.
pub trait DeltaSink: Send + Sync {
    /// Called for each streaming delta before the final response is persisted.
    fn on_delta(&self, call_id: &str, event: &crate::model::StreamEvent);
}
