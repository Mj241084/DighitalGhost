//! Read-before-write guard, path locks, snapshots, atomic writes, and revert (§8.3).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dg_permissions::ResolvedPath;
use dg_store::{FileStateRow, SnapshotRow, Store};
use dg_types::{Result, RunId, SessionId, TurnId};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::{ToolCtx, ToolOutput};

/// Outcome of reverting a turn (§8.3).
#[derive(Debug, Clone, PartialEq)]
pub enum RevertOutcome {
    Reverted { files: u32 },
    Conflict { path: String, diff: String },
}

/// Disk snapshot of a file.
#[derive(Debug, Clone)]
pub struct DiskInfo {
    pub exists: bool,
    pub hash: String,
    pub mtime_ns: i64,
    pub size: i64,
    pub bytes: Vec<u8>,
}

/// Decoded text file with BOM and line-ending metadata.
#[derive(Debug, Clone)]
pub struct TextFile {
    pub text_lf: String,
    pub bom: bool,
    pub crlf: bool,
    pub mixed: bool,
}

/// One edit operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditSpec {
    pub old_text: String,
    pub new_text: String,
    #[serde(default)]
    pub replace_all: bool,
}

/// Result of applying edits in memory.
#[derive(Debug, Clone)]
pub struct EditResult {
    pub new_text: String,
    pub added: u32,
    pub removed: u32,
    pub first_changed_line: u32,
    pub old_line_count: u32,
    pub new_line_count: u32,
    pub context: String,
}

/// Guard handle: per-key async locks plus snapshot helpers.
pub struct Guard {
    store: Store,
    locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl Guard {
    /// Creates a guard backed by the store.
    #[must_use]
    pub fn new(store: Store) -> Self {
        Self {
            store,
            locks: Mutex::new(HashMap::new()),
        }
    }

    /// Acquires path locks in sorted key order (deadlock-free for move_file).
    pub async fn lock_paths(
        &self,
        keys: &[String],
        timeout: Duration,
    ) -> std::result::Result<Vec<OwnedMutexGuard<()>>, ToolOutput> {
        let mut sorted: Vec<String> = keys.to_vec();
        sorted.sort();
        sorted.dedup();
        let mut guards = Vec::with_capacity(sorted.len());
        for key in sorted {
            let lock = {
                let mut map = self
                    .locks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                Arc::clone(
                    map.entry(key.clone())
                        .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
                )
            };
            match tokio::time::timeout(timeout, lock.lock_owned()).await {
                Ok(guard) => guards.push(guard),
                Err(_) => {
                    return Err(ToolOutput::error(
                        "path_busy",
                        format!(
                            "another write is holding the lock for {key}. Wait for it to finish and retry."
                        ),
                    ));
                }
            }
        }
        Ok(guards)
    }

    /// Store accessor.
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }
}

