//! Tool contract, registry, guard, file/search/shell tools (§6.3, §8, §9).

pub mod ask_user;
pub mod failpoint;
pub mod fs_tools;
pub mod guard;
pub mod outputs;
pub mod registry;
pub mod shell_tools;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod win_proc;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dg_permissions::{PathPolicy, PermissionEngine, ShellFlavor};
use dg_store::Store;
use dg_types::{
    Block, CallUid, Concurrency, EventSink, Mode, PermissionNeed, Redactor, RunId, SessionId,
    ShellId, ToolSpec, TurnId,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub use guard::{Guard, RevertOutcome};
pub use registry::ToolRegistry;
pub use shell_tools::ShellManager;

/// Per-call context passed to tools (§8.2).
#[derive(Clone)]
pub struct ToolCtx {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub turn_id: TurnId,
    pub project_root: PathBuf,
    pub policy: Arc<PathPolicy>,
    pub mode: Mode,
    pub cancel: CancellationToken,
    pub call_id: String,
    pub call_uid: CallUid,
    pub events: Arc<dyn EventSink>,
    pub store: Store,
    pub permissions: PermissionEngine,
    pub guard: Arc<Guard>,
    pub shell_manager: Arc<ShellManager>,
    pub redactor: Redactor,
    pub settings: ToolSettings,
    pub project_trusted: bool,
    pub shell_flavor: ShellFlavor,
    pub max_payload_bytes: usize,
    /// Effective `permissions.timeout_min` (§28.7); `None` waits forever.
    pub permission_timeout: Option<Duration>,
}

/// Tunable tool settings mirrored from the Settings Registry (§28.3–§28.6).
#[derive(Debug, Clone)]
pub struct ToolSettings {
    pub max_result_chars: usize,
    pub read_default_limit: u32,
    pub read_max_line_chars: usize,
    pub read_whole_max_mb: u64,
    pub grep_head_limit: u32,
    pub glob_max_results: u32,
    pub list_dir_max_entries: u32,
    pub outline_default_depth: u32,
    pub repo_map_default_tokens: u32,
    pub mass_delete_ratio: f64,
    pub mass_delete_min_lines: u32,
    pub stale_check_max_files: u32,
    pub snapshots_enabled: bool,
    pub edit_no_match_hint: bool,
    pub shell_foreground_timeout_s: u64,
    pub shell_on_timeout: String,
    /// `shell.path` (§28.6): explicit shell executable, `None` = auto.
    pub shell_path: Option<String>,
    /// `shell.profile` (§28.6): load the shell profile.
    pub shell_profile: bool,
    /// `shell.env` (§28.6): extra environment variables for shells (never secrets).
    pub shell_env: std::collections::HashMap<String, String>,
    pub shell_max_timeout_s: u64,
    pub shell_wait_max_s: u64,
    /// Default `tail_lines` of `shell_output` (§9.2).
    pub shell_output_tail_lines: u32,
    /// `shell.output_tail_lines` (§28.6): lines returned when a run is promoted.
    pub shell_promote_tail_lines: u32,
    /// Default `max_output_chars` of `shell_run` (§9.2).
    pub shell_max_output_chars: usize,
    pub shell_max_live: usize,
    pub shell_max_persistent: usize,
    pub shell_log_cap_mb: u64,
    pub shell_ring_buffer_kb: usize,
    pub shell_line_max_chars: usize,
    pub shell_idle_prompt_s: u64,
    pub tool_timeouts_s: std::collections::HashMap<String, u64>,
}

impl Default for ToolSettings {
    fn default() -> Self {
        let mut tool_timeouts_s = std::collections::HashMap::new();
        for (name, secs) in [
            ("read_file", 10u64),
            ("grep", 30),
            ("glob", 15),
            ("list_dir", 15),
            ("outline", 20),
            ("repo_map", 20),
            ("write_file", 15),
            ("edit_file", 15),
            ("multi_edit", 15),
            ("delete_file", 15),
            ("move_file", 15),
            // Shell tools apply their own timeouts (`shell.max_timeout_s`); a registry
            // timeout would fight promotion and cancellation (§8.2).
            ("shell_run", 0),
            ("shell_start", 0),
            ("shell_exec", 0),
            ("shell_output", 10),
            ("shell_write", 10),
            ("shell_wait", 0),
            ("shell_kill", 10),
            ("shell_list", 10),
            ("ask_user", 0),
        ] {
            tool_timeouts_s.insert(name.to_owned(), secs);
        }
        Self {
            max_result_chars: 30_000,
            read_default_limit: 2000,
            read_max_line_chars: 2000,
            read_whole_max_mb: 2,
            grep_head_limit: 200,
            glob_max_results: 500,
            list_dir_max_entries: 500,
            outline_default_depth: 2,
            repo_map_default_tokens: 2000,
            mass_delete_ratio: 0.70,
            mass_delete_min_lines: 40,
            stale_check_max_files: 200,
            snapshots_enabled: true,
            edit_no_match_hint: true,
            shell_foreground_timeout_s: 180,
            shell_on_timeout: "promote".to_owned(),
            shell_path: None,
            shell_profile: false,
            shell_env: std::collections::HashMap::new(),
            shell_max_timeout_s: 1800,
            shell_wait_max_s: 1800,
            shell_output_tail_lines: 50,
            shell_promote_tail_lines: 40,
            shell_max_output_chars: 20_000,
            shell_max_live: 8,
            shell_max_persistent: 3,
            shell_log_cap_mb: 50,
            shell_ring_buffer_kb: 256,
            shell_line_max_chars: 4000,
            shell_idle_prompt_s: 30,
            tool_timeouts_s,
        }
    }
}

/// Result metadata for the UI tool card (§8.2).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolMeta {
    pub summary: String,
    pub file_changes: Vec<FileChangeInfo>,
    pub artifacts: Vec<String>,
    pub truncated: bool,
}

