//! File and search tools: read_file, write_file, edit_file, multi_edit,
//! delete_file, move_file, list_dir, glob, grep, outline, repo_map (§8).

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use dg_permissions::{
    AuthRequest, PermissionEngine, ResolvedPath, classify_read, classify_write, resolve_path,
    shell_read_path_category, write_forbidden_reason,
};
use dg_store::FileStateRow;
use dg_types::{Concurrency, PermissionCategory, PermissionNeed};
use serde_json::{Value, json};

use crate::guard::{
    DiskInfo, EditSpec, apply_edits, check_overwrite, decode_text, diff_stats, disk_info,
    encode_text, hash_bytes, merge_ranges, ranges_cover_all, shift_ranges, snapshot_before_write,
    unified_diff, write_atomic,
};
use crate::outputs::split_diff;
use crate::{
    FileChangeInfo, Tool, ToolCtx, ToolOutput, arg_bool, arg_opt_str, arg_str, arg_u64,
    object_schema, spec,
};

// ----------------------------------------------------------------------
// Shared helpers
// ----------------------------------------------------------------------

fn resolve_arg(ctx: &ToolCtx, raw: &str) -> Result<ResolvedPath, ToolOutput> {
    let resolved = resolve_path(raw, &ctx.project_root, &ctx.policy);
    if let Some(invalid) = &resolved.invalid {
        return Err(ToolOutput::error(
            "invalid_path",
            format!("{raw}: {invalid}. Use a plain path inside the project."),
        ));
    }
    if resolved.in_dg_home {
        return Err(ToolOutput::error(
            "forbidden",
            "paths inside DG_HOME are off-limits to file tools. Use project files instead.",
        ));
    }
    Ok(resolved)
}

fn rel_display(resolved: &ResolvedPath, ctx: &ToolCtx) -> String {
    resolved.display_relative(&ctx.policy)
}

fn read_need(resolved: &ResolvedPath, ctx: &ToolCtx) -> PermissionNeed {
    let cat = classify_read(resolved, &ctx.policy);
    let rel = rel_display(resolved, ctx);
    match cat {
        PermissionCategory::ReadProject => PermissionNeed::new(cat, format!("read {rel}"), rel),
        PermissionCategory::ReadProtected => {
            PermissionNeed::new(cat, format!("read protected file {rel}"), rel)
                .with_risk("contains secrets that would be sent to the model endpoint")
        }
        PermissionCategory::ReadOutside => {
            PermissionNeed::new(cat, format!("read outside project {rel}"), rel)
        }
        _ => PermissionNeed::new(cat, format!("read {rel}"), rel),
    }
}

fn write_need(resolved: &ResolvedPath, ctx: &ToolCtx) -> PermissionNeed {
    let cat = classify_write(resolved, &ctx.policy);
    let rel = rel_display(resolved, ctx);
    match cat {
        PermissionCategory::WriteProject => PermissionNeed::new(cat, format!("write {rel}"), rel),
        PermissionCategory::WriteProtected => {
            PermissionNeed::new(cat, format!("write protected path {rel}"), rel)
                .with_risk("protected path (git metadata, secrets, config, or instructions)")
        }
        PermissionCategory::WriteOutside => {
            PermissionNeed::new(cat, format!("write outside project {rel}"), rel)
        }
        _ => PermissionNeed::new(cat, format!("write {rel}"), rel),
    }
}

fn forbidden_check(resolved: &ResolvedPath, ctx: &ToolCtx) -> Result<(), ToolOutput> {
    if let Some(reason) = write_forbidden_reason(resolved, &ctx.policy) {
        return Err(ToolOutput::error("forbidden", format!("{reason}.")));
    }
    Ok(())
}

fn destructive_need(rel: &str, detail: impl Into<String>) -> PermissionNeed {
    PermissionNeed::new(
        PermissionCategory::DestructiveWrite,
        format!("destructive change to {rel}"),
        detail,
    )
    .with_risk("deletes or replaces most of an existing file")
}

fn mass_delete_check(
    ctx: &ToolCtx,
    old_text: &str,
    new_text: &str,
    rel: &str,
) -> Option<PermissionNeed> {
    let old_lines = u32::try_from(old_text.split('\n').count()).unwrap_or(0);
    if old_lines < ctx.settings.mass_delete_min_lines {
        return None;
    }
    let (_, removed) = diff_stats(old_text, new_text);
    let ratio = f64::from(removed) / f64::from(old_lines.max(1));
    if ratio > ctx.settings.mass_delete_ratio {
        Some(destructive_need(
            rel,
            format!(
                "removes {removed} of {old_lines} lines ({:.0}%)",
                ratio * 100.0
            ),
        ))
    } else {
        None
    }
}

async fn authorize_extra(ctx: &ToolCtx, need: PermissionNeed) -> Result<(), ToolOutput> {
    let outcome = ctx
        .permissions
        .authorize(AuthRequest {
            session_id: ctx.session_id.clone(),
            project_id: project_id_for(ctx).await,
            run_id: ctx.run_id.clone(),
            turn_id: Some(ctx.turn_id.clone()),
            call_id: ctx.call_id.clone(),
            tool: "file_tool".to_owned(),
            needs: vec![need],
            mode: ctx.mode,
            timeout: None,
            cancel: Some(ctx.cancel.clone()),
        })
        .await;
    match outcome.decision {
        dg_permissions::AuthDecision::Allowed => Ok(()),
        dg_permissions::AuthDecision::Denied { reason, .. } => Err(ToolOutput::error(
            "permission_denied",
            format!("{reason}. Ask the user or choose a smaller change."),
        )),
        dg_permissions::AuthDecision::Cancelled => Err(ToolOutput::error(
            "cancelled",
            "operation was cancelled before it could run.",
        )),
    }
}

async fn project_id_for(ctx: &ToolCtx) -> dg_types::ProjectId {
    ctx.store
        .get_session(&ctx.session_id)
        .await
        .ok()
        .flatten()
        .map_or_else(|| dg_types::ProjectId::new("unknown"), |s| s.project_id)
}

fn split_lines(text_lf: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text_lf.split('\n').collect();
    if lines.len() > 1 && lines.last() == Some(&"") {
        lines.pop();
    }
    if text_lf.is_empty() {
        return Vec::new();
    }
    lines
}

fn truncate_line(line: &str, max_chars: usize) -> String {
    if line.chars().count() <= max_chars {
        return line.to_owned();
    }
    let cut: String = line.chars().take(max_chars).collect();
    format!("{cut} … [line truncated]")
}

// ----------------------------------------------------------------------
// read_file
// ----------------------------------------------------------------------

