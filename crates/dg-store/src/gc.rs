//! Garbage collection: outputs/reports TTL & size caps, diffs, snapshots, orphan secrets (§4.6, §21 #17).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use dg_types::{DgError, Result};
use rusqlite::Connection;

use crate::Store;

/// Summary of a GC pass.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GcReport {
    pub removed_files: usize,
    pub removed_bytes: u64,
    pub removed_rows: usize,
}

/// Returns secret ids referenced by `endpoint_keys`, `web_keys`, `mcp_servers` (`secret:<id>`),
/// and the telegram namespace in `kv_state` (§4.6).
pub fn secret_refs(conn: &Connection) -> Result<Vec<String>> {
    let mut refs: HashSet<String> = HashSet::new();
    for sql in [
        "SELECT secret_id FROM endpoint_keys",
        "SELECT secret_id FROM web_keys",
    ] {
        let mut stmt = conn
            .prepare(sql)
            .map_err(|e| DgError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| DgError::Storage(e.to_string()))?;
        for r in rows {
            refs.insert(r.map_err(|e| DgError::Storage(e.to_string()))?);
        }
    }
    // `secret:<id>` references inside mcp_servers.config_json.
    let mut stmt = conn
        .prepare("SELECT config_json FROM mcp_servers")
        .map_err(|e| DgError::Storage(e.to_string()))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| DgError::Storage(e.to_string()))?;
    for r in rows {
        let json = r.map_err(|e| DgError::Storage(e.to_string()))?;
        collect_secret_refs_from_str(&json, &mut refs);
    }
    // Telegram secrets live in the `telegram` kv namespace.
    let telegram_rows: i64 = conn
        .query_row(
            "SELECT count(*) FROM kv_state WHERE ns = 'telegram'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| DgError::Storage(e.to_string()))?;
    if telegram_rows > 0 {
        let mut stmt = conn
            .prepare("SELECT id FROM secrets WHERE id LIKE 'telegram.%'")
            .map_err(|e| DgError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| DgError::Storage(e.to_string()))?;
        for r in rows {
            refs.insert(r.map_err(|e| DgError::Storage(e.to_string()))?);
        }
    }
    let mut out: Vec<String> = refs.into_iter().collect();
    out.sort();
    Ok(out)
}

fn collect_secret_refs_from_str(text: &str, refs: &mut HashSet<String>) {
    let mut rest = text;
    while let Some(pos) = rest.find("secret:") {
        let after = &rest[pos + "secret:".len()..];
        let end = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(after.len());
        if end > 0 {
            refs.insert(after[..end].to_owned());
        }
        rest = &after[end..];
    }
}

/// Deletes secrets that no feature references any more.
pub async fn gc_orphan_secrets(store: &Store) -> Result<usize> {
    store
        .write(crate::Durability::Immediate, |conn| {
            let refs: HashSet<String> = secret_refs(conn)?.into_iter().collect();
            let mut stmt = conn
                .prepare("SELECT id FROM secrets")
                .map_err(|e| DgError::Storage(e.to_string()))?;
            let ids: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| DgError::Storage(e.to_string()))?
                .filter_map(std::result::Result::ok)
                .collect();
            let mut removed = 0usize;
            for id in ids {
                if !refs.contains(&id) {
                    conn.execute("DELETE FROM secrets WHERE id = ?1", rusqlite::params![id])
                        .map_err(|e| DgError::Storage(e.to_string()))?;
                    removed += 1;
                }
            }
            Ok(removed)
        })
        .await
}

/// Removes snapshot rows older than `retention_days` (0 = keep forever) and then
/// deletes blob files no longer referenced by any `snapshots` row.
pub async fn gc_snapshots(store: &Store, retention_days: u32) -> Result<GcReport> {
    let mut report = GcReport::default();
    if retention_days > 0 {
        let cutoff = dg_types::now_ms() - i64::from(retention_days) * 86_400_000;
        report.removed_rows = store
            .write(crate::Durability::Immediate, move |conn| {
                let changed = conn
                    .execute(
                        "DELETE FROM snapshots WHERE created_at < ?1",
                        rusqlite::params![cutoff],
                    )
                    .map_err(|e| DgError::Storage(e.to_string()))?;
                Ok(changed)
            })
            .await?;
    }
    let removed = gc_snapshot_blobs(store)?;
    report.removed_files = removed.len();
    Ok(report)
}

/// Deletes blob files under `DG_HOME/snapshots/` that no `snapshots` row references.
pub fn gc_snapshot_blobs(store: &Store) -> Result<Vec<String>> {
    let referenced: HashSet<String> = store.read_sync_refs()?;
    let root = store.dg_home().join("snapshots");
    let mut removed = Vec::new();
    collect_blob_files(&root, &mut |path| {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.contains(".tmp-") {
            let _ = std::fs::remove_file(path);
            return;
        }
        if !referenced.contains(&name) && std::fs::remove_file(path).is_ok() {
            removed.push(path.to_string_lossy().into_owned());
        }
    });
    Ok(removed)
}