/// One file change produced by a tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileChangeInfo {
    pub path: String,
    pub op: String,
    pub added: u32,
    pub removed: u32,
    pub diff: Option<String>,
    pub diff_ref: Option<String>,
}

/// Tool output (§8.2).
#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub content: Vec<Block>,
    pub is_error: bool,
    pub meta: ToolMeta,
}

impl ToolOutput {
    /// Plain text output.
    #[must_use]
    pub fn text(text: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            content: vec![Block::text(text)],
            is_error: false,
            meta: ToolMeta {
                summary: summary.into(),
                ..Default::default()
            },
        }
    }

    /// Error output following `ERROR[code]: what. why. what to do.` (§8.2).
    #[must_use]
    pub fn error(code: &str, message: impl AsRef<str>) -> Self {
        let msg = format!("ERROR[{code}]: {}", message.as_ref());
        Self {
            content: vec![Block::text(msg.clone())],
            is_error: true,
            meta: ToolMeta {
                summary: format!("ERROR[{code}]"),
                ..Default::default()
            },
        }
    }

    /// Concatenated text content of this output.
    #[must_use]
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for block in &self.content {
            match block {
                Block::Text { text, .. } => out.push_str(text),
                Block::Image { image_id } => out.push_str(&format!("[image {image_id}]")),
                _ => {}
            }
        }
        out
    }
}

/// Tool contract (§8.2).
#[async_trait]
pub trait Tool: Send + Sync {
    /// Tool specification sent to providers.
    fn spec(&self) -> ToolSpec;

    /// Permission needs for this invocation (evaluated before `run`).
    fn classify(&self, input: &Value, ctx: &ToolCtx) -> Vec<PermissionNeed>;

    /// Executes the tool. Failures are returned as `ToolOutput` with `is_error = true`.
    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput;
}

/// Extracts a required string argument.
pub(crate) fn arg_str<'a>(input: &'a Value, key: &str) -> Result<&'a str, ToolOutput> {
    input.get(key).and_then(Value::as_str).ok_or_else(|| {
        ToolOutput::error(
            "invalid_args",
            format!("missing or non-string field `{key}`."),
        )
    })
}

/// Extracts an optional string argument.
pub(crate) fn arg_opt_str<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(Value::as_str)
}

/// Extracts an optional u64 argument.
pub(crate) fn arg_u64(input: &Value, key: &str, default: u64) -> u64 {
    input
        .get(key)
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().and_then(|i| u64::try_from(i).ok()))
        })
        .unwrap_or(default)
}

/// Extracts an optional bool argument.
pub(crate) fn arg_bool(input: &Value, key: &str, default: bool) -> bool {
    input.get(key).and_then(Value::as_bool).unwrap_or(default)
}

/// Helper to build a simple JSON schema object.
#[must_use]
pub fn object_schema(properties: Value, required: &[&str]) -> Value {
    serde_json::json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

/// Empty shell id helper for tests.
#[must_use]
pub fn new_shell_id() -> ShellId {
    ShellId::new(format!("sh_{}", dg_types::new_short_id()))
}

/// Convenience: creates a tool spec.
#[must_use]
pub fn spec(
    name: &str,
    description: &str,
    json_schema: Value,
    concurrency: Concurrency,
    default_timeout_s: u64,
) -> ToolSpec {
    ToolSpec {
        name: name.to_owned(),
        description: description.to_owned(),
        json_schema,
        concurrency,
        default_timeout_s,
    }
}