/// `read_file` tool (§8.3).
pub struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    fn spec(&self) -> dg_types::ToolSpec {
        spec(
            "read_file",
            "Read a text file page by page with line numbers. You must read a file (all pages) before overwriting it with write_file. Use offset and limit for large files. Binary files are rejected; use look or vision for images.",
            object_schema(
                json!({
                    "path": {"type": "string", "description": "File path (absolute or relative to the project root)"},
                    "offset": {"type": "integer", "minimum": 1, "description": "First line to read (1-based, default 1)"},
                    "limit": {"type": "integer", "minimum": 1, "description": "Number of lines to read (default 2000)"}
                }),
                &["path"],
            ),
            Concurrency::Parallel,
            10,
        )
    }

    fn classify(&self, input: &Value, ctx: &ToolCtx) -> Vec<PermissionNeed> {
        let Some(path) = arg_opt_str(input, "path") else {
            return vec![];
        };
        let resolved = resolve_path(path, &ctx.project_root, &ctx.policy);
        if resolved.invalid.is_some() {
            return vec![PermissionNeed::new(
                PermissionCategory::ReadOutside,
                format!("read invalid path {path}"),
                path,
            )];
        }
        vec![read_need(&resolved, ctx)]
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let path = match arg_str(&input, "path") {
            Ok(p) => p,
            Err(e) => return e,
        };
        let resolved = match resolve_arg(&ctx, path) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let rel = rel_display(&resolved, &ctx);
        if !resolved.exists {
            return ToolOutput::error(
                "not_found",
                format!("{rel} does not exist. Use list_dir or glob to find the right path."),
            );
        }
        if resolved.display.is_dir() {
            return ToolOutput::error(
                "is_directory",
                format!("{rel} is a directory. Use list_dir or glob instead."),
            );
        }
        let bytes = match std::fs::read(&resolved.display) {
            Ok(b) => b,
            Err(e) => return ToolOutput::error("io", format!("could not read {rel}: {e}.")),
        };
        let explicit_range = input.get("offset").is_some() || input.get("limit").is_some();
        let max_bytes = ctx.settings.read_whole_max_mb.saturating_mul(1024 * 1024);
        if !explicit_range && bytes.len() as u64 > max_bytes {
            return ToolOutput::error(
                "file_too_large",
                format!(
                    "{rel} is {:.1} MB (limit {} MB for whole-file reads). Call read_file with explicit offset and limit.",
                    bytes.len() as f64 / (1024.0 * 1024.0),
                    ctx.settings.read_whole_max_mb
                ),
            );
        }
        let Some(text_file) = decode_text(&bytes) else {
            return ToolOutput::error(
                "binary_file",
                format!("{rel} looks like a binary file. For images use look or vision."),
            );
        };
        let lines = split_lines(&text_file.text_lf);
        let total_lines = u32::try_from(lines.len()).unwrap_or(u32::MAX);
        let offset = arg_u64(&input, "offset", 1).max(1);
        let limit = arg_u64(&input, "limit", u64::from(ctx.settings.read_default_limit)).max(1);
        let start = u32::try_from(offset).unwrap_or(u32::MAX);
        if total_lines > 0 && start > total_lines {
            return ToolOutput::error(
                "out_of_range",
                format!("offset {start} is past the end of {rel} ({total_lines} lines)."),
            );
        }
        let end = if total_lines == 0 {
            0
        } else {
            u32::try_from(offset.saturating_add(limit).saturating_sub(1))
                .unwrap_or(u32::MAX)
                .min(total_lines)
        };

        let mut out = String::new();
        if total_lines > 0 {
            for (idx, line) in lines
                .iter()
                .enumerate()
                .skip((start - 1) as usize)
                .take((end - start + 1) as usize)
            {
                out.push_str(&format!(
                    "{:>6}\t{}\n",
                    idx + 1,
                    truncate_line(line, ctx.settings.read_max_line_chars)
                ));
            }
        }
        if total_lines == 0 {
            out.push_str("(empty file)\n");
        }
        if end < total_lines {
            out.push_str(&format!(
                "[showing lines {start}-{end} of {total_lines}; call again with offset={}]\n",
                end + 1
            ));
        }
        if text_file.crlf {
            out.push_str("[line endings: crlf]\n");
        } else if text_file.mixed {
            out.push_str("[line endings: mixed]\n");
        }

        // Update guard state.
        let hash = hash_bytes(&bytes);
        let existing = ctx
            .store
            .get_file_state(&ctx.run_id, &resolved.key)
            .await
            .ok()
            .flatten();
        let mut ranges: Vec<(u32, u32)> = if existing.as_ref().is_some_and(|s| s.hash == hash) {
            existing
                .as_ref()
                .map(|s| s.ranges.clone())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if total_lines > 0 {
            ranges = merge_ranges(&ranges, start, end);
        }
        let complete = ranges_cover_all(&ranges, total_lines);
        let meta = std::fs::metadata(&resolved.display).ok();
        let state = FileStateRow {
            run_id: ctx.run_id.clone(),
            path: resolved.key.clone(),
            hash,
            mtime_ns: meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)),
            size: i64::try_from(bytes.len()).unwrap_or(0),
            ranges,
            total_lines,
            complete,
            origin: "read".to_owned(),
            updated_at: dg_types::now_ms(),
        };
        if let Err(e) = ctx.store.upsert_file_state(state).await {
            return ToolOutput::error("storage", format!("could not record read state: {e}."));
        }

        ToolOutput::text(out, format!("read {rel} L{start}-{end} of {total_lines}"))
    }
}

// ----------------------------------------------------------------------
// write_file
// ----------------------------------------------------------------------

/// `write_file` tool (§8.3).
pub struct WriteFileTool;

#[async_trait]
impl Tool for WriteFileTool {
    fn spec(&self) -> dg_types::ToolSpec {
        spec(
            "write_file",
            "Create a new file or overwrite an existing file completely. Existing files must have been read fully with read_file in this session and must be unchanged on disk. For targeted changes prefer edit_file.",
            object_schema(
                json!({
                    "path": {"type": "string"},
                    "content": {"type": "string"}
                }),
                &["path", "content"],
            ),
            Concurrency::Serial,
            15,
        )
    }

    fn classify(&self, input: &Value, ctx: &ToolCtx) -> Vec<PermissionNeed> {
        let Some(path) = arg_opt_str(input, "path") else {
            return vec![];
        };
        let resolved = resolve_path(path, &ctx.project_root, &ctx.policy);
        if resolved.invalid.is_some() {
            return vec![PermissionNeed::new(
                PermissionCategory::WriteOutside,
                format!("write invalid path {path}"),
                path,
            )];
        }
        let mut needs = vec![write_need(&resolved, ctx)];
        if resolved.exists
            && let Some(content) = arg_opt_str(input, "content")
            && let Ok(disk) = disk_info(&resolved.display)
            && let Some(old) = decode_text(&disk.bytes)
        {
            let rel = rel_display(&resolved, ctx);
            if let Some(need) = mass_delete_check(ctx, &old.text_lf, content, &rel) {
                needs.push(need);
            }
        }
        needs
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let path = match arg_str(&input, "path") {
            Ok(p) => p,
            Err(e) => return e,
        };
        let content = match arg_str(&input, "content") {
            Ok(c) => c,
            Err(e) => return e,
        };
        let resolved = match resolve_arg(&ctx, path) {
            Ok(r) => r,
            Err(e) => return e,
        };
        if let Err(e) = forbidden_check(&resolved, &ctx) {
            return e;
        }
        let rel = rel_display(&resolved, &ctx);

        let _locks = match ctx
            .guard
            .lock_paths(std::slice::from_ref(&resolved.key), Duration::from_secs(5))
            .await
        {
            Ok(l) => l,
            Err(e) => return e,
        };

        let disk = match disk_info(&resolved.display) {
            Ok(d) => d,
            Err(e) => return ToolOutput::error("io", format!("could not stat {rel}: {e}.")),
        };
        let state = ctx
            .store
            .get_file_state(&ctx.run_id, &resolved.key)
            .await
            .ok()
            .flatten();
        if let Err(e) = check_overwrite(state.as_ref(), &disk, &rel) {
            return e;
        }
        if crate::failpoint::hit("after_verify") {
            return crate::guard::injected("after_verify");
        }
        crate::guard::failpoint_pause("after_verify").await;

        let existing_text = if disk.exists {
            match decode_text(&disk.bytes) {
                Some(t) => Some(t),
                None => {
                    return ToolOutput::error(
                        "binary_file",
                        format!("{rel} is a binary file and cannot be overwritten with text."),
                    );
                }
            }
        } else {
            None
        };
        let old_lf = existing_text
            .as_ref()
            .map(|t| t.text_lf.clone())
            .unwrap_or_default();
        let new_lf = content.replace("\r\n", "\n");

        if disk.exists {
            let old_lines = u32::try_from(old_lf.split('\n').count()).unwrap_or(0);
            if old_lines >= ctx.settings.mass_delete_min_lines {
                let (_, removed) = diff_stats(&old_lf, &new_lf);
                let ratio = f64::from(removed) / f64::from(old_lines.max(1));
                if ratio > ctx.settings.mass_delete_ratio {
                    let need = destructive_need(
                        &rel,
                        format!(
                            "removes {removed} of {old_lines} lines ({:.0}%)",
                            ratio * 100.0
                        ),
                    );
                    if let Err(e) = authorize_extra(&ctx, need).await {
                        return e;
                    }
                }
            }
        }

        if let Err(e) = snapshot_before_write(&ctx, &resolved).await {
            return e;
        }

        let (bom, crlf) = existing_text
            .as_ref()
            .map_or((false, false), |t| (t.bom, t.crlf));
        let bytes = encode_text(&new_lf, bom, crlf);
        if let Err(e) = write_atomic(&resolved.display, &bytes) {
            return ToolOutput::error("io", format!("could not write {rel}: {e}."));
        }
        let new_hash = hash_bytes(&bytes);
        // §8.3: the snapshot remembers what *this* turn produced, so a later revert can tell
        // its own change from somebody else's.
        if let Err(e) = ctx
            .store
            .set_snapshot_after(&ctx.turn_id, &resolved.key, Some(new_hash.clone()))
            .await
        {
            return ToolOutput::error(
                "storage",
                format!("could not record the produced hash of {rel}: {e}."),
            );
        }

        let lines = split_lines(&new_lf);
        let total_lines = u32::try_from(lines.len()).unwrap_or(0);
        let meta = std::fs::metadata(&resolved.display).ok();
        let new_state = FileStateRow {
            run_id: ctx.run_id.clone(),
            path: resolved.key.clone(),
            hash: new_hash,
            mtime_ns: meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)),
            size: i64::try_from(bytes.len()).unwrap_or(0),
            ranges: if total_lines > 0 {
                vec![(1, total_lines)]
            } else {
                vec![]
            },
            total_lines,
            complete: true,
            origin: "write".to_owned(),
            updated_at: dg_types::now_ms(),
        };
        if let Err(e) = ctx.store.upsert_file_state(new_state).await {
            return ToolOutput::error("storage", format!("could not record write state: {e}."));
        }
        if crate::failpoint::hit("after_state_update") {
            return crate::guard::injected("after_state_update");
        }

        let (added, removed) = if disk.exists {
            diff_stats(&old_lf, &new_lf)
        } else {
            (total_lines, 0)
        };
        let diff = unified_diff(
            if disk.exists { Some(&old_lf) } else { None },
            &new_lf,
            &rel,
            3,
        );
        let (inline_diff, diff_ref) = split_diff(&ctx, &diff);
        let op = if disk.exists { "overwrite" } else { "create" };
        let mut text = if disk.exists {
            format!("Wrote {rel}: +{added} -{removed}")
        } else {
            format!("Created {rel}: +{added}")
        };
        if disk.exists {
            let old_lines = u32::try_from(old_lf.split('\n').count()).unwrap_or(0);
            if old_lines >= ctx.settings.mass_delete_min_lines && removed > 0 {
                let ratio = f64::from(removed) / f64::from(old_lines.max(1));
                if ratio > ctx.settings.mass_delete_ratio {
                    text.push_str(&format!(
                        "\nWarning: this removed {removed} of {old_lines} lines ({:.0}%).",
                        ratio * 100.0
                    ));
                }
            }
        }

        let mut out = ToolOutput::text(text, format!("write {rel} +{added} -{removed}"));
        out.meta.file_changes.push(FileChangeInfo {
            path: rel,
            op: op.to_owned(),
            added,
            removed,
            diff: inline_diff,
            diff_ref,
        });
        out
    }
}

