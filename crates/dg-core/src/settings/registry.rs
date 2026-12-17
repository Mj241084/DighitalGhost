//! The single source of truth for every tunable (§27.3, §28).
//!
//! Validation, the commented `config.toml` template, `config.schema.json`, the
//! `--dump-config` output and the consuming `*Settings` structs are all derived
//! from [`REGISTRY`]. Nothing else may invent a key (§28.14).

use std::sync::LazyLock;

use serde_json::{Value, json};

/// Type and allowed range of a setting.
#[derive(Clone, Debug)]
pub enum Ty {
    /// Boolean.
    Bool,
    /// Integer with an inclusive range.
    Int(i64, i64),
    /// Float with an inclusive range.
    Float(f64, f64),
    /// Free-form string.
    Str,
    /// One of a fixed set of names.
    Enum(&'static [&'static str]),
    /// List of strings.
    StrList,
    /// Free-form table (string keys).
    Table,
    /// Nullable variant of another type.
    Opt(Box<Ty>),
}

/// When a change takes effect (§27.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Apply {
    /// Immediately.
    Live,
    /// Only for sessions created after the change.
    NewSession,
    /// Requires an application restart.
    Restart,
}

/// How a higher layer combines with the value below it (§27.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Merge {
    /// The higher layer replaces the value.
    Replace,
    /// Lists are appended without duplicates.
    Append,
    /// Tables are merged key by key.
    Deep,
}

/// Layers a key may be set from (§27.7).
#[derive(Clone, Copy, Debug)]
pub struct Scopes {
    /// Global (`config.toml`).
    pub g: bool,
    /// Project (`project.toml`, only with Trust).
    pub p: bool,
    /// Session override.
    pub s: bool,
}

/// One registered setting.
#[derive(Debug)]
pub struct SettingDef {
    /// Dotted key, e.g. `agent.max_steps_main`.
    pub key: &'static str,
    /// Type and range.
    pub ty: Ty,
    /// Default value.
    pub default: Value,
    /// Layers the key may be set from.
    pub scopes: Scopes,
    /// When a change applies.
    pub apply: Apply,
    /// How lists/tables merge across layers.
    pub merge: Merge,
    /// Global-only keys are never read from `project.toml` or a session (§27.7).
    pub sensitive: bool,
    /// One-line help shown in the settings UI and the config template.
    pub help: &'static str,
    /// Hidden behind `ui.developer_mode` in the UI (§27.6).
    pub advanced: bool,
    /// Former key names accepted when loading (§27.4 `config_version`).
    pub aliases: &'static [&'static str],
}

fn scopes(s: &str) -> Scopes {
    Scopes {
        g: s.contains('G'),
        p: s.contains('P'),
        s: s.contains('S'),
    }
}

fn apply_of(a: char) -> Apply {
    match a {
        'L' => Apply::Live,
        'N' => Apply::NewSession,
        _ => Apply::Restart,
    }
}

fn def(
    key: &'static str,
    ty: Ty,
    default: Value,
    scopes_str: &str,
    apply: char,
    help: &'static str,
) -> SettingDef {
    SettingDef {
        key,
        ty,
        default,
        scopes: scopes(scopes_str),
        apply: apply_of(apply),
        merge: Merge::Replace,
        sensitive: false,
        help,
        advanced: false,
        aliases: &[],
    }
}

fn int(
    k: &'static str,
    d: i64,
    min: i64,
    max: i64,
    s: &str,
    a: char,
    h: &'static str,
) -> SettingDef {
    def(k, Ty::Int(min, max), json!(d), s, a, h)
}

fn flag(k: &'static str, d: bool, s: &str, a: char, h: &'static str) -> SettingDef {
    def(k, Ty::Bool, json!(d), s, a, h)
}

fn float(
    k: &'static str,
    d: f64,
    min: f64,
    max: f64,
    s: &str,
    a: char,
    h: &'static str,
) -> SettingDef {
    def(k, Ty::Float(min, max), json!(d), s, a, h)
}

