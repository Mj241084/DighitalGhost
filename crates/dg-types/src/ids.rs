//! Newtype identifiers (§5.5).

use std::fmt;
use std::ops::Deref;

use serde::{Deserialize, Serialize};

macro_rules! id_type {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            /// Creates a new identifier from any string-like value.
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            /// Borrows the identifier as a string slice.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Returns true when the identifier is empty.
            #[must_use]
            pub fn is_empty(&self) -> bool {
                self.0.is_empty()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl Deref for $name {
            type Target = str;
            fn deref(&self) -> &str {
                &self.0
            }
        }
    };
}

id_type!(
    /// Project identifier (ULID).
    ProjectId
);
id_type!(
    /// Session identifier (ULID).
    SessionId
);
id_type!(
    /// Agent run identifier (ULID).
    RunId
);
id_type!(
    /// Turn identifier (ULID).
    TurnId
);
id_type!(
    /// Model identifier (ULID).
    ModelId
);
id_type!(
    /// Endpoint identifier (ULID).
    EndpointId
);
id_type!(
    /// Permission or question request identifier (6-char short ID).
    ReqId
);
id_type!(
    /// Shell identifier (`sh_` + 6-char short ID).
    ShellId
);
id_type!(
    /// Image identifier (`img_` + 6-char short ID).
    ImageId
);
id_type!(
    /// Sub-agent short identifier (6-char short ID).
    AgentId
);
id_type!(
    /// Internal ULID used to name derived artifact files (§6.3, §19.4).
    CallUid
);
id_type!(
    /// Compaction row identifier (ULID).
    CompactionId
);
id_type!(
    /// Permission rule identifier (ULID).
    RuleId
);
id_type!(
    /// Endpoint key identifier (ULID).
    KeyId
);
id_type!(
    /// Secret identifier (ULID).
    SecretId
);
id_type!(
    /// Skill identifier (ULID).
    SkillId
);

/// Message row identifier (`messages.id`).
pub type MessageId = i64;

/// Usage row identifier (`usage.id`).
pub type UsageId = i64;

impl From<&String> for ProjectId {
    fn from(value: &String) -> Self {
        Self(value.clone())
    }
}