// ----------------------------------------------------------------------
// edit_file / multi_edit
// ----------------------------------------------------------------------

async fn run_edit_common(ctx: &ToolCtx, resolved: &ResolvedPath, edits: &[EditSpec]) -> ToolOutput {
    let rel = rel_display(resolved, ctx);
    let _locks = match ctx
        .guard
        .lock_paths(std::slice::from_ref(&resolved.key), Duration::from_secs(5))
        .await
    {
        Ok(l) => l,
        Err(e) => return e,
    };
    let disk = match disk_info(&resolved.display) {
        Ok(d) => d,
        Err(e) => return ToolOutput::error("io", format!("could not stat {rel}: {e}.")),
    };
    if !disk.exists {
        return ToolOutput::error(
            "not_found",
            format!("{rel} does not exist. Use write_file to create it."),
        );
    }
    let state = ctx
        .store
        .get_file_state(&ctx.run_id, &resolved.key)
        .await
        .ok()
        .flatten();
    let Some(state) = state else {
        return ToolOutput::error(
            "not_read",
            format!(
                "{rel} has not been read in this session. Read it with read_file before editing."
            ),
        );
    };
    if state.hash != disk.hash {
        return ToolOutput::error(
            "stale",
            format!(
                "{rel} changed on disk since you last read it. Re-read it, merge your change, then edit again."
            ),
        );
    }
    if crate::failpoint::hit("after_verify") {
        return crate::guard::injected("after_verify");
    }
    crate::guard::failpoint_pause("after_verify").await;
    let Some(text_file) = decode_text(&disk.bytes) else {
        return ToolOutput::error(
            "binary_file",
            format!("{rel} is a binary file and cannot be edited as text."),
        );
    };

    let result = match apply_edits(&text_file.text_lf, edits, ctx.settings.edit_no_match_hint) {
        Ok(r) => r,
        Err(e) => return e,
    };

    if let Some(need) = mass_delete_check(ctx, &text_file.text_lf, &result.new_text, &rel)
        && let Err(e) = authorize_extra(ctx, need).await
    {
        return e;
    }

    if let Err(e) = snapshot_before_write(ctx, resolved).await {
        return e;
    }

    let bytes = encode_text(&result.new_text, text_file.bom, text_file.crlf);
    if let Err(e) = write_atomic(&resolved.display, &bytes) {
        return ToolOutput::error("io", format!("could not write {rel}: {e}."));
    }
    let new_hash = hash_bytes(&bytes);
    if let Err(e) = ctx
        .store
        .set_snapshot_after(&ctx.turn_id, &resolved.key, Some(new_hash.clone()))
        .await
    {
        return ToolOutput::error(
            "storage",
            format!("could not record the produced hash of {rel}: {e}."),
        );
    }

    let total_lines = result.new_line_count;
    let (ranges, complete) = if state.complete {
        (
            if total_lines > 0 {
                vec![(1, total_lines)]
            } else {
                vec![]
            },
            true,
        )
    } else if edits.len() == 1 {
        let old_lines = u32::try_from(edits[0].old_text.split('\n').count()).unwrap_or(1);
        let new_lines = u32::try_from(edits[0].new_text.split('\n').count()).unwrap_or(1);
        let shifted = shift_ranges(
            &state.ranges,
            result.first_changed_line,
            old_lines,
            new_lines,
        );
        (shifted.clone(), ranges_cover_all(&shifted, total_lines))
    } else {
        (Vec::new(), false)
    };
    let meta = std::fs::metadata(&resolved.display).ok();
    let new_state = FileStateRow {
        run_id: ctx.run_id.clone(),
        path: resolved.key.clone(),
        hash: new_hash,
        mtime_ns: meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)),
        size: i64::try_from(bytes.len()).unwrap_or(0),
        ranges,
        total_lines,
        complete,
        origin: "edit".to_owned(),
        updated_at: dg_types::now_ms(),
    };
    if let Err(e) = ctx.store.upsert_file_state(new_state).await {
        return ToolOutput::error("storage", format!("could not record edit state: {e}."));
    }
    if crate::failpoint::hit("after_state_update") {
        return crate::guard::injected("after_state_update");
    }

    let diff = unified_diff(Some(&text_file.text_lf), &result.new_text, &rel, 3);
    let (inline_diff, diff_ref) = split_diff(ctx, &diff);
    let text = format!(
        "Edited {rel}: +{} -{}\n{}",
        result.added, result.removed, result.context
    );
    let mut out = ToolOutput::text(
        text,
        format!("edit {rel} +{} -{}", result.added, result.removed),
    );
    out.meta.file_changes.push(FileChangeInfo {
        path: rel,
        op: "edit".to_owned(),
        added: result.added,
        removed: result.removed,
        diff: inline_diff,
        diff_ref,
    });
    out
}

/// `edit_file` tool (§8.3).
pub struct EditFileTool;

#[async_trait]
impl Tool for EditFileTool {
    fn spec(&self) -> dg_types::ToolSpec {
        spec(
            "edit_file",
            "Replace an exact text snippet in an existing file. The file must have been read in this session and be unchanged on disk. old_text must match exactly once unless replace_all is true.",
            object_schema(
                json!({
                    "path": {"type": "string"},
                    "old_text": {"type": "string"},
                    "new_text": {"type": "string"},
                    "replace_all": {"type": "boolean", "default": false}
                }),
                &["path", "old_text", "new_text"],
            ),
            Concurrency::Serial,
            15,
        )
    }