fn text(k: &'static str, d: &str, s: &str, a: char, h: &'static str) -> SettingDef {
    def(k, Ty::Str, json!(d), s, a, h)
}

fn opt_text(k: &'static str, s: &str, a: char, h: &'static str) -> SettingDef {
    def(k, Ty::Opt(Box::new(Ty::Str)), Value::Null, s, a, h)
}

fn opt_int(k: &'static str, s: &str, a: char, h: &'static str) -> SettingDef {
    def(
        k,
        Ty::Opt(Box::new(Ty::Int(0, i64::MAX))),
        Value::Null,
        s,
        a,
        h,
    )
}

fn opt_float(k: &'static str, s: &str, a: char, h: &'static str) -> SettingDef {
    def(
        k,
        Ty::Opt(Box::new(Ty::Float(0.0, 1_000_000.0))),
        Value::Null,
        s,
        a,
        h,
    )
}

fn choice(
    k: &'static str,
    opts: &'static [&'static str],
    d: &str,
    s: &str,
    a: char,
    h: &'static str,
) -> SettingDef {
    def(k, Ty::Enum(opts), json!(d), s, a, h)
}

fn list(k: &'static str, d: Value, s: &str, a: char, h: &'static str) -> SettingDef {
    def(k, Ty::StrList, d, s, a, h)
}

fn table(k: &'static str, d: Value, s: &str, a: char, h: &'static str) -> SettingDef {
    def(k, Ty::Table, d, s, a, h)
}

impl SettingDef {
    /// Marks the key global-only (§27.7).
    #[must_use]
    fn sensitive(mut self) -> Self {
        self.sensitive = true;
        self
    }

    /// Merges lists across layers instead of replacing them (§27.2).
    #[must_use]
    fn append(mut self) -> Self {
        self.merge = Merge::Append;
        self
    }

    /// Merges tables across layers key by key (§27.2).
    #[must_use]
    fn deep(mut self) -> Self {
        self.merge = Merge::Deep;
        self
    }

    /// Hidden behind `ui.developer_mode` (§27.6).
    #[must_use]
    fn advanced(mut self) -> Self {
        self.advanced = true;
        self
    }
}

/// Keys that belong to a later phase (their feature does not exist yet, §27.8).
pub const DEFERRED: &[&str] = &[
    "telegram.",
    "images.",
    "look.",
    "vision.",
    "transcript.",
    "attachments.",
    "firecrawl.",
    "web.",
    "main_direct_web_tools",
    "skills.",
    "mcp.",
    "memory.",
    "ui.",
];

/// True when `key` belongs to a later phase.
#[must_use]
pub fn is_deferred(key: &str) -> bool {
    DEFERRED.iter().any(|p| key.starts_with(p))
}

