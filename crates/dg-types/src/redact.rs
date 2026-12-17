//! Secret redaction filter (§19.3). Best-effort, applied on all outbound paths.

use std::sync::LazyLock;

use aho_corasick::AhoCorasick;
use regex::Regex;

const MASK: &str = "***";

/// Generic secret-shaped patterns from §19.3.
fn generic_patterns() -> &'static [Regex] {
    static PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        let raw = [
            // OpenAI / Anthropic style keys.
            r"sk-[A-Za-z0-9_\-]{16,}",
            // AWS access key ids.
            r"AKIA[0-9A-Z]{16}",
            // GitHub personal access tokens.
            r"ghp_[A-Za-z0-9]{20,}",
            // PEM private key blocks.
            r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
            // Bearer tokens.
            r"(?i)Bearer\s+[A-Za-z0-9._\-]{20,}",
            // env-style lines whose name looks secret.
            r"(?im)^([A-Z0-9_]*(?:KEY|TOKEN|SECRET|PASSWORD)[A-Z0-9_]*)\s*=\s*(.+)$",
        ];
        raw.iter()
            .map(|p| Regex::new(p).expect("built-in redaction regex is valid"))
            .collect()
    });
    &PATTERNS
}

/// Redactor that masks exact stored secrets and generic secret patterns.
#[derive(Clone)]
pub struct Redactor {
    exact: Option<AhoCorasick>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redactor")
            .field(
                "exact_patterns",
                &self.exact.as_ref().map_or(0, AhoCorasick::patterns_len),
            )
            .finish()
    }
}

impl Default for Redactor {
    fn default() -> Self {
        Self::new(&[])
    }
}

impl Redactor {
    /// Builds a redactor for the given exact secret values (empty values ignored).
    #[must_use]
    pub fn new(secrets: &[String]) -> Self {
        let values: Vec<&str> = secrets
            .iter()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .collect();
        let exact = if values.is_empty() {
            None
        } else {
            AhoCorasick::new(values).ok()
        };
        Self { exact }
    }

    /// Replaces every exact secret and generic secret pattern with `***`.
    #[must_use]
    pub fn redact(&self, input: &str) -> String {
        let mut out = input.to_owned();
        if let Some(ac) = &self.exact {
            out = ac.replace_all(&out, &[MASK]);
        }
        for re in generic_patterns() {
            if re.as_str().contains("KEY|TOKEN|SECRET|PASSWORD") {
                // Preserve the variable name, mask only the value.
                out = re
                    .replace_all(&out, |caps: &regex::Captures<'_>| {
                        format!("{}={}", &caps[1], MASK)
                    })
                    .into_owned();
            } else {
                out = re.replace_all(&out, MASK).into_owned();
            }
        }
        out
    }

    /// Convenience for optional JSON values: redacts every string leaf.
    #[must_use]
    pub fn redact_json(&self, value: &serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::String(s) => serde_json::Value::String(self.redact(s)),
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.iter().map(|v| self.redact_json(v)).collect())
            }
            serde_json::Value::Object(map) => serde_json::Value::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), self.redact_json(v)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_exact_and_generic_secrets() {
        let r = Redactor::new(&["my-super-secret-value".to_owned()]);
        let text = "key my-super-secret-value and sk-abcdefghijklmnop1234 and Bearer abcdefghijklmnopqrstuvwxyz";
        let red = r.redact(text);
        assert!(!red.contains("my-super-secret-value"));
        assert!(!red.contains("sk-abcdefghijklmnop1234"));
        assert!(!red.contains("abcdefghijklmnopqrstuvwxyz"));
        assert!(red.contains(MASK));
    }

    #[test]
    fn masks_env_style_values_but_keeps_names() {
        let r = Redactor::default();
        let red = r.redact("API_KEY=hello-world-123\nNORMAL=value");
        assert!(red.contains("API_KEY=***"));
        assert!(red.contains("NORMAL=value"));
    }
}