    fn classify(&self, input: &Value, ctx: &ToolCtx) -> Vec<PermissionNeed> {
        let Some(path) = arg_opt_str(input, "path") else {
            return vec![];
        };
        let resolved = resolve_path(path, &ctx.project_root, &ctx.policy);
        if resolved.invalid.is_some() {
            return vec![PermissionNeed::new(
                PermissionCategory::WriteOutside,
                format!("edit invalid path {path}"),
                path,
            )];
        }
        vec![write_need(&resolved, ctx)]
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let path = match arg_str(&input, "path") {
            Ok(p) => p,
            Err(e) => return e,
        };
        let old_text = match arg_str(&input, "old_text") {
            Ok(t) => t,
            Err(e) => return e,
        };
        let new_text = match arg_str(&input, "new_text") {
            Ok(t) => t,
            Err(e) => return e,
        };
        let resolved = match resolve_arg(&ctx, path) {
            Ok(r) => r,
            Err(e) => return e,
        };
        if let Err(e) = forbidden_check(&resolved, &ctx) {
            return e;
        }
        let edits = vec![EditSpec {
            old_text: old_text.to_owned(),
            new_text: new_text.to_owned(),
            replace_all: arg_bool(&input, "replace_all", false),
        }];
        run_edit_common(&ctx, &resolved, &edits).await
    }
}

/// `multi_edit` tool (§8.3).
pub struct MultiEditTool;

#[async_trait]
impl Tool for MultiEditTool {
    fn spec(&self) -> dg_types::ToolSpec {
        spec(
            "multi_edit",
            "Apply several exact text replacements to one file atomically (all or nothing). Each old_text must match exactly once on the text as edited so far.",
            object_schema(
                json!({
                    "path": {"type": "string"},
                    "edits": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_text": {"type": "string"},
                                "new_text": {"type": "string"},
                                "replace_all": {"type": "boolean"}
                            },
                            "required": ["old_text", "new_text"]
                        }
                    }
                }),
                &["path", "edits"],
            ),
            Concurrency::Serial,
            15,
        )
    }

    fn classify(&self, input: &Value, ctx: &ToolCtx) -> Vec<PermissionNeed> {
        let Some(path) = arg_opt_str(input, "path") else {
            return vec![];
        };
        let resolved = resolve_path(path, &ctx.project_root, &ctx.policy);
        if resolved.invalid.is_some() {
            return vec![PermissionNeed::new(
                PermissionCategory::WriteOutside,
                format!("edit invalid path {path}"),
                path,
            )];
        }
        vec![write_need(&resolved, ctx)]
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let path = match arg_str(&input, "path") {
            Ok(p) => p,
            Err(e) => return e,
        };
        let resolved = match resolve_arg(&ctx, path) {
            Ok(r) => r,
            Err(e) => return e,
        };
        if let Err(e) = forbidden_check(&resolved, &ctx) {
            return e;
        }
        let Some(items) = input.get("edits").and_then(Value::as_array) else {
            return ToolOutput::error("invalid_args", "field `edits` must be an array.");
        };
        if items.is_empty() {
            return ToolOutput::error("invalid_args", "field `edits` must not be empty.");
        }
        let mut edits = Vec::with_capacity(items.len());
        for (idx, item) in items.iter().enumerate() {
            let old_text = match arg_str(item, "old_text") {
                Ok(t) => t.to_owned(),
                Err(_) => {
                    return ToolOutput::error(
                        "invalid_args",
                        format!("edits[{idx}].old_text must be a string."),
                    );
                }
            };
            let new_text = match arg_str(item, "new_text") {
                Ok(t) => t.to_owned(),
                Err(_) => {
                    return ToolOutput::error(
                        "invalid_args",
                        format!("edits[{idx}].new_text must be a string."),
                    );
                }
            };
            edits.push(EditSpec {
                old_text,
                new_text,
                replace_all: arg_bool(item, "replace_all", false),
            });
        }
        run_edit_common(&ctx, &resolved, &edits).await
    }
}

// ----------------------------------------------------------------------
// delete_file / move_file
// ----------------------------------------------------------------------

/// `delete_file` tool (§8.3).
pub struct DeleteFileTool;

#[async_trait]
impl Tool for DeleteFileTool {
    fn spec(&self) -> dg_types::ToolSpec {
        spec(
            "delete_file",
            "Delete a single file (snapshot is taken first so the turn can be reverted). Directories are rejected; use the shell with permission for directories.",
            object_schema(json!({"path": {"type": "string"}}), &["path"]),
            Concurrency::Serial,
            15,
        )
    }

    fn classify(&self, input: &Value, ctx: &ToolCtx) -> Vec<PermissionNeed> {
        let Some(path) = arg_opt_str(input, "path") else {
            return vec![];
        };
        let resolved = resolve_path(path, &ctx.project_root, &ctx.policy);
        let rel = rel_display(&resolved, ctx);
        vec![
            write_need(&resolved, ctx),
            destructive_need(&rel, format!("delete {rel}")),
        ]
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let path = match arg_str(&input, "path") {
            Ok(p) => p,
            Err(e) => return e,
        };
        let resolved = match resolve_arg(&ctx, path) {
            Ok(r) => r,
            Err(e) => return e,
        };
        if let Err(e) = forbidden_check(&resolved, &ctx) {
            return e;
        }
        let rel = rel_display(&resolved, &ctx);
        let _locks = match ctx
            .guard
            .lock_paths(std::slice::from_ref(&resolved.key), Duration::from_secs(5))
            .await
        {
            Ok(l) => l,
            Err(e) => return e,
        };
        if !resolved.exists {
            return ToolOutput::error(
                "not_found",
                format!("{rel} does not exist. Nothing to delete."),
            );
        }
        if resolved.display.is_dir() {
            return ToolOutput::error(
                "is_directory",
                format!(
                    "{rel} is a directory. Use the shell with permission to remove directories."
                ),
            );
        }
        let disk = match disk_info(&resolved.display) {
            Ok(d) => d,
            Err(e) => return ToolOutput::error("io", format!("could not read {rel}: {e}.")),
        };
        if let Err(e) = snapshot_before_write(&ctx, &resolved).await {
            return e;
        }
        if let Err(e) = std::fs::remove_file(&resolved.display) {
            return ToolOutput::error("io", format!("could not delete {rel}: {e}."));
        }
        // §8.3: `after_sha256 = None` records "this turn removed the file".
        if let Err(e) = ctx
            .store
            .set_snapshot_after(&ctx.turn_id, &resolved.key, None)
            .await
        {
            return ToolOutput::error(
                "storage",
                format!("could not record the deletion of {rel}: {e}."),
            );
        }
        let _ = ctx
            .store
            .delete_file_state(&ctx.run_id, &resolved.key)
            .await;
        if crate::failpoint::hit("after_state_update") {
            return crate::guard::injected("after_state_update");
        }
        let old_text = decode_text(&disk.bytes).map(|t| t.text_lf);
        let removed = old_text
            .as_ref()
            .map_or(0, |t| u32::try_from(split_lines(t).len()).unwrap_or(0));
        let diff = unified_diff(old_text.as_deref(), "", &rel, 3);
        let (inline_diff, diff_ref) = split_diff(&ctx, &diff);
        let mut out = ToolOutput::text(
            format!("Deleted {rel}: -{removed}"),
            format!("delete {rel} -{removed}"),
        );
        out.meta.file_changes.push(FileChangeInfo {
            path: rel,
            op: "delete".to_owned(),
            added: 0,
            removed,
            diff: inline_diff,
            diff_ref,
        });
        out
    }
}

/// `move_file` tool (§8.3).
pub struct MoveFileTool;

#[async_trait]
impl Tool for MoveFileTool {
    fn spec(&self) -> dg_types::ToolSpec {
        spec(
            "move_file",
            "Move or rename a file. Both paths are snapshotted so the turn can be reverted. Overwriting an existing destination requires overwrite=true.",
            object_schema(
                json!({
                    "from": {"type": "string"},
                    "to": {"type": "string"},
                    "overwrite": {"type": "boolean", "default": false}
                }),
                &["from", "to"],
            ),
            Concurrency::Serial,
            15,
        )
    }

