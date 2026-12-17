//! Forward-only migrations with pre-migration backups (§4.2).

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use dg_types::{DgError, Result};
use rusqlite::Connection;

/// Embedded migrations in order. Index + 1 is the resulting `user_version`.
pub const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_init.sql"),
    include_str!("../migrations/0002_snapshot_after.sql"),
];

/// Latest schema version supported by this binary.
pub fn latest_version() -> i64 {
    i64::try_from(MIGRATIONS.len()).unwrap_or(i64::MAX)
}

/// Configures connection pragmas (§4.2) and applies migrations.
pub fn configure_and_migrate(conn: &Connection, db_path: &Path, backup_dir: &Path) -> Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA foreign_keys=ON;
         PRAGMA busy_timeout=5000;",
    )
    .map_err(|e| DgError::Storage(format!("configure pragmas: {e}")))?;

    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|e| DgError::Storage(e.to_string()))?;
    let latest = latest_version();

    if version > latest {
        return Err(DgError::Storage(format!(
            "database belongs to a newer version of the application (db user_version={version}, supported={latest})"
        )));
    }
    if version == latest {
        return Ok(());
    }

    if version > 0 {
        backup_database(conn, db_path, backup_dir, version)?;
    }

    for (idx, sql) in MIGRATIONS.iter().enumerate() {
        let target = i64::try_from(idx + 1).unwrap_or(i64::MAX);
        if target <= version {
            continue;
        }
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| DgError::Storage(format!("begin migration {target}: {e}")))?;
        let result = conn
            .execute_batch(sql)
            .map_err(|e| DgError::Storage(e.to_string()))
            .and_then(|()| {
                conn.execute_batch(&format!("PRAGMA user_version = {target};"))
                    .map_err(|e| DgError::Storage(e.to_string()))
            });
        match result {
            Ok(()) => {
                conn.execute_batch("COMMIT;")
                    .map_err(|e| DgError::Storage(format!("commit migration {target}: {e}")))?;
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK;");
                return Err(e);
            }
        }
    }
    Ok(())
}

fn backup_database(
    conn: &Connection,
    db_path: &Path,
    backup_dir: &Path,
    version: i64,
) -> Result<()> {
    if db_path.as_os_str().is_empty() || db_path.to_string_lossy() == ":memory:" {
        return Ok(());
    }
    std::fs::create_dir_all(backup_dir)
        .map_err(|e| DgError::Storage(format!("create backups dir: {e}")))?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let target: PathBuf = backup_dir.join(format!("dg-v{version}-{ts}.db"));
    // VACUUM INTO produces a consistent copy of a live WAL database.
    let target_sql = target.to_string_lossy().replace('\'', "''");
    conn.execute_batch(&format!("VACUUM INTO '{target_sql}';"))
        .map_err(|e| DgError::Storage(format!("backup database: {e}")))?;
    prune_backups(backup_dir, 5);
    Ok(())
}

fn prune_backups(backup_dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(backup_dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "db"))
        .collect();
    files.sort();
    while files.len() > keep {
        let oldest = files.remove(0);
        let _ = std::fs::remove_file(oldest);
    }
}