/// blake3 hex hash of bytes.
#[must_use]
pub fn hash_bytes(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Reads full disk info for a path.
pub fn disk_info(path: &Path) -> std::io::Result<DiskInfo> {
    let meta = std::fs::metadata(path);
    match meta {
        Ok(m) if m.is_file() => {
            let bytes = std::fs::read(path)?;
            Ok(DiskInfo {
                exists: true,
                hash: hash_bytes(&bytes),
                mtime_ns: mtime_ns(&m),
                size: i64::try_from(bytes.len()).unwrap_or(i64::MAX),
                bytes,
            })
        }
        Ok(_) => Ok(DiskInfo {
            exists: true,
            hash: String::new(),
            mtime_ns: 0,
            size: 0,
            bytes: Vec::new(),
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DiskInfo {
            exists: false,
            hash: String::new(),
            mtime_ns: 0,
            size: 0,
            bytes: Vec::new(),
        }),
        Err(e) => Err(e),
    }
}

/// Quick `(mtime_ns, size)` stat used for external-change detection.
#[must_use]
pub fn stat_quick(path: &Path) -> Option<(i64, i64)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some((
        mtime_ns(&meta),
        i64::try_from(meta.len()).unwrap_or(i64::MAX),
    ))
}

fn mtime_ns(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// Decodes UTF-8 text with BOM/line-ending detection; returns `None` for binary data.
#[must_use]
pub fn decode_text(bytes: &[u8]) -> Option<TextFile> {
    if bytes.iter().take(8192).any(|&b| b == 0) {
        return None;
    }
    let (bom, body) = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        (true, &bytes[3..])
    } else {
        (false, bytes)
    };
    let raw = std::str::from_utf8(body).ok()?;
    let crlf_count = raw.matches("\r\n").count();
    let lf_total = raw.matches('\n').count();
    let crlf = crlf_count > 0 && crlf_count == lf_total;
    let mixed = crlf_count > 0 && crlf_count < lf_total;
    let text_lf = raw.replace("\r\n", "\n");
    Some(TextFile {
        text_lf,
        bom,
        crlf,
        mixed,
    })
}

/// Encodes text back to bytes preserving BOM and line endings.
#[must_use]
pub fn encode_text(text_lf: &str, bom: bool, crlf: bool) -> Vec<u8> {
    let body = if crlf {
        text_lf.replace('\n', "\r\n")
    } else {
        text_lf.to_owned()
    };
    let mut out = Vec::with_capacity(body.len() + 3);
    if bom {
        out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    out.extend_from_slice(body.as_bytes());
    out
}

/// Formats merged read ranges like `lines 1-10 of 20`.
#[must_use]
pub fn format_ranges(ranges: &[(u32, u32)]) -> String {
    if ranges.is_empty() {
        return "no lines".to_owned();
    }
    ranges
        .iter()
        .map(|(a, b)| format!("{a}-{b}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Merges a new range into existing ranges (inclusive, 1-based).
#[must_use]
pub fn merge_ranges(ranges: &[(u32, u32)], start: u32, end: u32) -> Vec<(u32, u32)> {
    let mut all: Vec<(u32, u32)> = ranges.to_vec();
    if start <= end {
        all.push((start, end));
    }
    all.sort();
    let mut merged: Vec<(u32, u32)> = Vec::new();
    for (s, e) in all {
        if let Some(last) = merged.last_mut()
            && s <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(e);
            continue;
        }
        merged.push((s, e));
    }
    merged
}

/// True when ranges cover `[1..=total]`.
#[must_use]
pub fn ranges_cover_all(ranges: &[(u32, u32)], total: u32) -> bool {
    if total == 0 {
        return true;
    }
    let merged = merge_ranges(ranges, 1, 0);
    merged.first().is_some_and(|(s, e)| *s <= 1 && *e >= total)
}

/// `check_overwrite` from §8.3.
pub fn check_overwrite(
    state: Option<&FileStateRow>,
    disk: &DiskInfo,
    display: &str,
) -> std::result::Result<(), ToolOutput> {
    if !disk.exists {
        return Ok(());
    }
    match state {
        None => Err(ToolOutput::error(
            "not_read",
            format!(
                "{display} exists and has not been read in this session. Read it fully with read_file (all pages), or use edit_file for targeted changes."
            ),
        )),
        Some(s) if !s.complete => Err(ToolOutput::error(
            "partial_read",
            format!(
                "{display} was read only partially (lines {} of {}). Read the remaining pages, or use edit_file.",
                format_ranges(&s.ranges),
                s.total_lines
            ),
        )),
        Some(s) if s.hash != disk.hash => Err(ToolOutput::error(
            "stale",
            format!(
                "{display} changed on disk since you last read it. Re-read it, merge your change, then write again."
            ),
        )),
        Some(_) => Ok(()),
    }
}

/// Writes bytes atomically: temp file in the same directory, fsync, rename.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let tmp = path.with_file_name(format!(".{file_name}.dg-tmp-{}", dg_types::new_short_id()));
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    // Test failpoint (§21 #12): crash between the temp write and the replace, leaving the
    // temp file behind exactly like a killed process would.
    if crate::failpoint::hit("after_temp_write") {
        return Err(std::io::Error::other(
            "injected failure at `after_temp_write`",
        ));
    }
    replace_file(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    if crate::failpoint::hit("after_replace") {
        return Err(std::io::Error::other("injected failure at `after_replace`"));
    }
    Ok(())
}

/// Replaces `dest` with `tmp` durably: on Windows `MoveFileExW` with
/// `MOVEFILE_WRITE_THROUGH` flushes the rename metadata before returning (§8.3).
#[cfg(windows)]
fn replace_file(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    use windows::core::PCWSTR;
    let wide = |p: &Path| {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    let (a, b) = (wide(tmp), wide(dest));
    // SAFETY: both buffers are NUL-terminated and outlive the call.
    unsafe {
        MoveFileExW(
            PCWSTR(a.as_ptr()),
            PCWSTR(b.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| std::io::Error::other(e.to_string()))
}

#[cfg(not(windows))]
fn replace_file(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    std::fs::rename(tmp, dest)
}

/// Takes the pre-write snapshot for `(turn_id, path)` if not already taken (§8.3).
pub async fn snapshot_before_write(
    ctx: &ToolCtx,
    resolved: &ResolvedPath,
) -> std::result::Result<(), ToolOutput> {
    if !ctx.settings.snapshots_enabled {
        return Ok(());
    }
    if ctx
        .store
        .get_snapshot(&ctx.turn_id, &resolved.key)
        .await
        .map_err(|e| ToolOutput::error("storage", e.to_string()))?
        .is_some()
    {
        return Ok(());
    }
    let disk = disk_info(&resolved.display).map_err(|e| ToolOutput::error("io", e.to_string()))?;
    let (existed, blob_sha256) = if disk.exists && !disk.bytes.is_empty() || disk.exists {
        let sha = ctx
            .store
            .write_snapshot_blob(&disk.bytes)
            .map_err(|e| ToolOutput::error("storage", e.to_string()))?;
        if crate::failpoint::hit("after_snapshot_blob") {
            return Err(injected("after_snapshot_blob"));
        }
        (true, Some(sha))
    } else {
        (false, None)
    };
    let display = resolved.display.to_string_lossy().into_owned();
    let snap = SnapshotRow {
        id: dg_types::new_ulid(),
        session_id: ctx.session_id.clone(),
        turn_id: ctx.turn_id.clone(),
        path: resolved.key.clone(),
        path_display: display,
        existed,
        blob_sha256,
        created_at: dg_types::now_ms(),
        // Filled in by `Store::set_snapshot_after` once the write of this turn completes (§8.3).
        after_sha256: None,
        after_set: false,
    };
    ctx.store
        .insert_snapshot(snap)
        .await
        .map_err(|e| ToolOutput::error("storage", e.to_string()))?;
    if crate::failpoint::hit("after_snapshot_row") {
        return Err(injected("after_snapshot_row"));
    }
    Ok(())
}

/// `ToolOutput` of a simulated crash at a failpoint (§21 #12). Deliberately leaves every
/// artefact behind: the point is that recovery must cope with the half-finished state.
pub(crate) fn injected(name: &str) -> ToolOutput {
    ToolOutput::error(
        "injected",
        format!("simulated crash at `{name}` (test failpoint)."),
    )
}

/// Awaits the one-shot delay of `name` when a test armed it (§21 #12).
pub(crate) async fn failpoint_pause(name: &str) {
    if let Some(ms) = crate::failpoint::delay(name) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}

/// Computes `(added, removed)` line counts between two texts.
#[must_use]
pub fn diff_stats(old: &str, new: &str) -> (u32, u32) {
    use similar::ChangeTag;
    let diff = similar::TextDiff::from_lines(old, new);
    let mut added = 0u32;
    let mut removed = 0u32;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => added += 1,
            ChangeTag::Delete => removed += 1,
            ChangeTag::Equal => {}
        }
    }
    (added, removed)
}

/// Builds a unified diff (`old = None` means a new file).
#[must_use]
pub fn unified_diff(old: Option<&str>, new: &str, path: &str, context: usize) -> String {
    let old_text = old.unwrap_or("");
    let diff = similar::TextDiff::from_lines(old_text, new);
    let old_header = old.map_or_else(|| "/dev/null".to_owned(), |_| format!("a/{path}"));
    let new_header = format!("b/{path}");
    let mut out = diff
        .unified_diff()
        .context_radius(context)
        .header(old_header.as_str(), new_header.as_str())
        .to_string();
    if out.is_empty() && old.is_none() && !new.is_empty() {
        out = format!("--- /dev/null\n+++ b/{path}\n");
    }
    out
}

/// Finds the closest blocks for a failed `old_text` match (§8.3).
#[must_use]
pub fn nearest_blocks(content: &str, old_text: &str) -> String {
    let lines: Vec<&str> = content.split('\n').collect();
    let needle: Vec<&str> = old_text
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .filter(|w| w.len() > 2)
        .collect();
    if needle.is_empty() || lines.is_empty() {
        return String::new();
    }
    let mut scored: Vec<(usize, usize)> = lines
        .iter()
        .enumerate()
        .map(|(idx, line)| {
            let words: Vec<&str> = line.split_whitespace().collect();
            let score = needle
                .iter()
                .filter(|n| words.iter().any(|w| w.contains(**n)))
                .count();
            (score, idx)
        })
        .filter(|(score, _)| *score > 0)
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut out = String::new();
    for (_, idx) in scored.into_iter().take(2) {
        let start = idx.saturating_sub(3);
        let end = (idx + 4).min(lines.len());
        out.push_str(&format!("Closest block (lines {}-{}):\n", start + 1, end));
        for (i, line) in lines[start..end].iter().enumerate() {
            out.push_str(&format!("{:>6}\t{}\n", start + i + 1, line));
        }
    }
    out
}

/// Applies edits in memory; all-or-nothing (§8.3).
pub fn apply_edits(
    content_lf: &str,
    edits: &[EditSpec],
    no_match_hint: bool,
) -> std::result::Result<EditResult, ToolOutput> {
    let mut current = content_lf.to_owned();
    let old_line_count = u32::try_from(content_lf.split('\n').count()).unwrap_or(0);
    let mut first_changed_line: Option<u32> = None;

    for (idx, edit) in edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(ToolOutput::error(
                "invalid_args",
                format!("edits[{idx}].old_text must not be empty."),
            ));
        }
        if edit.old_text == edit.new_text {
            return Err(ToolOutput::error(
                "invalid_args",
                format!("edits[{idx}].old_text equals new_text; nothing to change."),
            ));
        }
        let old_norm = edit.old_text.replace("\r\n", "\n");
        let new_norm = edit.new_text.replace("\r\n", "\n");
        let positions: Vec<usize> = current
            .match_indices(&old_norm)
            .map(|(pos, _)| pos)
            .collect();
        if positions.is_empty() {
            let mut msg = format!(
                "old_text was not found in the file (edit {}). Check whitespace and line breaks, or re-read the file.",
                idx + 1
            );
            if no_match_hint {
                let hint = nearest_blocks(&current, &old_norm);
                if !hint.is_empty() {
                    msg.push('\n');
                    msg.push_str(&hint);
                }
            }
            return Err(ToolOutput::error("no_match", msg));
        }
        if positions.len() > 1 && !edit.replace_all {
            let line_numbers: Vec<u32> = positions
                .iter()
                .map(|pos| u32::try_from(current[..*pos].matches('\n').count() + 1).unwrap_or(0))
                .collect();
            let lines_str: Vec<String> = line_numbers.iter().map(ToString::to_string).collect();
            return Err(ToolOutput::error(
                "multiple_matches",
                format!(
                    "found {} occurrences at lines {}; include more surrounding context or set replace_all.",
                    positions.len(),
                    lines_str.join(", ")
                ),
            ));
        }
        if first_changed_line.is_none() {
            let line =
                u32::try_from(current[..positions[0]].matches('\n').count() + 1).unwrap_or(1);
            first_changed_line = Some(line);
        }
        if edit.replace_all {
            current = current.replace(&old_norm, &new_norm);
        } else {
            current = current.replacen(&old_norm, &new_norm, 1);
        }
    }

    let (added, removed) = diff_stats(content_lf, &current);
    let new_line_count = u32::try_from(current.split('\n').count()).unwrap_or(0);
    let first_changed_line = first_changed_line.unwrap_or(1);
    let context = edit_context(&current, first_changed_line, 20, 40);
    Ok(EditResult {
        new_text: current,
        added,
        removed,
        first_changed_line,
        old_line_count,
        new_line_count,
        context,
    })
}

/// Formats up to `max_lines` lines around `center` with line numbers.
#[must_use]
pub fn edit_context(content: &str, center: u32, radius: u32, max_lines: usize) -> String {
    let lines: Vec<&str> = content.split('\n').collect();
    let center_idx = center.saturating_sub(1) as usize;
    let start = center_idx.saturating_sub(radius as usize);
    let end = (center_idx + radius as usize + 1).min(lines.len());
    let mut out = String::new();
    for (i, line) in lines[start..end].iter().take(max_lines).enumerate() {
        out.push_str(&format!("{:>6}\t{}\n", start + i + 1, line));
    }
    out
}

/// Shifts recorded read ranges after a single edit starting at `edit_line`
/// replacing `old_lines` lines with `new_lines` lines.
#[must_use]
pub fn shift_ranges(
    ranges: &[(u32, u32)],
    edit_line: u32,
    old_lines: u32,
    new_lines: u32,
) -> Vec<(u32, u32)> {
    let delta = i64::from(new_lines) - i64::from(old_lines);
    let edit_end = edit_line.saturating_add(old_lines.saturating_sub(1));
    let mut out = Vec::new();
    for &(s, e) in ranges {
        let (ns, ne) = if e < edit_line {
            (i64::from(s), i64::from(e))
        } else if s > edit_end {
            (i64::from(s) + delta, i64::from(e) + delta)
        } else {
            // Overlaps the edited region: expand the end.
            (i64::from(s), i64::from(e) + delta)
        };
        let ns = u32::try_from(ns.max(1)).unwrap_or(1);
        let ne = u32::try_from(ne.max(i64::from(ns))).unwrap_or(ns);
        out.push((ns, ne));
    }
    merge_ranges(&out, 1, 0)
}

/// Detects files whose content changed outside the agent (§8.3).
pub async fn detect_external_changes(store: &Store, run_id: &RunId, limit: u32) -> Vec<String> {
    let Ok(states) = store.list_file_states(run_id, limit).await else {
        return Vec::new();
    };
    let mut changed = Vec::new();
    for state in states {
        let path = Path::new(&state.path);
        let Some((mtime, size)) = stat_quick(path) else {
            continue;
        };
        if mtime == state.mtime_ns && size == state.size {
            continue;
        }
        let Ok(disk) = disk_info(path) else {
            continue;
        };
        if disk.exists && disk.hash != state.hash {
            changed.push(state.path);
        }
    }
    changed
}

/// Reverts all snapshots of a turn (or a single path) with conflict detection (§8.3).
pub async fn revert_turn(
    guard: &Guard,
    store: &Store,
    session_id: &SessionId,
    turn_id: &TurnId,
    path_filter: Option<&str>,
) -> Result<RevertOutcome> {
    let snapshots = store.list_turn_snapshots(turn_id).await?;
    let main_run = store.get_main_run(session_id).await?;
    let filter_key = path_filter.map(|p| dg_permissions::key_of(Path::new(p)));
    let selected: Vec<SnapshotRow> = snapshots
        .into_iter()
        .filter(|s| match &filter_key {
            None => true,
            Some(k) => {
                &s.path == k
                    || s.path_display
                        .eq_ignore_ascii_case(path_filter.unwrap_or(""))
            }
        })
        .collect();
    if selected.is_empty() {
        return Ok(RevertOutcome::Reverted { files: 0 });
    }

    // Conflict pass.
    for snap in &selected {
        let path = Path::new(&snap.path_display);
        let disk = disk_info(path).map_err(|e| dg_types::DgError::Io(e.to_string()))?;
        // §8.3: the disk must still hold what *this turn* produced. Comparing against the
        // newest state of the session would let a later turn's change be silently discarded.
        let conflict = match (snap.after_set, &snap.after_sha256) {
            (true, Some(h)) => !disk.exists || &disk.hash != h,
            // The turn removed the file; anything on disk now was created afterwards.
            (true, None) => disk.exists,
            // The turn crashed between the snapshot and the write: the pre-write content must
            // still be there, otherwise somebody else changed the file meanwhile.
            (false, _) => match &snap.blob_sha256 {
                Some(b) => !disk.exists || &disk.hash != b,
                None => disk.exists,
            },
        };
        if conflict {
            let current_text = if disk.exists {
                decode_text(&disk.bytes)
                    .map_or_else(|| String::from("(binary file)"), |t| t.text_lf)
            } else {
                String::new()
            };
            let original_text = match &snap.blob_sha256 {
                Some(sha) => store
                    .read_snapshot_blob(sha)
                    .ok()
                    .and_then(|b| decode_text(&b).map(|t| t.text_lf))
                    .unwrap_or_default(),
                None => String::new(),
            };
            let diff = unified_diff(Some(&original_text), &current_text, &snap.path_display, 3);
            return Ok(RevertOutcome::Conflict {
                path: snap.path_display.clone(),
                diff,
            });
        }
    }

    // Apply pass.
    let mut files = 0u32;
    for snap in &selected {
        let path = Path::new(&snap.path_display);
        let _locks = guard
            .lock_paths(std::slice::from_ref(&snap.path), Duration::from_secs(5))
            .await;
        if snap.existed {
            let bytes = match &snap.blob_sha256 {
                Some(sha) => store.read_snapshot_blob(sha)?,
                None => Vec::new(),
            };
            write_atomic(path, &bytes).map_err(|e| dg_types::DgError::Io(e.to_string()))?;
            if let Some(run) = &main_run {
                let text_lines = decode_text(&bytes)
                    .map(|t| u32::try_from(t.text_lf.split('\n').count()).unwrap_or(0))
                    .unwrap_or(0);
                let meta = std::fs::metadata(path).ok();
                store
                    .upsert_file_state(FileStateRow {
                        run_id: run.id.clone(),
                        path: snap.path.clone(),
                        hash: hash_bytes(&bytes),
                        mtime_ns: meta.as_ref().map_or(0, mtime_ns),
                        size: i64::try_from(bytes.len()).unwrap_or(0),
                        ranges: if text_lines > 0 {
                            vec![(1, text_lines)]
                        } else {
                            vec![]
                        },
                        total_lines: text_lines,
                        complete: true,
                        origin: "revert".to_owned(),
                        updated_at: dg_types::now_ms(),
                    })
                    .await?;
            }
        } else {
            if path.exists() {
                std::fs::remove_file(path).map_err(|e| dg_types::DgError::Io(e.to_string()))?;
            }
            if let Some(run) = &main_run {
                store.delete_file_state(&run.id, &snap.path).await?;
            }
        }
        files += 1;
    }
    Ok(RevertOutcome::Reverted { files })
}