    fn classify(&self, input: &Value, ctx: &ToolCtx) -> Vec<PermissionNeed> {
        let mut needs = Vec::new();
        for key in ["from", "to"] {
            if let Some(path) = arg_opt_str(input, key) {
                let resolved = resolve_path(path, &ctx.project_root, &ctx.policy);
                needs.push(write_need(&resolved, ctx));
            }
        }
        let from = arg_opt_str(input, "from").unwrap_or("");
        let to = arg_opt_str(input, "to").unwrap_or("");
        needs.push(destructive_need(
            &format!("{from} -> {to}"),
            format!("move {from} to {to}"),
        ));
        needs
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let from = match arg_str(&input, "from") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let to = match arg_str(&input, "to") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let overwrite = arg_bool(&input, "overwrite", false);
        let from_resolved = match resolve_arg(&ctx, from) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let to_resolved = match resolve_arg(&ctx, to) {
            Ok(r) => r,
            Err(e) => return e,
        };
        if let Err(e) = forbidden_check(&from_resolved, &ctx) {
            return e;
        }
        if let Err(e) = forbidden_check(&to_resolved, &ctx) {
            return e;
        }
        let from_rel = rel_display(&from_resolved, &ctx);
        let to_rel = rel_display(&to_resolved, &ctx);

        let _locks = match ctx
            .guard
            .lock_paths(
                &[from_resolved.key.clone(), to_resolved.key.clone()],
                Duration::from_secs(5),
            )
            .await
        {
            Ok(l) => l,
            Err(e) => return e,
        };

        if !from_resolved.exists || from_resolved.display.is_dir() {
            return ToolOutput::error(
                "not_found",
                format!(
                    "{from_rel} does not exist or is a directory. Only single files can be moved."
                ),
            );
        }
        if to_resolved.display.is_dir() {
            return ToolOutput::error(
                "is_directory",
                format!("{to_rel} is a directory. Provide a full destination file path."),
            );
        }
        if to_resolved.exists && !overwrite {
            return ToolOutput::error(
                "exists",
                format!("{to_rel} already exists. Pass overwrite=true or choose another path."),
            );
        }

        let from_disk = match disk_info(&from_resolved.display) {
            Ok(d) => d,
            Err(e) => return ToolOutput::error("io", format!("could not read {from_rel}: {e}.")),
        };
        let old_from_text = decode_text(&from_disk.bytes).map(|t| t.text_lf);
        let to_old_text = if to_resolved.exists {
            disk_info(&to_resolved.display)
                .ok()
                .and_then(|d| decode_text(&d.bytes))
                .map(|t| t.text_lf)
        } else {
            None
        };

        // Snapshot both paths under the same locks.
        if let Err(e) = snapshot_before_write(&ctx, &from_resolved).await {
            return e;
        }
        if let Err(e) = snapshot_before_write(&ctx, &to_resolved).await {
            return e;
        }

        if let Err(e) = write_atomic(&to_resolved.display, &from_disk.bytes) {
            return ToolOutput::error("io", format!("could not write {to_rel}: {e}."));
        }
        if let Err(e) = std::fs::remove_file(&from_resolved.display) {
            return ToolOutput::error(
                "io",
                format!("wrote {to_rel} but could not remove {from_rel}: {e}."),
            );
        }
        // §8.3: the source is gone (`None`), the destination holds what the turn wrote.
        if let Err(e) = ctx
            .store
            .set_snapshot_after(
                &ctx.turn_id,
                &to_resolved.key,
                Some(hash_bytes(&from_disk.bytes)),
            )
            .await
        {
            return ToolOutput::error(
                "storage",
                format!("could not record the produced hash of {to_rel}: {e}."),
            );
        }
        if let Err(e) = ctx
            .store
            .set_snapshot_after(&ctx.turn_id, &from_resolved.key, None)
            .await
        {
            return ToolOutput::error(
                "storage",
                format!("could not record the move of {from_rel}: {e}."),
            );
        }

        let _ = ctx
            .store
            .delete_file_state(&ctx.run_id, &from_resolved.key)
            .await;
        let new_text = decode_text(&from_disk.bytes).map(|t| t.text_lf);
        let total_lines = new_text
            .as_ref()
            .map_or(0, |t| u32::try_from(split_lines(t).len()).unwrap_or(0));
        let meta = std::fs::metadata(&to_resolved.display).ok();
        let new_state = FileStateRow {
            run_id: ctx.run_id.clone(),
            path: to_resolved.key.clone(),
            hash: hash_bytes(&from_disk.bytes),
            mtime_ns: meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX)),
            size: i64::try_from(from_disk.bytes.len()).unwrap_or(0),
            ranges: if total_lines > 0 {
                vec![(1, total_lines)]
            } else {
                vec![]
            },
            total_lines,
            complete: true,
            origin: "write".to_owned(),
            updated_at: dg_types::now_ms(),
        };
        let _ = ctx.store.upsert_file_state(new_state).await;
        if crate::failpoint::hit("after_state_update") {
            return crate::guard::injected("after_state_update");
        }

        let from_removed = old_from_text
            .as_ref()
            .map_or(0, |t| u32::try_from(split_lines(t).len()).unwrap_or(0));
        let from_diff = unified_diff(old_from_text.as_deref(), "", &from_rel, 3);
        let (from_inline, from_ref) = split_diff(&ctx, &from_diff);
        let to_diff = unified_diff(
            to_old_text.as_deref(),
            new_text.as_deref().unwrap_or(""),
            &to_rel,
            3,
        );
        let (to_inline, to_ref) = split_diff(&ctx, &to_diff);

        let mut out = ToolOutput::text(
            format!("Moved {from_rel} -> {to_rel}"),
            format!("move {from_rel} -> {to_rel}"),
        );
        out.meta.file_changes.push(FileChangeInfo {
            path: from_rel,
            op: "delete".to_owned(),
            added: 0,
            removed: from_removed,
            diff: from_inline,
            diff_ref: from_ref,
        });
        out.meta.file_changes.push(FileChangeInfo {
            path: to_rel,
            op: if to_old_text.is_some() {
                "overwrite"
            } else {
                "create"
            }
            .to_owned(),
            added: total_lines,
            removed: 0,
            diff: to_inline,
            diff_ref: to_ref,
        });
        out
    }
}

// ----------------------------------------------------------------------
// list_dir
// ----------------------------------------------------------------------

/// `list_dir` tool (§8).
pub struct ListDirTool;

#[async_trait]
impl Tool for ListDirTool {
    fn spec(&self) -> dg_types::ToolSpec {
        spec(
            "list_dir",
            "List directory contents. Protected files (secrets) and paths outside the project are skipped and counted.",
            object_schema(
                json!({
                    "path": {"type": "string", "description": "Directory path (default project root)"},
                    "depth": {"type": "integer", "minimum": 1, "maximum": 5, "default": 1},
                    "max_entries": {"type": "integer", "minimum": 1}
                }),
                &[],
            ),
            Concurrency::Parallel,
            15,
        )
    }

    fn classify(&self, input: &Value, ctx: &ToolCtx) -> Vec<PermissionNeed> {
        let path = arg_opt_str(input, "path").unwrap_or(".");
        let resolved = resolve_path(path, &ctx.project_root, &ctx.policy);
        if resolved.invalid.is_some() {
            return vec![PermissionNeed::new(
                PermissionCategory::ReadOutside,
                format!("list invalid path {path}"),
                path,
            )];
        }
        vec![read_need(&resolved, ctx)]
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let path = arg_opt_str(&input, "path").unwrap_or(".");
        let resolved = match resolve_arg(&ctx, path) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let rel = rel_display(&resolved, &ctx);
        if !resolved.exists {
            return ToolOutput::error("not_found", format!("{rel} does not exist."));
        }
        if !resolved.display.is_dir() {
            return ToolOutput::error(
                "not_a_directory",
                format!("{rel} is not a directory. Use read_file for files."),
            );
        }
        let depth = arg_u64(&input, "depth", 1).clamp(1, 5) as u32;
        let max_entries = arg_u64(
            &input,
            "max_entries",
            u64::from(ctx.settings.list_dir_max_entries),
        ) as usize;

        let mut lines: Vec<String> = Vec::new();
        let mut skipped_protected = 0u32;
        let mut omitted = 0u32;
        let mut total = 0usize;

        /// Mutable accumulator of the recursive `list_dir` walk.
        struct WalkAcc<'a> {
            lines: &'a mut Vec<String>,
            skipped: &'a mut u32,
            omitted: &'a mut u32,
            max_entries: usize,
            total: &'a mut usize,
        }

