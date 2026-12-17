//! Permission model shared between the engine, tools, and core (§8.4).

use serde::{Deserialize, Serialize};

/// Session mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Safe,
    Unrestricted,
}

impl Mode {
    /// Database / config string.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Safe => "safe",
            Self::Unrestricted => "unrestricted",
        }
    }

    /// Parses a mode name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "safe" => Some(Self::Safe),
            "unrestricted" => Some(Self::Unrestricted),
            _ => None,
        }
    }
}

/// Permission categories from the §8.4 table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionCategory {
    ReadProject,
    ReadProtected,
    ReadOutside,
    WriteProject,
    WriteProtected,
    WriteOutside,
    DestructiveWrite,
    ShellReadonly,
    ShellOther,
    ShellDangerous,
    NetworkShell,
    ProcessPersistent,
    McpTool,
    AgentSpawn,
    Web,
}

impl PermissionCategory {
    /// Stable snake_case name used in rules, logs, and events.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ReadProject => "read_project",
            Self::ReadProtected => "read_protected",
            Self::ReadOutside => "read_outside",
            Self::WriteProject => "write_project",
            Self::WriteProtected => "write_protected",
            Self::WriteOutside => "write_outside",
            Self::DestructiveWrite => "destructive_write",
            Self::ShellReadonly => "shell_readonly",
            Self::ShellOther => "shell_other",
            Self::ShellDangerous => "shell_dangerous",
            Self::NetworkShell => "network_shell",
            Self::ProcessPersistent => "process_persistent",
            Self::McpTool => "mcp_tool",
            Self::AgentSpawn => "agent_spawn",
            Self::Web => "web",
        }
    }

    /// Parses a category name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "read_project" => Self::ReadProject,
            "read_protected" => Self::ReadProtected,
            "read_outside" => Self::ReadOutside,
            "write_project" => Self::WriteProject,
            "write_protected" => Self::WriteProtected,
            "write_outside" => Self::WriteOutside,
            "destructive_write" => Self::DestructiveWrite,
            "shell_readonly" => Self::ShellReadonly,
            "shell_other" => Self::ShellOther,
            "shell_dangerous" => Self::ShellDangerous,
            "network_shell" => Self::NetworkShell,
            "process_persistent" => Self::ProcessPersistent,
            "mcp_tool" => Self::McpTool,
            "agent_spawn" => Self::AgentSpawn,
            "web" => Self::Web,
            _ => return None,
        })
    }

    /// True when the category is allowed without asking in `safe` mode (§8.4).
    #[must_use]
    pub fn auto_allowed_in_safe(&self) -> bool {
        matches!(
            self,
            // `shell_readonly` is allowed in safe as long as the classifier proved a
            // safe path (§8.4); anything unsafe is classified as a stricter category.
            Self::ReadProject
                | Self::WriteProject
                | Self::AgentSpawn
                | Self::Web
                | Self::ShellReadonly
        )
    }

    /// True for categories that always need explicit confirmation in `safe`.
    #[must_use]
    pub fn asks_in_safe(&self) -> bool {
        matches!(
            self,
            Self::ReadProtected
                | Self::ReadOutside
                | Self::WriteProtected
                | Self::WriteOutside
                | Self::DestructiveWrite
                | Self::ShellOther
                | Self::ShellDangerous
                | Self::NetworkShell
                | Self::ProcessPersistent
                | Self::McpTool
        )
    }
}

/// One permission requirement produced by `Tool::classify` or the shell classifier.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionNeed {
    pub category: PermissionCategory,
    /// One-line summary for the permission card.
    pub summary: String,
    /// Full command or path detail shown on the card.
    pub detail: String,
    /// Extra risk explanation (red for `shell_dangerous`).
    pub risk_reason: Option<String>,
    /// Pattern proposed for "Allow for session" rules.
    pub rule_pattern: Option<String>,
    /// When true the engine asks even if the category is auto-allowed (e.g. shell redirects).
    #[serde(default)]
    pub force_ask: bool,
}

impl PermissionNeed {
    /// Creates a need with summary and detail.
    #[must_use]
    pub fn new(
        category: PermissionCategory,
        summary: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            category,
            summary: summary.into(),
            detail: detail.into(),
            risk_reason: None,
            rule_pattern: None,
            force_ask: false,
        }
    }

    /// Attaches a risk reason.
    #[must_use]
    pub fn with_risk(mut self, reason: impl Into<String>) -> Self {
        self.risk_reason = Some(reason.into());
        self
    }

    /// Attaches a proposed rule pattern.
    #[must_use]
    pub fn with_pattern(mut self, pattern: impl Into<String>) -> Self {
        self.rule_pattern = Some(pattern.into());
        self
    }

    /// Forces an explicit confirmation even for auto-allowed categories.
    #[must_use]
    pub fn always_ask(mut self) -> Self {
        self.force_ask = true;
        self
    }
}

/// Rule scope (`permission_rules.scope`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleScope {
    Global,
    Project,
    Session,
}

impl RuleScope {
    /// Stable database string.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
            Self::Session => "session",
        }
    }

    /// Parses a scope name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "global" => Self::Global,
            "project" => Self::Project,
            "session" => Self::Session,
            _ => return None,
        })
    }
}

/// Rule decision (`permission_rules.decision`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleDecision {
    Allow,
    Deny,
}

impl RuleDecision {
    /// Stable database string.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        }
    }

    /// Parses a decision name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "allow" => Self::Allow,
            "deny" => Self::Deny,
            _ => return None,
        })
    }
}

/// A persisted permission rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRule {
    pub id: String,
    pub scope: RuleScope,
    pub scope_id: Option<String>,
    pub category: PermissionCategory,
    pub pattern: String,
    pub decision: RuleDecision,
    pub created_at: i64,
}

/// User's answer to a permission request (§8.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum Decision {
    AllowOnce,
    AllowSession,
    AllowAlways { scope: RuleScope },
    Deny,
    DenyWithMessage { message: String },
}

impl Decision {
    /// Short label stored in `permission_log.decision` and events.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::AllowOnce => "allow_once",
            Self::AllowSession => "allow_session",
            Self::AllowAlways { .. } => "allow_always",
            Self::Deny => "deny",
            Self::DenyWithMessage { .. } => "deny_with_message",
        }
    }

    /// True when the decision grants access.
    #[must_use]
    pub fn is_allow(&self) -> bool {
        matches!(
            self,
            Self::AllowOnce | Self::AllowSession | Self::AllowAlways { .. }
        )
    }
}

/// Result of resolving a permission or question request (§2.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ResolveOutcome {
    Applied,
    AlreadyResolved {
        by: crate::event::Origin,
        decision: String,
    },
}

/// Rule evaluation result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleMatch {
    Allow(PermissionRule),
    Deny(PermissionRule),
}
