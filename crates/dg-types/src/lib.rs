//! Core IDs, canonical message types, events, errors, and shared contracts (no I/O).
//!
//! This crate is the dependency root of the workspace: it performs no I/O and
//! depends on no other workspace crate (§3.2).

pub mod error;
pub mod event;
pub mod ids;
pub mod message;
pub mod model;
pub mod permission;
pub mod redact;
pub mod state;
pub mod usage;

pub use error::{DgError, ErrorClass, Result};
pub use event::{Event, EventKind, EventSink, Origin};
pub use ids::*;
pub use message::{Block, Message, MsgState, Opaque, Role, TextKind};
pub use model::*;
pub use permission::*;
pub use redact::Redactor;
pub use state::SessionState;
pub use usage::*;

/// Current unix time in milliseconds.
#[must_use]
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Generates a new ULID string (26 chars) for long-lived entity IDs (§5.5).
#[must_use]
pub fn new_ulid() -> String {
    ulid::Ulid::new().to_string()
}

/// Generates a new short-ID value (6 chars) from the §5.5 alphabet.
#[must_use]
pub fn new_short_id() -> String {
    const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
    let mut bytes = [0u8; 6];
    // Failure of the OS CSPRNG is unrecoverable for ID generation.
    getrandom::fill(&mut bytes).expect("OS CSPRNG unavailable");
    bytes
        .iter()
        .map(|b| char::from(ALPHABET[usize::from(b & 0x1f)]))
        .collect()
}
