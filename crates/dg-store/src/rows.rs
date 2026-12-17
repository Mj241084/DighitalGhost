//! Row structs mirroring the §4.4 schema.

use dg_types::{
    Effort, EndpointId, KeyId, Mode, ModelId, PermissionCategory, Prices, ProjectId, RawUsage,
    RuleDecision, RuleScope, RunId, SessionId, ShellId, TurnId,
};
use serde::{Deserialize, Serialize};

/// `projects` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub id: ProjectId,
    pub name: String,
    pub path: String,
    pub path_key: String,
    pub created_at: i64,
    pub last_opened_at: Option<i64>,
    pub settings_json: String,
}

/// `sessions` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub project_id: ProjectId,
    pub title: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub mode: Mode,
    pub model_id: Option<String>,
    pub effort: Option<String>,
    pub archived: bool,
    pub meta_json: String,
}

/// `agent_runs.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    Main,
    Sub,
}

impl RunKind {
    /// Stable database string.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Sub => "sub",
        }
    }

    /// Parses a kind name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "main" => Some(Self::Main),
            "sub" => Some(Self::Sub),
            _ => None,
        }
    }
}

/// `agent_runs` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentRun {
    pub id: RunId,
    pub short_id: Option<String>,
    pub session_id: SessionId,
    pub parent_run_id: Option<RunId>,
    pub profile: String,
    pub kind: RunKind,
    pub mode: Option<String>,
    pub status: String,
    pub tainted: bool,
    pub tainted_source: Option<String>,
    pub task: Option<String>,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub last_report_line: Option<String>,
    pub report_path: Option<String>,
    pub summary: Option<String>,
    pub steps: u32,
}

/// `turns` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    pub id: TurnId,
    pub session_id: SessionId,
    pub run_id: RunId,
    pub idx: u32,
    pub status: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub steps: u32,
    pub wait_ms: u64,
}

/// `messages` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageRow {
    pub id: i64,
    pub session_id: SessionId,
    pub run_id: RunId,
    pub turn_id: TurnId,
    pub seq: i64,
    pub role: String,
    pub blocks_json: String,
    pub state: String,
    pub model_id: Option<String>,
    pub created_at: i64,
}

/// `compactions` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionRow {
    pub id: String,
    pub run_id: RunId,
    pub ts: i64,
    pub from_msg_seq: Option<i64>,
    pub to_msg_seq: Option<i64>,
    pub summary_msg_id: Option<i64>,
    pub tokens_before: Option<i64>,
    pub tokens_after: Option<i64>,
    pub model_id: Option<String>,
}

/// `endpoints` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndpointRow {
    pub id: EndpointId,
    pub name: String,
    pub protocol: String,
    pub base_url: String,
    pub headers_json: String,
    pub quirks_json: String,
    pub enabled: bool,
    pub created_at: i64,
}

/// `endpoint_keys` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndpointKey {
    pub id: KeyId,
    pub endpoint_id: EndpointId,
    pub label: String,
    pub secret_id: String,
    pub enabled: bool,
    pub status: String,
    pub cooldown_until: Option<i64>,
    pub last_error: Option<String>,
}

/// `models` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRow {
    pub id: ModelId,
    pub endpoint_id: EndpointId,
    pub remote_id: String,
    pub display_name: Option<String>,
    pub context_window: Option<u32>,
    pub max_output: Option<u32>,
    pub supports_tools: bool,
    pub supports_vision: bool,
    pub supports_reasoning: bool,
    pub effort_levels_json: Option<String>,
    pub effort_map_json: Option<String>,
    pub price_in: Option<f64>,
    pub price_out: Option<f64>,
    pub price_cache_read: Option<f64>,
    pub price_cache_write: Option<f64>,
    pub hidden: bool,
    pub overrides_json: String,
    pub fetched_at: Option<i64>,
}

impl ModelRow {
    /// Builds the shared [`dg_types::ModelConfig`] view.
    #[must_use]
    pub fn to_config(&self) -> dg_types::ModelConfig {
        let effort_levels = self
            .effort_levels_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Vec<Effort>>(s).ok())
            .unwrap_or_default();
        let effort_map = self
            .effort_map_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .unwrap_or(serde_json::Value::Null);
        dg_types::ModelConfig {
            id: self.id.clone(),
            endpoint_id: self.endpoint_id.clone(),
            remote_id: self.remote_id.clone(),
            display_name: self.display_name.clone(),
            context_window: self.context_window,
            max_output: self.max_output,
            supports_tools: self.supports_tools,
            supports_vision: self.supports_vision,
            supports_reasoning: self.supports_reasoning,
            effort_levels,
            effort_map,
            prices: Prices {
                input: self.price_in,
                output: self.price_out,
                cache_read: self.price_cache_read,
                cache_write: self.price_cache_write,
            },
            hidden: self.hidden,
        }
    }
}