        fn walk(dir: &Path, depth_left: u32, indent: usize, ctx: &ToolCtx, acc: &mut WalkAcc<'_>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            let mut items: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            items.sort_by(|a, b| {
                let ad = a.is_dir();
                let bd = b.is_dir();
                bd.cmp(&ad).then_with(|| {
                    a.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_lowercase()
                        .cmp(
                            &b.file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .to_lowercase(),
                        )
                })
            });
            for item in items {
                let resolved = resolve_path(&item.to_string_lossy(), dir, &ctx.policy);
                if resolved.invalid.is_some() {
                    continue;
                }
                if dg_permissions::is_read_protected(&resolved, &ctx.policy) {
                    *acc.skipped += 1;
                    continue;
                }
                // Do not follow symlinks/junctions whose canonical target escapes the project.
                if !resolved.in_project {
                    continue;
                }
                *acc.total += 1;
                if acc.lines.len() >= acc.max_entries {
                    *acc.omitted += 1;
                    continue;
                }
                let name = item
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let pad = "  ".repeat(indent);
                if item.is_dir() {
                    acc.lines.push(format!("{pad}{name}/"));
                    if depth_left > 1 {
                        walk(&item, depth_left - 1, indent + 1, ctx, acc);
                    }
                } else {
                    let size = std::fs::metadata(&item).map_or(0, |m| m.len());
                    acc.lines.push(format!("{pad}{name} ({size} bytes)"));
                }
            }
        }

        walk(
            &resolved.display,
            depth,
            0,
            &ctx,
            &mut WalkAcc {
                lines: &mut lines,
                skipped: &mut skipped_protected,
                omitted: &mut omitted,
                max_entries,
                total: &mut total,
            },
        );

        let mut out = lines.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        if omitted > 0 {
            out.push_str(&format!("[{omitted} entries omitted]\n"));
        }
        if skipped_protected > 0 {
            out.push_str(&format!("[{skipped_protected} protected files skipped]\n"));
        }
        if total == 0 {
            out.push_str("(empty directory)\n");
        }
        ToolOutput::text(out, format!("list {rel}"))
    }
}

// ----------------------------------------------------------------------
// glob
// ----------------------------------------------------------------------

/// `glob` tool (§8).
pub struct GlobTool;

#[async_trait]
impl Tool for GlobTool {
    fn spec(&self) -> dg_types::ToolSpec {
        spec(
            "glob",
            "Find files by glob pattern (e.g. `**/*.rs` or `src/**/*.ts`). Respects .gitignore. Protected files and paths outside the project are skipped.",
            object_schema(
                json!({
                    "pattern": {"type": "string"},
                    "path": {"type": "string", "description": "Directory to search (default project root)"},
                    "max_results": {"type": "integer", "minimum": 1}
                }),
                &["pattern"],
            ),
            Concurrency::Parallel,
            15,
        )
    }

    fn classify(&self, input: &Value, ctx: &ToolCtx) -> Vec<PermissionNeed> {
        let path = arg_opt_str(input, "path").unwrap_or(".");
        let resolved = resolve_path(path, &ctx.project_root, &ctx.policy);
        if resolved.invalid.is_some() {
            return vec![PermissionNeed::new(
                PermissionCategory::ReadOutside,
                format!("glob invalid path {path}"),
                path,
            )];
        }
        vec![read_need(&resolved, ctx)]
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let pattern = match arg_str(&input, "pattern") {
            Ok(p) => p,
            Err(e) => return e,
        };
        let path = arg_opt_str(&input, "path").unwrap_or(".");
        let resolved = match resolve_arg(&ctx, path) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let rel = rel_display(&resolved, &ctx);
        if !resolved.exists || !resolved.display.is_dir() {
            return ToolOutput::error("not_found", format!("{rel} is not an existing directory."));
        }
        let matcher = match globset::GlobBuilder::new(pattern)
            .case_insensitive(cfg!(windows))
            .literal_separator(false)
            .build()
        {
            Ok(g) => globset::GlobSetBuilder::new().add(g).build(),
            Err(e) => {
                return ToolOutput::error("invalid_pattern", format!("bad glob pattern: {e}."));
            }
        };
        let Ok(matcher) = matcher else {
            return ToolOutput::error("invalid_pattern", "bad glob pattern.");
        };
        let max_results = arg_u64(
            &input,
            "max_results",
            u64::from(ctx.settings.glob_max_results),
        ) as usize;

        let mut results: Vec<String> = Vec::new();
        let mut skipped_protected = 0u32;
        let mut omitted = 0u32;
        for entry in ignore::WalkBuilder::new(&resolved.display)
            .hidden(false)
            .follow_links(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .build()
            .flatten()
        {
            let p = entry.path();
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let Ok(rel_path) = p.strip_prefix(&resolved.display) else {
                continue;
            };
            let rel_str = rel_path.to_string_lossy().replace('\\', "/");
            if !matcher.is_match(&rel_str) {
                continue;
            }
            let entry_resolved = resolve_path(&p.to_string_lossy(), &resolved.display, &ctx.policy);
            if entry_resolved.invalid.is_some() {
                continue;
            }
            if dg_permissions::is_read_protected(&entry_resolved, &ctx.policy) {
                skipped_protected += 1;
                continue;
            }
            if !entry_resolved.in_project {
                continue;
            }
            if results.len() >= max_results {
                omitted += 1;
                continue;
            }
            results.push(rel_str);
        }
        results.sort();
        let mut out = results.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        if omitted > 0 {
            out.push_str(&format!("[{omitted} more results omitted]\n"));
        }
        if skipped_protected > 0 {
            out.push_str(&format!("[{skipped_protected} protected files skipped]\n"));
        }
        if results.is_empty() {
            out.push_str("(no matches)\n");
        }
        ToolOutput::text(out, format!("glob {pattern} -> {} files", results.len()))
    }
}

// ----------------------------------------------------------------------
// grep
// ----------------------------------------------------------------------

/// `grep` tool (§8, uses the ripgrep engine crates).
pub struct GrepTool;

struct GrepSink {
    rel: String,
    mode: String,
    lines: Vec<String>,
    match_count: u32,
    head_limit: u32,
    limited: bool,
    file_matched: bool,
}

impl grep_searcher::Sink for GrepSink {
    type Error = std::io::Error;

    fn matched(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        mat: &grep_searcher::SinkMatch<'_>,
    ) -> Result<bool, Self::Error> {
        let line_no = mat.line_number().unwrap_or(0);
        self.file_matched = true;
        match self.mode.as_str() {
            "files" => Ok(false),
            "count" => {
                self.match_count += 1;
                Ok(true)
            }
            _ => {
                if self.match_count >= self.head_limit {
                    self.limited = true;
                    return Ok(false);
                }
                let text = String::from_utf8_lossy(mat.bytes())
                    .trim_end_matches(['\r', '\n'])
                    .to_owned();
                self.lines
                    .push(format!("{}:{}:{}", self.rel, line_no, text));
                self.match_count += 1;
                if self.match_count >= self.head_limit {
                    self.limited = true;
                    return Ok(false);
                }
                Ok(true)
            }
        }
    }

    fn context(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        ctx: &grep_searcher::SinkContext<'_>,
    ) -> Result<bool, Self::Error> {
        if self.mode == "lines" {
            let line_no = ctx.line_number().unwrap_or(0);
            let text = String::from_utf8_lossy(ctx.bytes())
                .trim_end_matches(['\r', '\n'])
                .to_owned();
            self.lines
                .push(format!("{}-{}-{}", self.rel, line_no, text));
        }
        Ok(true)
    }

    fn binary_data(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        _binary_byte_offset: u64,
    ) -> Result<bool, Self::Error> {
        Ok(false)
    }
}

/// Accumulates `grep` results across files without holding a borrow of the
/// caller's locals (§8.1 `grep`).
struct GrepAccumulator {
    output_mode: String,
    head_limit: u32,
    lines: Vec<String>,
    total_matches: u32,
    limited: bool,
    files_with_matches: u32,
    count_files: Vec<(String, u32)>,
}

impl GrepAccumulator {
    fn new(output_mode: String, head_limit: u32) -> Self {
        Self {
            output_mode,
            head_limit,
            lines: Vec::new(),
            total_matches: 0,
            limited: false,
            files_with_matches: 0,
            count_files: Vec::new(),
        }
    }

