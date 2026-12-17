//! Public types of the core handle (§2.3).

use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use dg_types::{Block, Effort, Event, Mode, ModelId, SessionId};

/// Options for a new session.
#[derive(Debug, Clone, Default)]
pub struct SessionOpts {
    /// Optional title; the first-message fallback is used when absent (§6.7).
    pub title: Option<String>,
    /// Session mode; falls back to `defaults.mode`.
    pub mode: Option<Mode>,
    /// Model preselected for the session.
    pub model: Option<ModelId>,
    /// Thinking effort; falls back to `defaults.effort`.
    pub effort: Option<Effort>,
}

/// One user message, with attachments.
#[derive(Debug, Clone, Default)]
pub struct UserInput {
    /// Message text.
    pub text: String,
    /// Attached blocks (images, files).
    pub attachments: Vec<Block>,
}

/// What [`crate::Core::cancel_turn`] should stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelScope {
    /// The running turn only.
    Turn,
    /// The turn, the session's shells, and (phase 3) background sub-agents.
    All,
}

/// What [`crate::Core::revert_turn`] should restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevertScope {
    /// Every file the turn touched.
    Turn,
    /// A single file.
    File(PathBuf),
}

pub use dg_tools::RevertOutcome;

/// A stream of bus events (§5.2).
pub type EventStream = Pin<Box<dyn futures_util::Stream<Item = Event> + Send>>;

/// Factory for an extra tool (phase 3/4 tools and test stubs).
pub type ToolFactory = Arc<dyn Fn() -> Box<dyn dg_tools::Tool> + Send + Sync>;

/// Restricts a subscription to one session.
#[derive(Clone, Debug, Default)]
pub struct EventFilter {
    /// Only events of this session.
    pub session: Option<SessionId>,
}

impl EventFilter {
    /// Filter for a single session.
    #[must_use]
    pub fn session(s: &SessionId) -> Self {
        Self {
            session: Some(s.clone()),
        }
    }

    pub(crate) fn accepts(&self, e: &Event) -> bool {
        self.session.as_ref().is_none_or(|s| *s == e.session_id)
    }
}