/// `chains` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChainStep {
    pub profile: String,
    pub position: u32,
    pub model_id: ModelId,
    pub effort: Option<String>,
    pub key_ids_json: Option<String>,
    pub max_failures: u32,
    pub timeout_s: Option<u32>,
    pub params_json: String,
}

/// `usage` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageRow {
    pub id: i64,
    pub session_id: String,
    pub run_id: String,
    pub profile: String,
    pub ts: i64,
    pub endpoint_id: Option<String>,
    pub model_id: Option<String>,
    pub key_id: Option<String>,
    pub usage: RawUsage,
    pub cost_usd: Option<f64>,
    pub latency_ms: Option<u64>,
    pub ok: bool,
    pub error_class: Option<String>,
    pub attempt: u32,
    pub estimated: bool,
}

impl UsageRow {
    /// Converts to the shared report record type.
    #[must_use]
    pub fn to_record(&self) -> dg_types::UsageRecord {
        dg_types::UsageRecord {
            id: self.id,
            session_id: self.session_id.clone(),
            run_id: self.run_id.clone(),
            profile: self.profile.clone(),
            ts: self.ts,
            endpoint_id: self.endpoint_id.clone(),
            model_id: self.model_id.clone(),
            key_id: self.key_id.clone(),
            usage: self.usage,
            cost_usd: self.cost_usd,
            latency_ms: self.latency_ms,
            ok: self.ok,
            error_class: self.error_class.clone(),
            attempt: self.attempt,
            estimated: self.estimated,
        }
    }
}

/// New usage row (id assigned by SQLite).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewUsageRow {
    pub session_id: String,
    pub run_id: String,
    pub profile: String,
    pub ts: i64,
    pub endpoint_id: Option<String>,
    pub model_id: Option<String>,
    pub key_id: Option<String>,
    pub usage: RawUsage,
    pub cost_usd: Option<f64>,
    pub latency_ms: Option<u64>,
    pub ok: bool,
    pub error_class: Option<String>,
    pub attempt: u32,
    pub estimated: bool,
}

/// `file_states` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileStateRow {
    pub run_id: RunId,
    pub path: String,
    pub hash: String,
    pub mtime_ns: i64,
    pub size: i64,
    pub ranges: Vec<(u32, u32)>,
    pub total_lines: u32,
    pub complete: bool,
    pub origin: String,
    pub updated_at: i64,
}

/// `snapshots` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotRow {
    pub id: String,
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub path: String,
    pub path_display: String,
    pub existed: bool,
    pub blob_sha256: Option<String>,
    pub created_at: i64,
    /// Hash the turn produced for `path`; `None` with `after_set = true` means "removed by the turn".
    pub after_sha256: Option<String>,
    /// True once the write of this turn completed and `after_sha256` is authoritative.
    pub after_set: bool,
}

/// `shells` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShellRow {
    pub id: ShellId,
    pub session_id: SessionId,
    pub run_id: Option<RunId>,
    pub kind: String,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub flavor: Option<String>,
    pub status: String,
    pub exit_code: Option<i32>,
    pub pid: Option<u32>,
    pub log_path: Option<String>,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
}

/// `permission_rules` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleRow {
    pub id: String,
    pub scope: RuleScope,
    pub scope_id: Option<String>,
    pub category: PermissionCategory,
    pub pattern: String,
    pub decision: RuleDecision,
    pub created_at: i64,
}

/// `permission_log` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionLogRow {
    pub id: String,
    pub session_id: SessionId,
    pub run_id: Option<RunId>,
    pub tool: String,
    pub category: String,
    pub summary: String,
    pub decision: String,
    pub decided_by: String,
    pub requested_at: i64,
    pub decided_at: Option<i64>,
}

/// `trusted_files` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrustedFile {
    pub project_id: ProjectId,
    pub rel_path: String,
    pub kind: String,
    pub content_hash: String,
    pub decision: String,
    pub decided_at: i64,
}

/// Result of deleting a session/project: files that must be cleaned up.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CleanupReport {
    pub removed_paths: Vec<String>,
    pub failed_paths: Vec<String>,
    pub orphan_snapshots: Vec<String>,
}