    fn search(
        &mut self,
        searcher: &mut grep_searcher::Searcher,
        matcher: &grep_regex::RegexMatcher,
        file: &Path,
        rel_label: &str,
    ) {
        let mut sink = GrepSink {
            rel: rel_label.to_owned(),
            mode: self.output_mode.clone(),
            lines: Vec::new(),
            match_count: 0,
            head_limit: self.head_limit,
            limited: false,
            file_matched: false,
        };
        if searcher.search_path(matcher, file, &mut sink).is_err() {
            return;
        }
        if sink.limited {
            self.limited = true;
        }
        match self.output_mode.as_str() {
            "files" => {
                if sink.file_matched {
                    self.files_with_matches += 1;
                    self.lines.push(rel_label.to_owned());
                }
            }
            "count" => {
                if sink.match_count > 0 {
                    self.count_files
                        .push((rel_label.to_owned(), sink.match_count));
                    self.total_matches += sink.match_count;
                }
            }
            _ => {
                self.total_matches += sink.match_count;
                self.lines.extend(sink.lines);
            }
        }
    }
}

fn type_extensions(type_name: &str) -> Option<&'static [&'static str]> {
    Some(match type_name {
        "rust" | "rs" => &["rs"],
        "python" | "py" => &["py", "pyi"],
        "ts" | "typescript" => &["ts", "tsx"],
        "js" | "javascript" => &["js", "jsx", "mjs", "cjs"],
        "json" => &["json"],
        "toml" => &["toml"],
        "md" | "markdown" => &["md", "markdown"],
        "yaml" | "yml" => &["yaml", "yml"],
        "css" => &["css"],
        "html" => &["html", "htm"],
        "go" => &["go"],
        "c" => &["c", "h"],
        "cpp" => &["cpp", "cc", "cxx", "hpp", "hh"],
        "bash" | "sh" => &["sh", "bash"],
        "sql" => &["sql"],
        _ => return None,
    })
}

#[async_trait]
impl Tool for GrepTool {
    fn spec(&self) -> dg_types::ToolSpec {
        spec(
            "grep",
            "Search file contents with a regular expression (ripgrep engine). Respects .gitignore. Protected files and paths outside the project are skipped unless explicitly targeted.",
            object_schema(
                json!({
                    "pattern": {"type": "string"},
                    "path": {"type": "string", "description": "File or directory to search (default project root)"},
                    "glob": {"type": "string", "description": "Glob filter for file paths"},
                    "type": {"type": "string", "description": "File type filter (e.g. rust, python, ts)"},
                    "case_insensitive": {"type": "boolean", "default": false},
                    "multiline": {"type": "boolean", "default": false},
                    "context": {"type": "integer", "minimum": 0, "default": 0},
                    "output_mode": {"type": "string", "enum": ["files", "lines", "count"], "default": "lines"},
                    "head_limit": {"type": "integer", "minimum": 1}
                }),
                &["pattern"],
            ),
            Concurrency::Parallel,
            30,
        )
    }

    fn classify(&self, input: &Value, ctx: &ToolCtx) -> Vec<PermissionNeed> {
        let path = arg_opt_str(input, "path").unwrap_or(".");
        let resolved = resolve_path(path, &ctx.project_root, &ctx.policy);
        if resolved.invalid.is_some() {
            return vec![PermissionNeed::new(
                PermissionCategory::ReadOutside,
                format!("grep invalid path {path}"),
                path,
            )];
        }
        // Explicit target: classify by resolved path (protected file asks).
        if resolved.exists && resolved.display.is_file() {
            return vec![read_need(&resolved, ctx)];
        }
        vec![read_need(&resolved, ctx)]
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let pattern = match arg_str(&input, "pattern") {
            Ok(p) => p,
            Err(e) => return e,
        };
        let path = arg_opt_str(&input, "path").unwrap_or(".");
        let resolved = match resolve_arg(&ctx, path) {
            Ok(r) => r,
            Err(e) => return e,
        };
        let rel = rel_display(&resolved, &ctx);
        if !resolved.exists {
            return ToolOutput::error("not_found", format!("{rel} does not exist."));
        }
        let output_mode = arg_opt_str(&input, "output_mode")
            .unwrap_or("lines")
            .to_owned();
        if !matches!(output_mode.as_str(), "files" | "lines" | "count") {
            return ToolOutput::error(
                "invalid_args",
                "output_mode must be files, lines, or count.",
            );
        }
        let case_insensitive = arg_bool(&input, "case_insensitive", false);
        let multiline = arg_bool(&input, "multiline", false);
        let context = arg_u64(&input, "context", 0).min(20) as usize;
        let head_limit = arg_u64(
            &input,
            "head_limit",
            u64::from(ctx.settings.grep_head_limit),
        ) as u32;

        let matcher = match grep_regex::RegexMatcherBuilder::new()
            .case_insensitive(case_insensitive)
            .multi_line(multiline)
            .build(pattern)
        {
            Ok(m) => m,
            Err(e) => {
                return ToolOutput::error("invalid_regex", format!("bad regex pattern: {e}."));
            }
        };
        let glob_matcher = match arg_opt_str(&input, "glob") {
            Some(g) => match globset::GlobBuilder::new(g)
                .case_insensitive(cfg!(windows))
                .literal_separator(false)
                .build()
            {
                Ok(glob) => globset::GlobSetBuilder::new().add(glob).build().ok(),
                Err(e) => {
                    return ToolOutput::error("invalid_pattern", format!("bad glob filter: {e}."));
                }
            },
            None => None,
        };
        let type_exts = match arg_opt_str(&input, "type") {
            Some(t) => match type_extensions(t) {
                Some(exts) => Some(exts),
                None => {
                    return ToolOutput::error(
                        "invalid_args",
                        format!(
                            "unknown file type `{t}`. Try rust, python, ts, js, json, toml, md, yaml, go, c, cpp, bash, sql."
                        ),
                    );
                }
            },
            None => None,
        };

        let mut searcher = grep_searcher::SearcherBuilder::new()
            .line_number(true)
            .before_context(context)
            .after_context(context)
            .multi_line(multiline)
            .binary_detection(grep_searcher::BinaryDetection::quit(b'\x00'))
            .build();

        let mut acc = GrepAccumulator::new(output_mode.clone(), head_limit);
        let mut skipped_protected = 0u32;

        if resolved.display.is_file() {
            acc.search(&mut searcher, &matcher, &resolved.display, &rel);
        } else {
            for entry in ignore::WalkBuilder::new(&resolved.display)
                .hidden(false)
                .follow_links(false)
                .git_ignore(true)
                .git_global(true)
                .git_exclude(true)
                .build()
                .flatten()
            {
                if acc.limited {
                    break;
                }
                let p = entry.path();
                if !entry.file_type().is_some_and(|t| t.is_file()) {
                    continue;
                }
                let Ok(rel_path) = p.strip_prefix(&resolved.display) else {
                    continue;
                };
                let rel_str = rel_path.to_string_lossy().replace('\\', "/");
                if let Some(gm) = &glob_matcher
                    && !gm.is_match(&rel_str)
                {
                    continue;
                }
                if let Some(exts) = type_exts {
                    let ext = p
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(str::to_ascii_lowercase)
                        .unwrap_or_default();
                    if !exts.contains(&ext.as_str()) {
                        continue;
                    }
                }
                let entry_resolved =
                    resolve_path(&p.to_string_lossy(), &resolved.display, &ctx.policy);
                if entry_resolved.invalid.is_some() {
                    continue;
                }
                if dg_permissions::is_read_protected(&entry_resolved, &ctx.policy) {
                    skipped_protected += 1;
                    continue;
                }
                if !entry_resolved.in_project {
                    continue;
                }
                acc.search(&mut searcher, &matcher, p, &rel_str);
            }
        }

        let mut out = String::new();
        match acc.output_mode.as_str() {
            "count" => {
                for (file, count) in &acc.count_files {
                    out.push_str(&format!("{file}:{count}\n"));
                }
                if acc.count_files.is_empty() {
                    out.push_str("(no matches)\n");
                }
            }
            _ => {
                out = acc.lines.join("\n");
                if !out.is_empty() {
                    out.push('\n');
                }
                if acc.lines.is_empty() {
                    out.push_str("(no matches)\n");
                }
            }
        }
        if acc.limited {
            out.push_str(&format!("[results limited to {head_limit}]\n"));
        }
        if skipped_protected > 0 {
            out.push_str(&format!("[{skipped_protected} protected files skipped]\n"));
        }
        let summary = match acc.output_mode.as_str() {
            "files" => format!("grep '{pattern}' {rel} -> {} files", acc.files_with_matches),
            "count" => format!("grep '{pattern}' {rel} -> {} files", acc.count_files.len()),
            _ => format!("grep '{pattern}' {rel} -> {} matches", acc.total_matches),
        };
        ToolOutput::text(out, summary)
    }
}

// ----------------------------------------------------------------------
// outline
// ----------------------------------------------------------------------

/// `outline` tool (§8.6).
pub struct OutlineTool;