/// Every key of phase 1 (§28.1–§28.7, §28.11, §28.13).
pub static REGISTRY: LazyLock<Vec<SettingDef>> = LazyLock::new(|| {
    vec![
        // ---------------------------------------------------------------- §28.1
        choice(
            "defaults.mode",
            &["safe", "unrestricted"],
            "safe",
            "GS",
            'N',
            "Default mode of new sessions",
        )
        .sensitive(),
        opt_text(
            "defaults.main_model",
            "GP",
            'N',
            "Default model of the main agent",
        ),
        text(
            "defaults.effort",
            "default",
            "GP",
            'N',
            "Default thinking effort",
        ),
        list(
            "prompt.agents_md_names",
            json!(["AGENTS.md"]),
            "GP",
            'N',
            "Project instruction file names",
        ),
        list(
            "prompt.instructions_files",
            json!([]),
            "G",
            'N',
            "Extra global instruction files (on top of DG_HOME/instructions.md)",
        ),
        flag(
            "prompt.include_memory",
            true,
            "GS",
            'N',
            "Inject memory into the system prompt",
        ),
        flag(
            "prompt.date_reminder",
            true,
            "G",
            'L',
            "Announce the date change in reminders",
        ),
        flag(
            "keep_awake_while_running",
            true,
            "G",
            'L',
            "Keep the system awake while work is running",
        ),
        int(
            "keep_awake.release_s",
            60,
            0,
            3600,
            "G",
            'L',
            "Release keep-awake this long after going idle",
        ),
        int(
            "keep_awake.max_wait_s",
            28800,
            1,
            604_800,
            "G",
            'L',
            "Keep-awake ceiling while waiting for the user",
        ),
        int(
            "keep_awake.warn_lead_s",
            600,
            1,
            3600,
            "G",
            'L',
            "Warn this long before the keep-awake ceiling releases",
        ),
        text(
            "git.path",
            "auto",
            "G",
            'R',
            "git executable (`auto` = PATH)",
        )
        .sensitive(),
        int(
            "git.status_timeout_ms",
            2000,
            1,
            600_000,
            "G",
            'L',
            "Timeout of the dirty-status query",
        ),
        int(
            "git.cache_s",
            3,
            0,
            3600,
            "G",
            'L',
            "Branch-name cache lifetime",
        ),
        // ---------------------------------------------------------------- §28.2
        int(
            "agent.max_steps_main",
            200,
            1,
            10_000,
            "GPS",
            'L',
            "Step cap of one main-agent turn",
        ),
        int(
            "agent.max_steps_sub",
            60,
            1,
            10_000,
            "GP",
            'L',
            "Step cap of a sub-agent",
        ),
        int(
            "agent.max_parallel_subagents",
            4,
            1,
            32,
            "G",
            'L',
            "Concurrent sub-agents",
        ),
        int(
            "agent.max_depth",
            1,
            1,
            2,
            "G",
            'L',
            "Allowed sub-agent nesting depth",
        ),
        int(
            "agent.wall_time_s",
            1800,
            1,
            604_800,
            "GP",
            'L',
            "Wall-time cap of a sub-agent",
        ),
        opt_float(
            "agent.sub_cost_cap_usd",
            "GP",
            'L',
            "Cost cap of one agent (empty = no cap)",
        ),
        flag(
            "agent.auto_wake_on_agent_done",
            true,
            "G",
            'L',
            "Wake an idle agent when a background agent finishes",
        ),
        flag(
            "agent.wake_on_shell_exit",
            false,
            "G",
            'L',
            "Wake an idle agent when a background shell exits",
        ),
        int(
            "agent.report_inline_chars",
            2500,
            100,
            100_000,
            "G",
            'L',
            "Inline budget of an agent report",
        ),
        int(
            "agent.empty_response_retries",
            1,
            0,
            5,
            "G",
            'L',
            "Retries for an empty model response",
        ),
        // ---------------------------------------------------------------- §28.3
        int(
            "tools.max_result_chars",
            30_000,
            1000,
            1_000_000,
            "GP",
            'L',
            "Maximum tool-result size",
        ),
        int(
            "tools.parallel_max",
            8,
            1,
            32,
            "G",
            'L',
            "Concurrent parallel tools",
        ),
        table(
            "tools.timeout",
            json!({}),
            "G",
            'L',
            "Per-tool timeouts: `<tool>` = seconds",
        ),
        int(
            "tools.read_file.default_limit",
            2000,
            1,
            100_000,
            "GP",
            'L',
            "Lines per read_file page",
        ),
        int(
            "tools.read_file.max_line_chars",
            2000,
            100,
            100_000,
            "G",
            'L',
            "Truncate longer lines",
        ),
        int(
            "tools.read_file.whole_max_mb",
            2,
            1,
            1024,
            "G",
            'L',
            "Files above this size need an explicit range",
        ),
        int(
            "tools.grep.head_limit",
            200,
            1,
            100_000,
            "GP",
            'L',
            "grep result cap",
        ),
        int(
            "tools.glob.max_results",
            500,
            1,
            100_000,
            "G",
            'L',
            "glob result cap",
        ),
        int(
            "tools.list_dir.max_entries",
            500,
            1,
            100_000,
            "G",
            'L',
            "list_dir entry cap",
        ),
        int(
            "tools.outline.default_depth",
            2,
            1,
            20,
            "G",
            'L',
            "Default outline depth",
        ),
        int(
            "tools.repo_map.default_tokens",
            2000,
            100,
            100_000,
            "GP",
            'L',
            "Default repo_map budget",
        ),
        float(
            "guard.mass_delete_ratio",
            0.70,
            0.1,
            1.0,
            "G",
            'L',
            "Removed-lines ratio that triggers destructive_write",
        ),
        int(
            "guard.mass_delete_min_lines",
            40,
            1,
            100_000,
            "G",
            'L',
            "Minimum file lines for the mass-delete guard",
        ),
        int(
            "guard.stale_check_max_files",
            200,
            1,
            10_000,
            "G",
            'L',
            "Files checked for external changes",
        ),
        int(
            "outputs.retention_days",
            14,
            0,
            3650,
            "G",
            'L',
            "Retention of outputs/ and reports/ per session",
        ),
        int(
            "outputs.max_mb",
            500,
            1,
            100_000,
            "G",
            'L',
            "Size cap of outputs/ per project (oldest first)",
        ),
        flag(
            "snapshots.enabled",
            true,
            "G",
            'L',
            "Snapshot before a write (disabling breaks turn revert)",
        ),
        int(
            "snapshots.retention_days",
            30,
            0,
            3650,
            "G",
            'L',
            "Snapshot retention (0 = forever)",
        ),
        flag(
            "edit.no_match_hint",
            true,
            "G",
            'L',
            "Show the nearest block on edit no_match",
        ),
        // ---------------------------------------------------------------- §28.4
        flag(
            "context.auto_compact",
            true,
            "GPS",
            'L',
            "Automatic compaction",
        ),
        float(
            "context.compact_threshold",
            0.80,
            0.1,
            0.99,
            "GPS",
            'L',
            "Context ratio that triggers compaction",
        ),
        int(
            "context.keep_turns",
            4,
            0,
            100,
            "GPS",
            'L',
            "Turns kept verbatim after compaction",
        ),
        int(
            "context.summary_max_tokens",
            2500,
            100,
            100_000,
            "G",
            'L',
            "Summary output cap",
        ),
        int(
            "context.fallback_window_tokens",
            100_000,
            1000,
            10_000_000,
            "G",
            'L',
            "Assumed window when the model window is unknown",
        ),
        int(
            "context.prune_result_chars",
            2000,
            100,
            1_000_000,
            "G",
            'L',
            "Prune tool results above this size when compacting",
        ),
        int(
            "context.image_tokens_estimate",
            1500,
            1,
            100_000,
            "G",
            'L',
            "Initial token estimate per image",
        ),
        float(
            "ctx.warn_yellow",
            0.70,
            0.1,
            1.0,
            "G",
            'L',
            "Context counter turns yellow at this ratio",
        ),
        float(
            "ctx.warn_red",
            0.90,
            0.1,
            1.0,
            "G",
            'L',
            "Context counter turns red at this ratio",
        ),
        // ---------------------------------------------------------------- §28.5
        int(
            "model.max_concurrent",
            8,
            1,
            128,
            "G",
            'L',
            "Concurrent model calls overall",
        ),
        int(
            "model.per_endpoint",
            4,
            1,
            64,
            "G",
            'L',
            "Concurrent calls per endpoint",
        ),
        flag(
            "model.main_fallback_chain",
            false,
            "G",
            'L',
            "Use a fallback chain for the main agent",
        ),
        int(
            "model.main_retries",
            3,
            0,
            20,
            "G",
            'L',
            "Transient-error attempts for the main agent",
        ),
        opt_float(
            "model.temperature",
            "GS",
            'L',
            "Sampling temperature (empty = provider default)",
        ),
        opt_int(
            "model.max_output_tokens",
            "GPS",
            'L',
            "Output token cap (empty = provider default)",
        ),
        flag(
            "model.cache_hints",
            true,
            "G",
            'L',
            "Send cache breakpoints",
        ),
        flag(
            "model.replay_opaque",
            true,
            "G",
            'N',
            "Replay opaque reasoning of the same model",
        ),
        int(
            "chain.max_failures",
            3,
            1,
            20,
            "G",
            'L',
            "Default max_failures of a new chain step",
        ),
        int(
            "stream.idle_timeout_s",
            90,
            1,
            3600,
            "G",
            'L',
            "Allowed stream silence",
        ),
        int(
            "stream.connect_timeout_s",
            15,
            1,
            600,
            "G",
            'L',
            "Connection timeout",
        ),
        int(
            "request.timeout_main_s",
            600,
            1,
            86_400,
            "G",
            'L',
            "Per-attempt cap of the main agent",
        ),
        int(
            "request.timeout_sub_s",
            300,
            1,
            86_400,
            "G",
            'L',
            "Per-attempt cap of everything else",
        ),
        int(
            "backoff.base_ms",
            500,
            1,
            600_000,
            "G",
            'L',
            "Exponential backoff base",
        ),
        int("backoff.cap_s", 20, 1, 3600, "G", 'L', "Backoff cap"),
        float(
            "backoff.jitter",
            0.25,
            0.0,
            1.0,
            "G",
            'L',
            "Backoff jitter ratio",
        ),
        int(
            "backoff.retry_after_max_s",
            60,
            0,
            3600,
            "G",
            'L',
            "Upper bound honoured for Retry-After",
        ),
        int(
            "key.cooldown_429_s",
            60,
            1,
            86_400,
            "G",
            'L',
            "Key cooldown after 429",
        ),
        int(
            "key.cooldown_max_s",
            900,
            1,
            604_800,
            "G",
            'L',
            "Ceiling of the doubling cooldown",
        ),
        int(
            "key.cooldown_quota_s",
            3600,
            1,
            604_800,
            "G",
            'L',
            "Key cooldown after a quota or billing error",
        ),
        choice(
            "usage.cache_price_fallback",
            &["input", "unpriced"],
            "input",
            "G",
            'L',
            "Price of cache tokens when the model has none",
        ),
        // ---------------------------------------------------------------- §28.6
        choice(
            "shell.default",
            &["pwsh", "powershell", "cmd", "bash"],
            "pwsh",
            "G",
            'N',
            "Shell flavour",
        )
        .sensitive(),
        text("shell.path", "auto", "G", 'N', "Explicit shell executable").sensitive(),
        flag("shell.profile", false, "G", 'N', "Load the shell profile"),
        table(
            "shell.env",
            json!({}),
            "G",
            'N',
            "Extra shell environment variables",
        )
        .sensitive()
        .deep(),
        int(
            "shell.foreground_timeout_s",
            180,
            1,
            86_400,
            "GPS",
            'L',
            "shell_run deadline before promotion to background",
        ),
        choice(
            "shell.on_timeout",
            &["promote", "kill"],
            "promote",
            "GP",
            'L',
            "What happens when a foreground shell times out",
        ),
        int(
            "shell.max_timeout_s",
            1800,
            1,
            86_400,
            "G",
            'L',
            "Ceiling of a model-requested timeout_s",
        ),
        int(
            "shell.wait_max_s",
            1800,
            1,
            86_400,
            "G",
            'L',
            "shell_wait ceiling",
        ),
        int(
            "shell.output_tail_lines",
            40,
            1,
            10_000,
            "G",
            'L',
            "Tail lines returned when a run is promoted",
        ),
        int("shell.max_live", 8, 1, 64, "G", 'L', "Live shell ceiling"),
        int(
            "shell.max_persistent",
            3,
            1,
            32,
            "G",
            'L',
            "Persistent shell ceiling",
        ),
        int(
            "shell.log_cap_mb",
            50,
            1,
            10_000,
            "G",
            'L',
            "Log size cap per shell",
        ),
        int(
            "shell.ring_buffer_kb",
            256,
            16,
            65_536,
            "G",
            'L',
            "In-memory ring buffer per shell",
        ),
        int(
            "shell.line_max_chars",
            4000,
            100,
            1_000_000,
            "G",
            'L',
            "Truncate longer output lines",
        ),
        int(
            "shell.idle_prompt_s",
            30,
            1,
            3600,
            "GP",
            'L',
            "Silence before a shell counts as waiting_input",
        ),
        // ---------------------------------------------------------------- §28.7
        int(
            "permissions.timeout_min",
            30,
            0,
            1440,
            "G",
            'L',
            "Wait before auto-deny (0 = forever)",
        )
        .sensitive(),
        list(
            "permissions.protected_paths",
            json!([
                "**/.env*",
                "**/*.pem",
                "**/*.key",
                "**/id_rsa*",
                "**/.ssh/**",
                "**/.git/**",
                "**/.DigitalGhost/**",
                "**/.agents/**",
                "**/AGENTS.md",
            ]),
            "G",
            'L',
            "Globs classified as read_protected and write_protected",
        )
        .sensitive(),
        list(
            "permissions.protected_paths_extra",
            json!([]),
            "GP",
            'L',
            "Additional protected globs; a project may only add",
        )
        .append(),
        list(
            "permissions.readonly_commands",
            json!([
                "ls",
                "dir",
                "pwd",
                "where",
                "cat",
                "type",
                "Get-Content",
                "more",
                "rg",
                "Select-String",
                "findstr",
                "git status",
                "git diff",
                "git log",
                "git show",
                "git blame",
                "git rev-parse",
                "git ls-files",
            ]),
            "G",
            'L',
            "Commands classified as shell_readonly",
        )
        .sensitive()
        .advanced(),
        list(
            "permissions.dangerous_patterns",
            json!([
                "rm -rf",
                "Remove-Item -Recurse",
                "del /s",
                "format",
                "git push --force",
                "git reset --hard",
                "git clean",
                "curl|sh",
                "iwr|iex",
                "-EncodedCommand",
            ]),
            "G",
            'L',
            "Patterns classified as shell_dangerous",
        )
        .sensitive()
        .advanced(),
        list(
            "permissions.network_commands",
            json!(["pip", "npm", "pnpm", "curl", "wget"]),
            "G",
            'L',
            "Commands classified as network_shell",
        )
        .sensitive()
        .advanced(),
        flag(
            "permissions.read_protected_ask",
            true,
            "G",
            'L',
            "Ask before reading secret files in safe mode",
        )
        .sensitive(),
        choice(
            "permissions.remember_default_scope",
            &["session", "project", "global"],
            "session",
            "G",
            'L',
            "Default scope of the Allow button",
        )
        .sensitive(),
        // --------------------------------------------------------------- §28.11
        text(
            "net.proxy",
            "system",
            "G",
            'N',
            "system, none, or an explicit http:// / socks5:// proxy",
        )
        .sensitive(),
        int(
            "net.wait_max_min",
            30,
            0,
            1440,
            "G",
            'L',
            "waiting_network ceiling (0 = unlimited)",
        )
        .sensitive(),
        int(
            "net.circuit_failures",
            3,
            1,
            20,
            "G",
            'L',
            "Consecutive failures that open the circuit",
        )
        .sensitive(),
        int(
            "net.circuit_open_s",
            30,
            1,
            3600,
            "G",
            'L',
            "How long the circuit stays open",
        )
        .sensitive(),
        int(
            "net.probe_min_s",
            5,
            1,
            3600,
            "G",
            'L',
            "Lower bound of the connection-probe backoff",
        )
        .sensitive(),
        int(
            "net.probe_max_s",
            30,
            1,
            3600,
            "G",
            'L',
            "Upper bound of the connection-probe backoff",
        )
        .sensitive(),
        int(
            "net.tcp_keepalive_s",
            30,
            1,
            3600,
            "G",
            'R',
            "TCP keepalive",
        )
        .sensitive(),
        int(
            "net.http2_keepalive_s",
            15,
            1,
            3600,
            "G",
            'R',
            "HTTP/2 ping interval",
        )
        .sensitive(),
        int(
            "net.pool_idle_s",
            30,
            1,
            3600,
            "G",
            'R',
            "Idle connection lifetime",
        )
        .sensitive(),
        opt_text("net.doh_url", "G", 'R', "DNS-over-HTTPS URL (empty = off)").sensitive(),
        // --------------------------------------------------------------- §28.13
        choice(
            "logs.level",
            &["trace", "debug", "info", "warn", "error"],
            "info",
            "G",
            'L',
            "Log level",
        ),
        int("logs.retention_days", 7, 0, 3650, "G", 'L', "Log retention"),
        flag(
            "logs.debug_wire",
            false,
            "G",
            'L',
            "Log provider requests and responses",
        )
        .sensitive(),
        int(
            "logs.wire_cap_mb",
            200,
            1,
            100_000,
            "G",
            'L',
            "Wire-log size cap",
        ),
        int(
            "logs.wire_retention_days",
            3,
            0,
            3650,
            "G",
            'L',
            "Wire-log retention",
        ),
        int(
            "db.backup_keep",
            5,
            0,
            100,
            "G",
            'L',
            "Database backups kept",
        ),
        int(
            "db.checkpoint_days",
            7,
            1,
            365,
            "G",
            'L',
            "checkpoint + optimize interval",
        ),
        int(
            "config.backup_keep",
            10,
            0,
            100,
            "G",
            'L',
            "config.toml backups kept",
        ),
        int(
            "data.usage_retention_days",
            0,
            0,
            3650,
            "G",
            'L',
            "Usage retention (0 = forever)",
        ),
        int(
            "data.events_retention_days",
            0,
            0,
            3650,
            "G",
            'L',
            "Old session-event retention (0 = forever)",
        ),
        int(
            "store.batch_ms",
            50,
            1,
            1000,
            "G",
            'R',
            "writer batching window",
        ),
        int(
            "store.batch_ops",
            64,
            1,
            4096,
            "G",
            'R',
            "writer batch size",
        ),
        int(
            "events.bus_capacity",
            8192,
            16,
            1_000_000,
            "G",
            'R',
            "Event-bus capacity",
        ),
        int(
            "events.max_payload_kb",
            256,
            1,
            10_240,
            "G",
            'L',
            "Event payload cap",
        ),
    ]
});

