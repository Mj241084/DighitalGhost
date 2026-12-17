//! Shared canonical ↔ native conversion helpers (§6.2, §7.2).

use std::collections::HashMap;

use dg_types::Block;
use serde_json::{Map, Value};

/// RFC 7386-style JSON merge patch, used for `effort_map`, `extra_body` and
/// step `params_json` (§7.2).
///
/// * both objects → merge key by key (recursively),
/// * a `null` in the patch removes the key,
/// * anything else replaces the value.
pub fn merge_patch(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(target), Value::Object(patch)) => {
            for (key, value) in patch {
                if value.is_null() {
                    target.remove(key);
                } else {
                    let entry = target.entry(key.clone()).or_insert(Value::Null);
                    merge_patch(entry, value);
                }
            }
        }
        (target, patch) => *target = patch.clone(),
    }
}

/// Mutable access to a JSON object, creating one when the value is not an object.
pub fn ensure_object(value: &mut Value) -> &mut Map<String, Value> {
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }
    value.as_object_mut().expect("value made into an object")
}

/// Reads a dotted path (`a.b.c`) out of a JSON value.
#[must_use]
pub fn path_get<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = value;
    for part in path.split('.') {
        current = current.get(part)?;
    }
    Some(current)
}

/// Reads a dotted path as `u64` (accepts floats that are whole numbers).
#[must_use]
pub fn path_get_u64(value: &Value, path: &str) -> Option<u64> {
    let found = path_get(value, path)?;
    found
        .as_u64()
        .or_else(|| found.as_f64().map(|f| f.max(0.0) as u64))
}

/// Copies a nested value onto a dotted path.
pub fn path_set(value: &mut Value, path: &str, new: Value) {
    let mut parts = path.split('.').peekable();
    let mut current = ensure_object(value);
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            current.insert(part.to_owned(), new);
            return;
        }
        current = ensure_object(current.entry(part.to_owned()).or_insert(Value::Null));
    }
}

/// Removes the given top-level keys from a request body (§7.1 `drop_params`).
pub fn remove_keys(body: &mut Value, keys: &[String]) {
    if let Value::Object(map) = body {
        for key in keys {
            map.remove(key);
        }
    }
}

/// Renders a block list as plain text (tool results, fallbacks).
#[must_use]
pub fn blocks_to_text(blocks: &[Block]) -> String {
    let mut out = String::new();
    for block in blocks {
        if let Some(text) = block_to_text_line(block) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&text);
        }
    }
    out
}

/// Text line for one block; `None` for blocks dropped from a request.
#[must_use]
pub fn block_to_text_line(block: &Block) -> Option<String> {
    match block {
        Block::Text { text, .. } => Some(text.clone()),
        // §7.8 fallback: without an image resolver (phase 3 image store) a block
        // that only carries an image id is sent as its id.
        Block::Image { image_id } => Some(format!("[image {image_id}]")),
        Block::File { path, mime, note } => Some(match note {
            Some(note) => format!("[file {path} ({mime})] {note}"),
            None => format!("[file {path} ({mime})]"),
        }),
        Block::Reasoning { .. } | Block::ToolUse { .. } | Block::ToolResult { .. } => None,
    }
}

/// Bidirectional canonical ↔ provider tool-name map (§7.2, §15.3).
///
/// Provider names must match `[a-zA-Z0-9_-]{1,64}`; longer names are truncated and
/// disambiguated with a four-character hash so the mapping stays injective.
#[derive(Debug, Default, Clone)]
pub struct ToolNameMap {
    forward: HashMap<String, String>,
    reverse: HashMap<String, String>,
}

impl ToolNameMap {
    /// Creates an empty map.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Provider-safe name for `canonical`.
    pub fn native(&mut self, canonical: &str) -> String {
        if let Some(existing) = self.forward.get(canonical) {
            return existing.clone();
        }
        let mut native: String = canonical
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .take(64)
            .collect();
        if native.is_empty() {
            native.push_str("tool");
        }
        if native.len() >= 64 {
            let hash = fnv1a(canonical) & 0xffff;
            native.truncate(59);
            native.push('_');
            native.push_str(&format!("{hash:04x}"));
        }
        // Two different canonical names can collapse onto the same native name.
        if self.reverse.contains_key(&native) {
            let hash = fnv1a(canonical) & 0xffff;
            native.truncate(59);
            native.push('_');
            native.push_str(&format!("{hash:04x}"));
        }
        self.forward.insert(canonical.to_owned(), native.clone());
        self.reverse.insert(native.clone(), canonical.to_owned());
        native
    }

    /// Canonical name for a provider name (identity when unknown).
    #[must_use]
    pub fn canonical(&self, native: &str) -> String {
        self.reverse
            .get(native)
            .cloned()
            .unwrap_or_else(|| native.to_owned())
    }
}

/// FNV-1a hash used for name disambiguation (no crypto requirement).
#[must_use]
pub fn fnv1a(text: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in text.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Internally generated tool-call id for providers without one (§6.2).
#[must_use]
pub fn synthetic_call_id() -> String {
    format!("call_{}", dg_types::new_ulid())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_patch_merges_and_deletes() {
        let mut target = serde_json::json!({"a": 1, "b": {"c": 2, "d": 3}, "e": 4});
        merge_patch(
            &mut target,
            &serde_json::json!({"b": {"c": null, "z": 9}, "e": 5, "f": true}),
        );
        assert_eq!(
            target,
            serde_json::json!({"a": 1, "b": {"d": 3, "z": 9}, "e": 5, "f": true})
        );
    }

    #[test]
    fn path_helpers_read_and_write_nested_values() {
        let value = serde_json::json!({"usage": {"cached": 7}});
        assert_eq!(path_get_u64(&value, "usage.cached"), Some(7));
        assert_eq!(path_get_u64(&value, "usage.missing"), None);
        let mut target = serde_json::json!({});
        path_set(
            &mut target,
            "generationConfig.thinkingConfig.thinkingBudget",
            1024.into(),
        );
        assert_eq!(
            target,
            serde_json::json!({"generationConfig": {"thinkingConfig": {"thinkingBudget": 1024}}})
        );
    }

    #[test]
    fn tool_names_are_sanitised_and_reversible() {
        let mut map = ToolNameMap::new();
        let native = map.native("mcp__server__tool.with/slash");
        assert!(
            native
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        );
        assert_eq!(map.canonical(&native), "mcp__server__tool.with/slash");

        let long = "x".repeat(200);
        let truncated = map.native(&long);
        assert!(truncated.len() <= 64);
        assert_eq!(map.canonical(&truncated), long);
    }

    #[test]
    fn block_text_placeholders_cover_non_text_blocks() {
        let blocks = vec![
            Block::text("hello"),
            Block::Image {
                image_id: dg_types::ImageId::new("img_abc123"),
            },
        ];
        assert_eq!(blocks_to_text(&blocks), "hello\n[image img_abc123]");
    }
}
