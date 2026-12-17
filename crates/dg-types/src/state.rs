//! Session state derivation (§4.5).

use serde::{Deserialize, Serialize};

/// Observable session state, derived from the main run's status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Idle,
    Running,
    WaitingPermission,
    WaitingNetwork,
    WaitingUser,
    Error,
}

impl SessionState {
    /// Maps an `agent_runs.status` value to session state.
    #[must_use]
    pub fn from_run_status(status: &str) -> Self {
        match status {
            "running" => Self::Running,
            "waiting_permission" => Self::WaitingPermission,
            "waiting_network" => Self::WaitingNetwork,
            "waiting_user" => Self::WaitingUser,
            "error" => Self::Error,
            _ => Self::Idle,
        }
    }

    /// Stable string form.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::WaitingPermission => "waiting_permission",
            Self::WaitingNetwork => "waiting_network",
            Self::WaitingUser => "waiting_user",
            Self::Error => "error",
        }
    }
}
