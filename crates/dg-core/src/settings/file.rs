//! Loading `config.toml` (§27.5).
//!
//! A syntax error never rewrites the file and never takes the application down:
//! the last good configuration stays in memory and the settings UI goes read-only.

use std::path::Path;

use serde_json::{Map, Value};

/// Result of reading a configuration file.
#[derive(Debug, Clone, Default)]
pub struct LoadResult {
    /// The parsed table (empty when the file is missing or broken).
    pub map: Map<String, Value>,
    /// `Some(message)` when the file exists but could not be parsed.
    pub syntax_error: Option<String>,
    /// `Some(message)` when the file exists but could not be read at all.
    pub read_error: Option<String>,
}

impl LoadResult {
    /// True when the file is present and parseable.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.syntax_error.is_none() && self.read_error.is_none()
    }
}

/// Reads and parses `path`. A missing file is not an error (defaults apply).
#[must_use]
pub fn load(path: &Path) -> LoadResult {
    if !path.exists() {
        return LoadResult::default();
    }
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            return LoadResult {
                read_error: Some(format!("could not read {}: {e}", path.display())),
                ..LoadResult::default()
            };
        }
    };
    parse(&text)
}

/// Parses TOML text into a JSON object map.
#[must_use]
pub fn parse(text: &str) -> LoadResult {
    match text.parse::<toml::Table>() {
        Ok(table) => match serde_json::to_value(table) {
            Ok(Value::Object(map)) => LoadResult {
                map,
                ..LoadResult::default()
            },
            Ok(_) => LoadResult {
                syntax_error: Some("the configuration is not a table".to_owned()),
                ..LoadResult::default()
            },
            Err(e) => LoadResult {
                syntax_error: Some(format!("could not convert the configuration: {e}")),
                ..LoadResult::default()
            },
        },
        Err(e) => LoadResult {
            syntax_error: Some(e.to_string()),
            ..LoadResult::default()
        },
    }
}

/// `--set key=value` pairs, in registry order-independent form (§27.2).
#[must_use]
pub fn parse_set(values: &[String]) -> (Map<String, Value>, Vec<String>) {
    let mut map = Map::new();
    let mut errors = vec![];
    for raw in values {
        let Some((k, v)) = raw.split_once('=') else {
            errors.push(format!("`{raw}` is not of the form key=value"));
            continue;
        };
        let key = k.trim();
        if key.is_empty() {
            errors.push(format!("`{raw}` has an empty key"));
            continue;
        }
        let value: Value =
            serde_json::from_str(v).unwrap_or_else(|_| Value::String(v.trim().to_owned()));
        map.insert(key.to_owned(), value);
    }
    (map, errors)
}
