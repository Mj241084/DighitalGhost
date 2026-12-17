//! Dynamic reminders appended to the last user message (§6.4 item 4).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use dg_types::{Block, EventKind, Result};
use serde::{Deserialize, Serialize};

use crate::runtime::RunRuntime;
use crate::turn::TurnCtx;

/// What was already announced for a run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Announced {
    pub date: Option<String>,
    pub mode: Option<String>,
    pub branch: Option<String>,
}

/// Only what changed since the last announcement is injected (§6.4 item 4).
#[must_use]
pub fn diff(prev: &Announced, now: &Announced, date_enabled: bool) -> Vec<String> {
    let mut out = vec![];
    if date_enabled
        && now.date != prev.date
        && let Some(d) = &now.date
    {
        out.push(format!("Current date: {d}."));
    }
    if now.mode != prev.mode
        && let Some(m) = &now.mode
    {
        out.push(format!("Session mode: {m}."));
    }
    if now.branch != prev.branch {
        match &now.branch {
            Some(b) => out.push(format!("Git branch: {b}.")),
            None if prev.branch.is_some() => {
                out.push("Git branch: none (not a repository or detached HEAD).".to_owned());
            }
            None => {}
        }
    }
    out
}

/// Today's date in the local timezone.
#[must_use]
pub fn today() -> String {
    jiff::Zoned::now().strftime("%Y-%m-%d (%A)").to_string()
}

/// Reads the current branch of `root` without letting git run repo config (§8.4).
pub async fn git_branch(root: &Path, git: &str, timeout: Duration) -> Option<String> {
    let mut cmd = tokio::process::Command::new(git);
    cmd.args([
        "-c",
        "core.fsmonitor=false",
        "rev-parse",
        "--abbrev-ref",
        "HEAD",
    ])
    .current_dir(root)
    .env("GIT_OPTIONAL_LOCKS", "0");
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|s| !s.is_empty() && s != "HEAD")
}

fn wrap(lines: &[String]) -> Block {
    Block::reminder(format!("<reminder>\n{}\n</reminder>", lines.join("\n")))
}

/// Appends reminder lines to the last user message and persists them with it, so
/// later requests rebuild the same prefix (§6.4).
pub async fn append(rt: &Arc<RunRuntime>, lines: Vec<String>) -> Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    let mut h = rt.history.lock().await;
    if !h.last_is_user() {
        return Ok(());
    }
    h.append_to_last(&rt.deps.store, vec![wrap(&lines)]).await?;
    Ok(())
}

/// Runs at the start of every turn: announces what changed and reports files
/// touched outside the agent since they were last read.
pub async fn at_turn_start(rt: &Arc<RunRuntime>, turn: &TurnCtx) -> Result<()> {
    let d = &rt.deps;
    let key = d.run_id.to_string();
    let prev: Announced = d
        .store
        .kv_get("reminders", &key)
        .await?
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let mode = crate::lock_sel(rt).mode.as_str().to_owned();
    let branch = git_branch(
        &d.project_root,
        &d.settings.git_path,
        Duration::from_millis(d.settings.git_status_timeout_ms),
    )
    .await;
    let now = Announced {
        date: Some(today()),
        mode: Some(mode),
        branch,
    };
    let mut lines = diff(&prev, &now, d.settings.date_reminder);
    d.store
        .kv_set(
            "reminders",
            &key,
            &serde_json::to_string(&now).map_err(crate::jerr)?,
        )
        .await?;

    let changed = dg_tools::guard::detect_external_changes(
        &d.store,
        &d.run_id,
        d.settings.stale_check_max_files,
    )
    .await;
    if !changed.is_empty() {
        d.emit(
            Some(&turn.id),
            EventKind::ExternalChange {
                paths: changed.clone(),
            },
        );
        lines.push(format!(
            "These files changed outside the agent since you last read them: {}. Re-read before editing.",
            changed.join(", ")
        ));
    }
    lines.extend(std::mem::take(&mut *crate::lock(&rt.pending_reminders)));
    append(rt, lines).await
}

/// Delivers reminders buffered while no turn was running (finished background
/// shells, interrupted turns) before the next model request.
pub async fn flush_pending(rt: &Arc<RunRuntime>) -> Result<()> {
    let lines = std::mem::take(&mut *crate::lock(&rt.pending_reminders));
    append(rt, lines).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_run_announces_everything_then_only_changes() {
        let now = Announced {
            date: Some("2026-12-17".into()),
            mode: Some("safe".into()),
            branch: Some("main".into()),
        };
        assert_eq!(diff(&Announced::default(), &now, true).len(), 3);
        assert!(diff(&now, &now, true).is_empty());
        let mut next = now.clone();
        next.branch = Some("dev".into());
        assert_eq!(diff(&now, &next, true), vec!["Git branch: dev.".to_owned()]);
    }

    #[test]
    fn date_is_formatted_in_english() {
        let d = today();
        assert!(d.contains('(') && d.ends_with(')'), "{d}");
        assert!(d.len() >= 12, "{d}");
    }
}
