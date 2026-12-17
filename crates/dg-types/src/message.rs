//! Canonical message format (§6.2): provider-independent, append-only history.

use serde::{Deserialize, Serialize};

use crate::ids::{EndpointId, ImageId, MessageId, ModelId};
use crate::model::Protocol;

/// Message author role. Tool results are blocks inside `User` messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

/// Persisted message state (`messages.state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MsgState {
    #[default]
    Complete,
    Interrupted,
    Compacted,
}

impl MsgState {
    /// Stable database string.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Interrupted => "interrupted",
            Self::Compacted => "compacted",
        }
    }

    /// Parses a database string.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "complete" => Self::Complete,
            "interrupted" => Self::Interrupted,
            "compacted" => Self::Compacted,
            _ => return None,
        })
    }
}

/// Kind of a text block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TextKind {
    #[default]
    Normal,
    Reminder,
    Summary,
}

/// Provider-opaque reasoning token replayed only to the same endpoint+model (§6.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Opaque {
    pub endpoint_id: EndpointId,
    pub model_id: ModelId,
    pub protocol: Protocol,
    pub data: serde_json::Value,
}

/// Canonical content block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
        #[serde(default)]
        kind: TextKind,
    },
    Image {
        image_id: ImageId,
    },
    Reasoning {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opaque: Option<Opaque>,
    },
    ToolUse {
        call_id: String,
        name: String,
        input: serde_json::Value,
    },
    ToolResult {
        call_id: String,
        content: Vec<Block>,
        #[serde(default)]
        is_error: bool,
    },
    File {
        path: String,
        mime: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
}

impl Block {
    /// Convenience constructor for a normal text block.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            kind: TextKind::Normal,
        }
    }

    /// Convenience constructor for a reminder text block.
    #[must_use]
    pub fn reminder(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            kind: TextKind::Reminder,
        }
    }

    /// Convenience constructor for a summary text block.
    #[must_use]
    pub fn summary(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            kind: TextKind::Summary,
        }
    }

    /// Returns the plain text when this block is a `Text` block.
    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text, .. } => Some(text),
            _ => None,
        }
    }
}

/// Canonical message row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    #[serde(default)]
    pub id: MessageId,
    pub role: Role,
    pub blocks: Vec<Block>,
    #[serde(default)]
    pub state: MsgState,
}

impl Message {
    /// Creates a message with a fresh (unpersisted) id.
    #[must_use]
    pub fn new(role: Role, blocks: Vec<Block>) -> Self {
        Self {
            id: 0,
            role,
            blocks,
            state: MsgState::Complete,
        }
    }

    /// Creates a user message with a single text block.
    #[must_use]
    pub fn user_text(text: impl Into<String>) -> Self {
        Self::new(Role::User, vec![Block::text(text)])
    }

    /// All `ToolUse` blocks in this message.
    pub fn tool_uses(&self) -> impl Iterator<Item = (&str, &str, &serde_json::Value)> {
        self.blocks.iter().filter_map(|b| match b {
            Block::ToolUse {
                call_id,
                name,
                input,
            } => Some((call_id.as_str(), name.as_str(), input)),
            _ => None,
        })
    }

    /// Concatenation of all normal text blocks (used for previews and summaries).
    #[must_use]
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            if let Block::Text { text, .. } = block {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
        out
    }
}
