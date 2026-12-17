//! HTTP/provider error classification (§7.6) and unsupported-parameter detection
//! (§7.1 `learned_drop`).

use std::sync::LazyLock;

use dg_types::{ErrorClass, ModelError, Protocol};
use regex::Regex;

/// Patterns for a request parameter the provider rejected.
static PARAM_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        // `Unsupported parameter: 'temperature'`, `unknown parameter "foo"`,
        // `Unrecognized request argument supplied: parallel_tool_calls`
        r#"(?i)(?:unsupported|unknown|unrecognized|unexpected|invalid)\s+(?:request\s+)?(?:parameter|argument|field|property)s?(?:\s+\w+)?\s*[:=]\s*[`'"]?([A-Za-z0-9_.\-]+)"#,
        // `Extra inputs are not permitted: foo`, `Additional properties are not allowed: bar`
        r#"(?i)(?:extra inputs|additional propert(?:y|ies)) (?:are|is) not (?:permitted|allowed)\s*[:=]?\s*[`'"]?([A-Za-z0-9_.\-]+)"#,
        // `The parameter 'x' is not supported`
        r#"(?i)(?:parameter|argument|field|property)s?\s+[`'"]([A-Za-z0-9_.\-]+)[`'"]"#,
        // `top_k is not supported by this model`
        r#"(?i)\b([A-Za-z_][A-Za-z0-9_.\-]*)\s+is\s+not\s+(?:supported|permitted|allowed|recognized)"#,
        // `model does not support the parameter 'x'`
        r#"(?i)does not support (?:the )?(?:parameter|argument|field|property)s?\s*[:=]?\s*[`'"]?([A-Za-z0-9_.\-]+)"#,
    ]
    .iter()
    .filter_map(|p| Regex::new(p).ok())
    .collect()
});

/// Message fragments that mean the request overflowed the model context (§7.6).
const CONTEXT_LENGTH_HINTS: &[&str] = &[
    "context_length_exceeded",
    "context length",
    "maximum context",
    "context window",
    "too many tokens",
    "prompt is too long",
    "input is too long",
    "input length",
    "exceeds the maximum number of tokens",
    "reduce the length",
];

/// Message fragments that mean a safety/content filter rejected the request.
const CONTENT_FILTER_HINTS: &[&str] = &[
    "content_policy",
    "content policy",
    "content filter",
    "content_filter",
    "safety",
    "blocked by",
    "prohibited",
    "responsible ai",
    "recitation",
];

/// Message fragments that mean quota/billing trouble (§7.6 `quota`).
const QUOTA_HINTS: &[&str] = &[
    "insufficient_quota",
    "quota",
    "billing",
    "credit balance",
    "exceeded your current quota",
    "out of credits",
];

/// Classifies a non-success HTTP response.
#[must_use]
pub fn classify_status(
    protocol: Protocol,
    status: u16,
    body: &str,
    retry_after_s: Option<u64>,
) -> ModelError {
    let lower = body.to_lowercase();
    let class = match status {
        429 => ErrorClass::RateLimit,
        500 | 502 | 503 | 504 | 524 | 529 => ErrorClass::Overloaded,
        401 | 403 => {
            // Gemini reports an invalid key as 400 with a plain message.
            ErrorClass::Auth
        }
        402 => ErrorClass::Quota,
        408 => ErrorClass::Timeout,
        400 | 422 => classify_bad_request(protocol, &lower),
        404 => ErrorClass::BadRequest,
        s if (500..600).contains(&s) => ErrorClass::Overloaded,
        s if (400..500).contains(&s) => ErrorClass::BadRequest,
        _ => ErrorClass::Unknown,
    };

    let mut error = ModelError::new(
        class,
        format!("provider returned HTTP {status}: {}", truncate(body, 600)),
    )
    .with_status(status);
    if let Some(seconds) = retry_after_s {
        error = error.with_retry_after(seconds);
    }
    if matches!(class, ErrorClass::BadRequest | ErrorClass::ContextLength)
        && let Some(param) = detect_rejected_param(body)
    {
        error = error.with_rejected_param(param);
    }
    error
}

fn classify_bad_request(protocol: Protocol, lower: &str) -> ErrorClass {
    if looks_like_context_length(lower) {
        return ErrorClass::ContextLength;
    }
    if looks_like_content_filter(lower) {
        return ErrorClass::ContentFilter;
    }
    if looks_like_quota(lower) {
        return ErrorClass::Quota;
    }
    // Gemini answers a bad API key with 400 instead of 401/403.
    if matches!(protocol, Protocol::Gemini)
        && (lower.contains("api key not valid") || lower.contains("api_key_invalid"))
    {
        return ErrorClass::Auth;
    }
    ErrorClass::BadRequest
}

