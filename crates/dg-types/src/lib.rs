//! Core IDs, canonical message types, events, and errors (no I/O).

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
}

pub type Result<T> = std::result::Result<T, DgError>;

/// Supported LLM protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    OpenaiChat,
    OpenaiResponses,
    Anthropic,
    Gemini,
}