#[async_trait]
impl Tool for OutlineTool {
    fn spec(&self) -> dg_types::ToolSpec {
        spec(
            "outline",
            "Show the code skeleton (classes, functions, methods) of one or more files using tree-sitter. Does not count as reading the file for the write guard.",
            object_schema(
                json!({
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "depth": {"type": "integer", "minimum": 1, "default": 2},
                    "with_docs": {"type": "boolean", "default": false}
                }),
                &["paths"],
            ),
            Concurrency::Parallel,
            20,
        )
    }

    fn classify(&self, input: &Value, ctx: &ToolCtx) -> Vec<PermissionNeed> {
        let mut needs = Vec::new();
        if let Some(paths) = input.get("paths").and_then(Value::as_array) {
            for p in paths.iter().filter_map(Value::as_str) {
                let resolved = resolve_path(p, &ctx.project_root, &ctx.policy);
                if resolved.invalid.is_some() {
                    needs.push(PermissionNeed::new(
                        PermissionCategory::ReadOutside,
                        format!("outline invalid path {p}"),
                        p,
                    ));
                } else {
                    needs.push(read_need(&resolved, ctx));
                }
            }
        }
        needs
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let Some(paths) = input.get("paths").and_then(Value::as_array) else {
            return ToolOutput::error("invalid_args", "field `paths` must be an array of strings.");
        };
        let depth = arg_u64(
            &input,
            "depth",
            u64::from(ctx.settings.outline_default_depth),
        ) as u32;
        let mut out = String::new();
        let mut ok_files = 0u32;
        for p in paths.iter().filter_map(Value::as_str) {
            let resolved = match resolve_arg(&ctx, p) {
                Ok(r) => r,
                Err(e) => {
                    out.push_str(&format!("{p}: {}\n", e.plain_text()));
                    continue;
                }
            };
            let rel = rel_display(&resolved, &ctx);
            if !resolved.exists || resolved.display.is_dir() {
                out.push_str(&format!("{rel}: ERROR[not_found]: file does not exist.\n"));
                continue;
            }
            let bytes = match std::fs::read(&resolved.display) {
                Ok(b) => b,
                Err(e) => {
                    out.push_str(&format!("{rel}: ERROR[io]: {e}.\n"));
                    continue;
                }
            };
            let Some(text) = decode_text(&bytes) else {
                out.push_str(&format!("{rel}: ERROR[binary_file]: not a text file.\n"));
                continue;
            };
            match dg_syntax::outline_for_path(&resolved.display, &text.text_lf, depth) {
                Ok(result) => {
                    ok_files += 1;
                    out.push_str(&format!("{rel}:\n"));
                    if result.has_errors {
                        out.push_str("has_syntax_errors: true\n");
                    }
                    for item in &result.items {
                        let pad = "  ".repeat(item.depth.saturating_sub(1));
                        out.push_str(&format!(
                            "{pad}{} {} [L{}-L{}]\n",
                            item.kind, item.signature, item.start_line, item.end_line
                        ));
                    }
                }
                Err(e) => {
                    out.push_str(&format!("{rel}: ERROR[{e}].\n"));
                }
            }
        }
        ToolOutput::text(out, format!("outline {ok_files} files"))
    }
}

// ----------------------------------------------------------------------
// repo_map
// ----------------------------------------------------------------------

/// `repo_map` tool (§8.6).
pub struct RepoMapTool;

#[async_trait]
impl Tool for RepoMapTool {
    fn spec(&self) -> dg_types::ToolSpec {
        spec(
            "repo_map",
            "Build a compact map of the repository: files with their top-level symbols, ranked by focus, recency, and size, within a token budget.",
            object_schema(
                json!({
                    "path": {"type": "string", "description": "Directory to map (default project root)"},
                    "max_tokens": {"type": "integer", "minimum": 100},
                    "focus": {"type": "array", "items": {"type": "string"}}
                }),
                &[],
            ),
            Concurrency::Parallel,
            20,
        )
    }

    fn classify(&self, input: &Value, ctx: &ToolCtx) -> Vec<PermissionNeed> {
        let path = arg_opt_str(input, "path").unwrap_or(".");
        let resolved = resolve_path(path, &ctx.project_root, &ctx.policy);
        if resolved.invalid.is_some() {
            return vec![PermissionNeed::new(
                PermissionCategory::ReadOutside,
                format!("repo_map invalid path {path}"),
                path,
            )];
        }
        vec![read_need(&resolved, ctx)]
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let path = arg_opt_str(&input, "path").unwrap_or(".");
        let resolved = match resolve_arg(&ctx, path) {
            Ok(r) => r,
            Err(e) => return e,
        };
        if !resolved.exists || !resolved.display.is_dir() {
            return ToolOutput::error("not_found", "repo_map path is not an existing directory.");
        }
        let max_tokens = arg_u64(
            &input,
            "max_tokens",
            u64::from(ctx.settings.repo_map_default_tokens),
        ) as usize;
        let focus: Vec<String> = input
            .get("focus")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_ascii_lowercase)
                    .collect()
            })
            .unwrap_or_default();

        let mut files: Vec<(String, PathBuf, u64, u64)> = Vec::new();
        for entry in ignore::WalkBuilder::new(&resolved.display)
            .hidden(false)
            .follow_links(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .build()
            .flatten()
        {
            let p = entry.path();
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let Ok(rel_path) = p.strip_prefix(&resolved.display) else {
                continue;
            };
            let rel_str = rel_path.to_string_lossy().replace('\\', "/");
            let entry_resolved = resolve_path(&p.to_string_lossy(), &resolved.display, &ctx.policy);
            if entry_resolved.invalid.is_some()
                || dg_permissions::is_read_protected(&entry_resolved, &ctx.policy)
                || !entry_resolved.in_project
            {
                continue;
            }
            let meta = entry.metadata().ok();
            let size = meta.as_ref().map_or(0, std::fs::Metadata::len);
            let mtime = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            files.push((rel_str, p.to_path_buf(), size, mtime));
        }

        // Rank: focus matches first, then recency, then size.
        files.sort_by(|a, b| {
            let af = focus.iter().any(|f| a.0.to_lowercase().contains(f));
            let bf = focus.iter().any(|f| b.0.to_lowercase().contains(f));
            bf.cmp(&af)
                .then_with(|| b.3.cmp(&a.3))
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.0.cmp(&b.0))
        });

        let budget_chars = (max_tokens as f64 * 3.5) as usize;
        let mut out = String::new();
        let mut used = 0usize;
        let mut omitted = 0usize;
        for (rel, abs, size, _) in &files {
            let mut block = format!("{rel}\n");
            if *size <= 512 * 1024
                && let Ok(bytes) = std::fs::read(abs)
                && let Some(text) = decode_text(&bytes)
                && let Ok(result) = dg_syntax::outline_for_path(abs, &text.text_lf, 2)
            {
                for item in &result.items {
                    let pad = "  ".repeat(item.depth.saturating_sub(1));
                    block.push_str(&format!(
                        "{pad}{} {} [L{}]\n",
                        item.kind, item.signature, item.start_line
                    ));
                }
            }
            if used + block.len() > budget_chars && used > 0 {
                omitted += 1;
                continue;
            }
            used += block.len();
            out.push_str(&block);
        }
        if omitted > 0 {
            out.push_str(&format!("[{omitted} more files omitted]\n"));
        }
        ToolOutput::text(out, format!("repo_map {} files", files.len() - omitted))
    }
}

/// Registers all file and search tools into a registry.
pub fn register_fs_tools(registry: &mut crate::ToolRegistry) {
    registry.register(Box::new(ReadFileTool));
    registry.register(Box::new(WriteFileTool));
    registry.register(Box::new(EditFileTool));
    registry.register(Box::new(MultiEditTool));
    registry.register(Box::new(DeleteFileTool));
    registry.register(Box::new(MoveFileTool));
    registry.register(Box::new(ListDirTool));
    registry.register(Box::new(GlobTool));
    registry.register(Box::new(GrepTool));
    registry.register(Box::new(OutlineTool));
    registry.register(Box::new(RepoMapTool));
}

/// Helper for tests: classify a path-based tool need.
#[must_use]
pub fn classify_path_for_test(path: &str, ctx: &ToolCtx) -> PermissionCategory {
    let resolved = resolve_path(path, &ctx.project_root, &ctx.policy);
    if resolved.invalid.is_some() {
        return PermissionCategory::ReadOutside;
    }
    shell_read_path_category(&resolved, &ctx.policy)
}

#[allow(dead_code)]
fn _unused(_: &DiskInfo, _: &PermissionEngine) {}