fn collect_blob_files(dir: &Path, f: &mut impl FnMut(&Path)) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_blob_files(&path, f);
        } else {
            f(&path);
        }
    }
}

impl Store {
    /// Synchronously reads all referenced snapshot blob digests.
    fn read_sync_refs(&self) -> Result<HashSet<String>> {
        let mut set = HashSet::new();
        // Use a dedicated temporary connection? Reads must go through the pool; the
        // GC runs from sync contexts (delete_session), so use a blocking read via
        // the writer actor is not possible here. Instead read the DB file directly
        // read-only when the store is file-backed.
        if self.db_path().to_string_lossy() == ":memory:" {
            return Ok(set);
        }
        let conn =
            Connection::open_with_flags(self.db_path(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|e| DgError::Storage(e.to_string()))?;
        let mut stmt = conn
            .prepare("SELECT blob_sha256 FROM snapshots WHERE blob_sha256 IS NOT NULL")
            .map_err(|e| DgError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| DgError::Storage(e.to_string()))?;
        for r in rows {
            set.insert(r.map_err(|e| DgError::Storage(e.to_string()))?);
        }
        Ok(set)
    }
}

/// Cleans `outputs/` and `reports/` per session by TTL and a per-project size cap (§4.6).
/// Oldest files are removed first when over `max_mb`.
pub fn gc_outputs(project_root: &Path, retention_days: u32, max_mb: u64) -> Result<GcReport> {
    let mut report = GcReport::default();
    let base = project_root.join(".DigitalGhost");
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(u64::from(retention_days) * 86_400))
        .unwrap_or(SystemTime::UNIX_EPOCH);

    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    for sub in ["outputs", "reports"] {
        collect_files_with_meta(&base.join(sub), &mut files);
    }

    // TTL pass.
    let mut kept: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    for (path, size, modified) in files {
        if retention_days > 0 && modified < cutoff {
            if std::fs::remove_file(&path).is_ok() {
                report.removed_files += 1;
                report.removed_bytes += size;
            }
        } else {
            kept.push((path, size, modified));
        }
    }

    // Size cap pass: delete oldest first.
    let max_bytes = max_mb.saturating_mul(1024 * 1024);
    let total: u64 = kept.iter().map(|(_, size, _)| *size).sum();
    if total > max_bytes {
        kept.sort_by_key(|(_, _, modified)| *modified);
        let mut current = total;
        for (path, size, _) in kept {
            if current <= max_bytes {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                current = current.saturating_sub(size);
                report.removed_files += 1;
                report.removed_bytes += size;
            }
        }
    }
    Ok(report)
}

fn collect_files_with_meta(dir: &Path, out: &mut Vec<(PathBuf, u64, SystemTime)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files_with_meta(&path, out);
        } else if let Ok(meta) = entry.metadata() {
            out.push((
                path,
                meta.len(),
                meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            ));
        }
    }
}

/// Removes `DG_HOME/diffs/<session>/` directories whose session no longer exists.
pub async fn gc_diffs(store: &Store) -> Result<usize> {
    let sessions: Vec<String> = store
        .read(|conn| {
            let mut stmt = conn
                .prepare("SELECT id FROM sessions")
                .map_err(|e| DgError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| DgError::Storage(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| DgError::Storage(e.to_string()))?);
            }
            Ok(out)
        })
        .await?;
    let active: HashSet<String> = sessions.into_iter().collect();
    let dir = store.dg_home().join("diffs");
    let mut removed = 0usize;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if !active.contains(&name) && std::fs::remove_dir_all(&path).is_ok() {
                    removed += 1;
                }
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_refs_collects_mcp_and_tables() {
        let conn = crate::open_in_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO secrets(id, ciphertext, created_at) VALUES('a', x'00', 0), ('b', x'00', 0), ('c', x'00', 0);
             INSERT INTO endpoints(id, name, protocol, base_url, created_at) VALUES('e1', 'ep', 'openai_chat', 'http://x', 0);
             INSERT INTO endpoint_keys(id, endpoint_id, label, secret_id) VALUES('k1', 'e1', 'k', 'a');
             INSERT INTO mcp_servers(id, name, scope, transport, config_json) VALUES('m1', 'srv', 'main', 'stdio', '{\"env\":{\"TOKEN\":\"secret:b\"}}');",
        )
        .unwrap();
        let refs = secret_refs(&conn).unwrap();
        assert!(refs.contains(&"a".to_owned()));
        assert!(refs.contains(&"b".to_owned()));
        assert!(!refs.contains(&"c".to_owned()));
    }
}