/// Looks a key up in the registry.
#[must_use]
pub fn get(key: &str) -> Option<&'static SettingDef> {
    REGISTRY.iter().find(|d| d.key == key)
}

/// Resolves an old key name to its current one (§27.4).
#[must_use]
pub fn resolve_alias(key: &str) -> Option<&'static str> {
    REGISTRY
        .iter()
        .find(|d| d.aliases.contains(&key))
        .map(|d| d.key)
}

/// The closest registered key to an unknown one, for the "did you mean" hint (§27.5).
#[must_use]
pub fn nearest(key: &str) -> Option<&'static str> {
    fn distance(a: &str, b: &str) -> usize {
        let mut prev: Vec<usize> = (0..=b.len()).collect();
        let mut cur = vec![0usize; b.len() + 1];
        for (i, ca) in a.bytes().enumerate() {
            cur[0] = i + 1;
            for (j, cb) in b.bytes().enumerate() {
                let cost = usize::from(ca != cb);
                cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
            }
            std::mem::swap(&mut prev, &mut cur);
        }
        prev[b.len()]
    }
    let mut best: Option<(usize, &'static str)> = None;
    for d in REGISTRY.iter() {
        let dist = distance(key, d.key);
        if best.is_none_or(|(b, _)| dist < b) {
            best = Some((dist, d.key));
        }
    }
    best.filter(|(d, _)| *d <= 12).map(|(_, k)| k)
}