/// True when the message indicates a context-window overflow.
#[must_use]
pub fn looks_like_context_length(message_lower: &str) -> bool {
    CONTEXT_LENGTH_HINTS
        .iter()
        .any(|hint| message_lower.contains(hint))
}

/// True when the message indicates a content/safety rejection.
#[must_use]
pub fn looks_like_content_filter(message_lower: &str) -> bool {
    CONTENT_FILTER_HINTS
        .iter()
        .any(|hint| message_lower.contains(hint))
}

/// True when the message indicates quota/billing exhaustion.
#[must_use]
pub fn looks_like_quota(message_lower: &str) -> bool {
    QUOTA_HINTS.iter().any(|hint| message_lower.contains(hint))
}

/// Extracts the name of a parameter the provider refused (§7.1 `learned_drop`).
#[must_use]
pub fn detect_rejected_param(body: &str) -> Option<String> {
    for pattern in PARAM_PATTERNS.iter() {
        if let Some(caps) = pattern.captures(body)
            && let Some(name) = caps.get(1)
        {
            let name = name
                .as_str()
                .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
            if !name.is_empty() {
                return Some(name.to_owned());
            }
        }
    }
    None
}

/// Classifies a transport-level `reqwest` failure.
#[must_use]
pub fn classify_transport(err: &reqwest::Error, context: &str) -> ModelError {
    // Connect, DNS, TLS, reset and mid-body failures are all network-layer (§24.2):
    // they must not affect key health or the step's failure budget.
    let class = if err.is_timeout() {
        ErrorClass::Timeout
    } else {
        ErrorClass::Network
    };
    ModelError::new(class, format!("{context}: {err}"))
}

/// Classifies a mid-stream read failure as a network error (§24.2 `reset`).
#[must_use]
pub fn classify_stream_read(err: &str, context: &str) -> ModelError {
    ModelError::new(ErrorClass::Network, format!("{context}: {err}"))
}

/// Parses a `Retry-After` header in seconds (HTTP-date form is ignored).
#[must_use]
pub fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

/// Truncates a string to `max` characters, appending an ellipsis marker.
#[must_use]
pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_classes_follow_the_documented_table() {
        assert_eq!(
            classify_status(Protocol::OpenaiChat, 429, "rate limited", Some(12)).class,
            ErrorClass::RateLimit
        );
        assert_eq!(
            classify_status(Protocol::OpenaiChat, 529, "overloaded", None).class,
            ErrorClass::Overloaded
        );
        assert_eq!(
            classify_status(Protocol::Anthropic, 401, "bad key", None).class,
            ErrorClass::Auth
        );
        assert_eq!(
            classify_status(Protocol::OpenaiChat, 402, "payment required", None).class,
            ErrorClass::Quota
        );
        let err = classify_status(
            Protocol::OpenaiChat,
            400,
            "This model's maximum context length is 128000 tokens",
            None,
        );
        assert_eq!(err.class, ErrorClass::ContextLength);
    }

    #[test]
    fn retry_after_is_attached() {
        let err = classify_status(Protocol::OpenaiChat, 429, "slow down", Some(30));
        assert_eq!(err.retry_after_s, Some(30));
    }

    #[test]
    fn rejected_parameter_is_detected() {
        assert_eq!(
            detect_rejected_param(
                "Unsupported parameter: 'temperature' is not supported with this model."
            ),
            Some("temperature".to_owned())
        );
        assert_eq!(
            detect_rejected_param("Extra inputs are not permitted: foo"),
            Some("foo".to_owned())
        );
        assert_eq!(
            detect_rejected_param("Unrecognized request argument supplied: parallel_tool_calls"),
            Some("parallel_tool_calls".to_owned())
        );
        assert_eq!(detect_rejected_param("something else went wrong"), None);
    }

    #[test]
    fn gemini_bad_key_is_auth_and_safety_is_content_filter() {
        assert_eq!(
            classify_status(
                Protocol::Gemini,
                400,
                "API key not valid. Please pass a valid API key.",
                None
            )
            .class,
            ErrorClass::Auth
        );
        assert_eq!(
            classify_status(
                Protocol::Gemini,
                400,
                "The response was blocked due to safety settings.",
                None
            )
            .class,
            ErrorClass::ContentFilter
        );
    }
}
