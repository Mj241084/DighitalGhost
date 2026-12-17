//! The settings architecture of §27/§28: one registry, layered values, files and
//! the services that keep them in sync.

pub mod bridge;
pub mod file;
pub mod layers;
pub mod registry;
pub mod save;
pub mod service;
pub mod template;

#[cfg(test)]
mod tests;

pub use layers::{ConfigIssue, EffectiveConfig, Layer, Layers};
pub use registry::{Apply, Merge, Scopes, SettingDef, Ty, get};
pub use service::ConfigService;
