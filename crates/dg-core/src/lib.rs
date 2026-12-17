//! `CoreHandle`, the session manager, and the configuration / trust / keep-awake
//! services (§2.3, §27, §28).
//!
//! This crate wires the lower layers together: it is the only place that knows
//! about `dg-store`, `dg-bus`, `dg-providers`, `dg-tools` and `dg-agents` at once.

pub mod core;
pub mod keepawake;
pub mod keepawake_service;
pub mod maintenance;
pub mod project_dir;
pub mod settings;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod trust;
pub mod types;

pub use core::{Core, CoreHandle, CoreOptions, SessionEntry};
pub use keepawake::{Effect, KeepAwake, KeepAwakeBackend, KeepAwakeConfig};
pub use settings::{ConfigService, EffectiveConfig, Layer, Layers};
pub use trust::{TrustDecision, TrustState};
pub use types::{
    CancelScope, EventFilter, EventStream, RevertOutcome, RevertScope, SessionOpts, ToolFactory,
    UserInput,
};
