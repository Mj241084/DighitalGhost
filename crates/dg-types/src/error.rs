//! Error types and provider error classification (§7.6).

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Unified error type for DigitalGhost core.
#[derive(Debug, Error)]
pub enum DgError {
    #[error("storage error: {0}")]
    Storage(String),
    #[error("secret error: {0}")]
    Secret(String),
    #[error("provider error: {0}")]
    Provider(String),
    #[error("process error: {0}")]
    Process(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("cancelled")]
    Cancelled,
    #[error("config error: {0}")]
    Config(String),
    #[error("io error: {0}")]
    Io(String),
}

impl From<std::io::Error> for DgError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value.to_string())
    }
}

/// Canonical result alias.
pub type Result<T> = std::result::Result<T, DgError>;

/// Error classes from §7.6, used by the retry/fallback executor and `usage.error_class`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    RateLimit,
    Overloaded,
    Timeout,
    Network,
    Auth,
    Quota,
    ContextLength,
    BadRequest,
    ContentFilter,
    Cancelled,
    Unknown,
}

impl ErrorClass {
    /// Stable snake_case name stored in `usage.error_class`.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::RateLimit => "rate_limit",
            Self::Overloaded => "overloaded",
            Self::Timeout => "timeout",
            Self::Network => "network",
            Self::Auth => "auth",
            Self::Quota => "quota",
            Self::ContextLength => "context_length",
            Self::BadRequest => "bad_request",
            Self::ContentFilter => "content_filter",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }

    /// Parses a class name produced by [`Self::as_str`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "rate_limit" => Self::RateLimit,
            "overloaded" => Self::Overloaded,
            "timeout" => Self::Timeout,
            "network" => Self::Network,
            "auth" => Self::Auth,
            "quota" => Self::Quota,
            "context_length" => Self::ContextLength,
            "bad_request" => Self::BadRequest,
            "content_filter" => Self::ContentFilter,
            "cancelled" => Self::Cancelled,
            "unknown" => Self::Unknown,
            _ => return None,
        })
    }

    /// True for network-layer failures that never affect key health or step
    /// failure budgets (§24.2).
    #[must_use]
    pub fn is_network_layer(&self) -> bool {
        matches!(self, Self::Network)
    }
}
