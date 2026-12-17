//! Endpoint quirks, auth headers and effort mapping (§7.1, §7.4).

use std::time::Duration;

use dg_store::EndpointRow;
use dg_types::{Effort, Endpoint, ModelError, Protocol, Quirks};
use serde_json::Value;

/// Longest default stream silence before the idle timeout fires (§7.1).
pub const DEFAULT_STREAM_IDLE_TIMEOUT_S: u64 = 90;

/// Anthropic API version header default (§7.1).
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";

/// Parses an endpoint's `quirks_json`; malformed JSON falls back to defaults.
#[must_use]
pub fn parse_quirks(json: &str) -> Quirks {
    serde_json::from_str(json).unwrap_or_default()
}

/// Builds the shared [`Endpoint`] view from a storage row.
pub fn endpoint_from_row(row: &EndpointRow) -> Result<Endpoint, ModelError> {
    let protocol = Protocol::from_name(&row.protocol).ok_or_else(|| {
        ModelError::new(
            dg_types::ErrorClass::BadRequest,
            format!(
                "endpoint `{}` has unknown protocol `{}`",
                row.name, row.protocol
            ),
        )
    })?;
    let headers: Value = serde_json::from_str(&row.headers_json).unwrap_or(Value::Null);
    Ok(Endpoint {
        id: row.id.clone(),
        name: row.name.clone(),
        protocol,
        base_url: row.base_url.clone(),
        headers,
        quirks: parse_quirks(&row.quirks_json),
        enabled: row.enabled,
    })
}

/// Authentication material derived from `quirks.auth`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthParts {
    /// Request headers carrying the credential.
    pub headers: Vec<(String, String)>,
    /// Query parameters carrying the credential (`query:<name>`).
    pub query: Vec<(String, String)>,
}

/// Builds the credential parts for a request.
///
/// Defaults per protocol: `openai_*` → `Authorization: Bearer`, `anthropic` →
/// `x-api-key` plus `anthropic-version`, `gemini` → `x-goog-api-key` (§7.1).
#[must_use]
pub fn auth_parts(protocol: Protocol, quirks: &Quirks, key: &str) -> AuthParts {
    let mode = quirks
        .auth
        .clone()
        .unwrap_or_else(|| default_auth(protocol).to_owned());
    let mut parts = AuthParts::default();
    if let Some(name) = mode.strip_prefix("query:") {
        parts.query.push((name.to_owned(), key.to_owned()));
    } else if let Some(name) = mode.strip_prefix("header:") {
        parts.headers.push((name.to_owned(), key.to_owned()));
    } else {
        match mode.as_str() {
            "bearer" => parts
                .headers
                .push(("authorization".to_owned(), format!("Bearer {key}"))),
            "x-api-key" => parts.headers.push(("x-api-key".to_owned(), key.to_owned())),
            "x-goog-api-key" => parts
                .headers
                .push(("x-goog-api-key".to_owned(), key.to_owned())),
            // `none` and unknown values send no credential.
            _ => {}
        }
    }
    if protocol == Protocol::Anthropic {
        parts
            .headers
            .push(("anthropic-version".to_owned(), anthropic_version(quirks)));
    }
    parts
}

fn default_auth(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::OpenaiChat | Protocol::OpenaiResponses => "bearer",
        Protocol::Anthropic => "x-api-key",
        Protocol::Gemini => "x-goog-api-key",
    }
}

/// Anthropic version header value (§7.1).
#[must_use]
pub fn anthropic_version(quirks: &Quirks) -> String {
    quirks
        .anthropic_version
        .clone()
        .unwrap_or_else(|| DEFAULT_ANTHROPIC_VERSION.to_owned())
}

/// JSON merge-patch for an effort level from a model's `effort_map` (§7.4).
#[must_use]
pub fn effort_patch(effort_map: &Value, effort: Effort) -> Option<Value> {
    let patch = effort_map.get(effort.as_str())?;
    if patch.is_null() {
        None
    } else {
        Some(patch.clone())
    }
}

/// Parameters that must never be sent: `drop_params` plus `learned_drop` (§7.1).
#[must_use]
pub fn dropped_params(quirks: &Quirks) -> Vec<String> {
    let mut out = quirks.drop_params.clone();
    out.extend(quirks.learned_drop.iter().cloned());
    out
}

