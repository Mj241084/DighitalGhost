//! Agent loop, context manager, compaction, and the main-run runtime (§6).
//!
//! Tools run only through `dg_tools::ToolRegistry`; model calls only through the
//! `ModelCaller` trait of `dg-types` (§3.2, §6.1).

pub mod compaction;
pub mod history;
pub mod prompt;
pub mod reminders;
pub mod request;
pub mod runtime;
pub mod status;
pub mod taint;
pub mod tokens;
pub mod turn;

pub use runtime::{AgentSettings, InboxItem, RunDeps, RunRuntime, Selection, SubmitOutcome};

/// Locks a std mutex, recovering from poisoning instead of panicking.
pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Serialization/storage failure helper for `?` in this crate.
pub(crate) fn jerr(e: impl std::fmt::Display) -> dg_types::DgError {
    dg_types::DgError::Storage(e.to_string())
}

/// Reads the run's current model/effort/mode selection.
pub(crate) fn lock_sel(rt: &RunRuntime) -> Selection {
    rt.selection
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Clears the token estimator; call it whenever the model changes (§7.8, §6.5).
pub fn reset_token_state(rt: &RunRuntime) {
    lock(&rt.tokens).reset();
}
