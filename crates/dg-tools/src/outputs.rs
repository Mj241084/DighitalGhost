//! Result truncation, artifact outputs, and diff storage (§6.3, §8.3).

use std::path::Path;

use dg_types::{CallUid, SessionId};

use crate::ToolCtx;

/// Result of truncating a tool result.
#[derive(Debug, Clone, PartialEq)]
pub struct TruncatedResult {
    pub text: String,
    pub result_ref: Option<String>,
    pub truncated: bool,
}

/// Truncates `text` to `max_chars`, keeping head and tail and storing the full
/// output under `<project>/.DigitalGhost/outputs/<session>/<call_uid>.txt` (§6.3).
#[must_use]
pub fn truncate_result(
    text: &str,
    max_chars: usize,
    project_root: &Path,
    session_id: &SessionId,
    call_uid: &CallUid,
) -> TruncatedResult {
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return TruncatedResult {
            text: text.to_owned(),
            result_ref: None,
            truncated: false,
        };
    }
    let head_len = max_chars.saturating_mul(2) / 3;
    let tail_len = max_chars.saturating_sub(head_len);
    let head: String = text.chars().take(head_len).collect();
    let tail: String = {
        let skip = total_chars.saturating_sub(tail_len);
        text.chars().skip(skip).collect()
    };
    let omitted = total_chars.saturating_sub(head_len + tail_len);

    let rel = format!(
        ".DigitalGhost/outputs/{}/{}.txt",
        session_id.as_str(),
        call_uid.as_str()
    );
    let full_path = project_root.join(&rel);
    if let Some(parent) = full_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&full_path, text);

    let marker = format!("\n[... {omitted} chars omitted; full output: {rel} ...]\n");
    TruncatedResult {
        text: format!("{head}{marker}{tail}"),
        result_ref: Some(rel),
        truncated: true,
    }
}

/// Keeps a diff inline when it fits the event payload budget; otherwise stores
/// the full diff under `DG_HOME/diffs/<session>/<call_uid>.diff` and returns a ref (§5.2, §8.3).
#[must_use]
pub fn split_diff(ctx: &ToolCtx, diff: &str) -> (Option<String>, Option<String>) {
    let budget = ctx.max_payload_bytes.saturating_sub(4096);
    if diff.len() <= budget {
        return (Some(diff.to_owned()), None);
    }
    let rel = format!(
        "diffs/{}/{}.diff",
        ctx.session_id.as_str(),
        ctx.call_uid.as_str()
    );
    let full_path = ctx.store.dg_home().join(&rel);
    if let Some(parent) = full_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&full_path, diff);
    (None, Some(rel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_keeps_head_and_tail_and_writes_full_output() {
        let root = std::env::temp_dir().join(format!("dg-out-{}", dg_types::new_short_id()));
        let session = SessionId::new("sess1");
        let call_uid = CallUid::new(dg_types::new_ulid());
        let text = "A".repeat(1000) + &"B".repeat(1000);
        let res = truncate_result(&text, 200, &root, &session, &call_uid);
        assert!(res.truncated);
        assert!(res.result_ref.is_some());
        assert!(res.text.contains("chars omitted; full output:"));
        assert!(res.text.starts_with("AAAA"));
        assert!(res.text.ends_with("BBBB"));
        let full = std::fs::read_to_string(root.join(res.result_ref.unwrap())).unwrap();
        assert_eq!(full.len(), text.len());
    }

    #[test]
    fn short_text_is_untouched() {
        let root = std::env::temp_dir();
        let res = truncate_result(
            "hello",
            100,
            &root,
            &SessionId::new("s"),
            &CallUid::new("u"),
        );
        assert!(!res.truncated);
        assert_eq!(res.text, "hello");
        assert!(res.result_ref.is_none());
    }
}