/// Stream silence budget for this endpoint (§7.1 `stream_idle_timeout_s`).
#[must_use]
pub fn stream_idle_timeout(quirks: &Quirks, default_s: u64) -> Duration {
    let secs = quirks.stream_idle_timeout_s.unwrap_or(default_s);
    Duration::from_secs(secs.max(1))
}

/// Model-listing path for this endpoint (§7.1 `models_path`).
#[must_use]
pub fn models_path(quirks: &Quirks) -> String {
    quirks
        .models_path
        .clone()
        .unwrap_or_else(|| "/models".to_owned())
}

/// Joins a base URL with a path, keeping exactly one separator.
#[must_use]
pub fn join_url(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    if path.is_empty() {
        return base.to_owned();
    }
    if path.starts_with('/') {
        format!("{base}{path}")
    } else {
        format!("{base}/{path}")
    }
}

/// True when the endpoint asks for explicit Anthropic cache breakpoints (§6.4).
#[must_use]
pub fn uses_cache_breakpoints(protocol: Protocol, quirks: &Quirks) -> bool {
    match quirks.cache_mode.as_deref() {
        Some("anthropic_breakpoints") => true,
        Some("auto" | "none") => false,
        _ => protocol == Protocol::Anthropic,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_defaults_per_protocol() {
        let quirks = Quirks::default();
        let openai = auth_parts(Protocol::OpenaiChat, &quirks, "sk-1");
        assert_eq!(
            openai.headers,
            vec![("authorization".to_owned(), "Bearer sk-1".to_owned())]
        );
        let anthropic = auth_parts(Protocol::Anthropic, &quirks, "sk-2");
        assert!(
            anthropic
                .headers
                .contains(&("anthropic-version".to_owned(), "2023-06-01".to_owned()))
        );
        let gemini = auth_parts(Protocol::Gemini, &quirks, "g-1");
        assert_eq!(
            gemini.headers,
            vec![("x-goog-api-key".to_owned(), "g-1".to_owned())]
        );
    }

    #[test]
    fn auth_query_and_custom_header_modes() {
        let quirks = Quirks {
            auth: Some("query:key".to_owned()),
            ..Quirks::default()
        };
        let parts = auth_parts(Protocol::Gemini, &quirks, "g-2");
        assert_eq!(parts.query, vec![("key".to_owned(), "g-2".to_owned())]);
        assert!(parts.headers.is_empty());

        let quirks = Quirks {
            auth: Some("header:X-Custom".to_owned()),
            ..Quirks::default()
        };
        let parts = auth_parts(Protocol::OpenaiChat, &quirks, "k");
        assert_eq!(parts.headers, vec![("X-Custom".to_owned(), "k".to_owned())]);
    }

    #[test]
    fn effort_patch_reads_default_maps() {
        let map = Protocol::Anthropic.default_effort_map();
        let patch = effort_patch(&map, Effort::High).expect("high patch");
        assert_eq!(patch["thinking"]["budget_tokens"], 16384);
        assert!(effort_patch(&map, Effort::Minimal).is_none());
    }

    #[test]
    fn endpoint_row_conversion_rejects_unknown_protocol() {
        let row = EndpointRow {
            id: dg_types::EndpointId::new("ep1"),
            name: "bad".to_owned(),
            protocol: "nope".to_owned(),
            base_url: "https://example.test".to_owned(),
            headers_json: "{}".to_owned(),
            quirks_json: "not json".to_owned(),
            enabled: true,
            created_at: 0,
        };
        assert!(endpoint_from_row(&row).is_err());

        let row = EndpointRow {
            protocol: "anthropic".to_owned(),
            ..row
        };
        let ep = endpoint_from_row(&row).expect("endpoint");
        assert_eq!(ep.protocol, Protocol::Anthropic);
        assert_eq!(ep.quirks, Quirks::default());
    }

    #[test]
    fn url_join_keeps_single_separator() {
        assert_eq!(
            join_url("https://api.test/v1/", "/chat/completions"),
            "https://api.test/v1/chat/completions"
        );
    }
}
