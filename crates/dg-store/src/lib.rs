//! SQLite storage: single writer actor, read-only pool, migrations, snapshots, secrets (§4).
//!
//! Only this crate touches SQLite (§3.2).

mod gc;
mod migrate;
mod read;
mod repo;
mod repo_entities;
pub mod rows;
pub mod secrets;
mod writer;

use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dg_types::{DgError, Event, Result, SessionId};
use rusqlite::{Connection, params};
use zeroize::Zeroizing;

pub use gc::{
    GcReport, gc_diffs, gc_orphan_secrets, gc_outputs, gc_snapshot_blobs, gc_snapshots, secret_refs,
};
pub use migrate::{MIGRATIONS, configure_and_migrate, latest_version};
pub use read::ReadPool;
pub use repo::{CompactionCommit, NewMessage, NewRun};
pub use repo_entities::model_prices;
pub use rows::*;
pub use secrets::{DpapiSecretStore, SecretStore, platform_secret_store};
pub use writer::{Durability, WriterHandle};

struct StoreInner {
    writer: WriterHandle,
    reads: ReadPool,
    db_path: PathBuf,
    dg_home: PathBuf,
    secrets: Arc<dyn SecretStore>,
}

/// Handle to the storage layer. Cheap to clone.
#[derive(Clone)]
pub struct Store {
    inner: Arc<StoreInner>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("db_path", &self.inner.db_path)
            .field("dg_home", &self.inner.dg_home)
            .finish()
    }
}

impl Store {
    /// Opens (or creates) the database at `db_path` with data directory `dg_home`.
    ///
    /// `batch_ms` / `batch_ops` come from `store.batch_ms` / `store.batch_ops` (§28.13).
    pub fn open(db_path: &Path, dg_home: &Path, batch_ms: u64, batch_ops: usize) -> Result<Self> {
        std::fs::create_dir_all(dg_home)
            .map_err(|e| DgError::Storage(format!("create DG_HOME: {e}")))?;
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| DgError::Storage(format!("create db parent dir: {e}")))?;
        }
        let conn = Connection::open(db_path).map_err(|e| DgError::Storage(e.to_string()))?;
        configure_and_migrate(&conn, db_path, &dg_home.join("backups"))?;
        recover_after_crash(&conn)?;
        let reads = ReadPool::open_file(db_path, 2)?;
        let writer = WriterHandle::start(conn, batch_ms, batch_ops);
        Ok(Self {
            inner: Arc::new(StoreInner {
                writer,
                reads,
                db_path: db_path.to_path_buf(),
                dg_home: dg_home.to_path_buf(),
                secrets: platform_secret_store(),
            }),
        })
    }

    /// Opens an in-memory database (tests). Reads go through the writer actor.
    pub fn open_in_memory(dg_home: &Path, batch_ms: u64, batch_ops: usize) -> Result<Self> {
        std::fs::create_dir_all(dg_home)
            .map_err(|e| DgError::Storage(format!("create DG_HOME: {e}")))?;
        let conn = Connection::open_in_memory().map_err(|e| DgError::Storage(e.to_string()))?;
        configure_and_migrate(&conn, Path::new(":memory:"), &dg_home.join("backups"))?;
        recover_after_crash(&conn)?;
        let writer = WriterHandle::start(conn, batch_ms, batch_ops);
        Ok(Self {
            inner: Arc::new(StoreInner {
                writer,
                reads: ReadPool::Writer,
                db_path: PathBuf::from(":memory:"),
                dg_home: dg_home.to_path_buf(),
                secrets: platform_secret_store(),
            }),
        })
    }

    /// Opens with the default batching settings (50ms / 64 ops).
    pub fn open_default(db_path: &Path, dg_home: &Path) -> Result<Self> {
        Self::open(db_path, dg_home, 50, 64)
    }

    /// Data directory (`DG_HOME`).
    #[must_use]
    pub fn dg_home(&self) -> &Path {
        &self.inner.dg_home
    }

    /// Database file path.
    #[must_use]
    pub fn db_path(&self) -> &Path {
        &self.inner.db_path
    }

    /// Runs a write op with the given durability class.
    pub async fn write<R, F>(&self, durability: Durability, f: F) -> Result<R>
    where
        R: Send + 'static,
        F: FnOnce(&Connection) -> Result<R> + Send + 'static,
    {
        self.inner.writer.call(durability, f).await
    }

    /// Runs a read op against the read-only pool (or the writer for in-memory DBs).
    pub async fn read<R, F>(&self, f: F) -> Result<R>
    where
        R: Send + 'static,
        F: FnOnce(&Connection) -> Result<R> + Send + 'static,
    {
        if self.inner.reads.is_writer() {
            return self.inner.writer.call(Durability::Read, f).await;
        }
        self.inner
            .reads
            .with_conn(f)
            .unwrap_or_else(|| Err(DgError::Storage("read pool unavailable".to_owned())))
    }

    /// Flushes all pending batched writes (Immediate barrier, §4.7).
    pub async fn barrier(&self) -> Result<()> {
        self.inner
            .writer
            .call(Durability::Immediate, |_| Ok(()))
            .await
    }

    /// Runs `PRAGMA wal_checkpoint(TRUNCATE)` + `PRAGMA optimize` on the writer.
    ///
    /// Both pragmas must run outside a transaction, so this uses the `Read`
    /// durability class (no `BEGIN`) on the writer connection (§4.2, §27.5).
    pub async fn checkpoint_and_optimize(&self) -> Result<()> {
        self.inner
            .writer
            .call(Durability::Read, |conn| {
                conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA optimize;")
                    .map_err(|e| DgError::Storage(e.to_string()))
            })
            .await
    }

    /// Enqueues a persistent event without waiting (called inside the bus critical section).
    pub fn enqueue_event(&self, event: &Event) -> Result<()> {
        let payload = serde_json::to_string(&event.kind)
            .map_err(|e| DgError::Storage(format!("serialize event: {e}")))?;
        let kind = event.kind.kind_name().to_owned();
        let row = EventRow {
            seq: i64::try_from(event.seq).unwrap_or(i64::MAX),
            session_id: event.session_id.to_string(),
            run_id: event.run_id.as_ref().map(ToString::to_string),
            turn_id: event.turn_id.as_ref().map(ToString::to_string),
            ts: event.ts,
            kind,
            payload_json: payload,
        };
        self.inner.writer.enqueue(Box::new(move |conn| {
            insert_event_row(conn, &row)?;
            Ok(Box::new(()) as Box<dyn Any + Send>)
        }))
    }

    /// Highest persisted event sequence (0 when empty).
    pub async fn max_event_seq(&self) -> Result<u64> {
        self.read(|conn| {
            let max: i64 = conn
                .query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| r.get(0))
                .map_err(|e| DgError::Storage(e.to_string()))?;
            Ok(u64::try_from(max).unwrap_or(0))
        })
        .await
    }

    /// Ids of every session, in order (used when configuration changes on disk).
    pub async fn list_all_session_ids(&self) -> Result<Vec<SessionId>> {
        self.read(|conn| {
            let mut stmt = conn
                .prepare("SELECT id FROM sessions ORDER BY id")
                .map_err(|e| DgError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| DgError::Storage(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(SessionId::new(
                    r.map_err(|e| DgError::Storage(e.to_string()))?,
                ));
            }
            Ok(out)
        })
        .await
    }

    // ------------------------------------------------------------------
    // Snapshot blobs (content-addressed, §4.1, §8.3)
    // ------------------------------------------------------------------

    /// Path of a snapshot blob under `DG_HOME/snapshots/<sha[0..2]>/<sha>`.
    #[must_use]
    pub fn snapshot_blob_path(&self, sha: &str) -> PathBuf {
        let prefix = sha.get(0..2).unwrap_or("00");
        self.inner.dg_home.join("snapshots").join(prefix).join(sha)
    }

    /// Writes bytes to the content-addressed blob store with fsync + atomic rename.
    /// Returns the blake3 hex digest.
    pub fn write_snapshot_blob(&self, bytes: &[u8]) -> Result<String> {
        let sha = blake3::hash(bytes).to_hex().to_string();
        let path = self.snapshot_blob_path(&sha);
        if path.exists() {
            return Ok(sha);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| DgError::Storage(format!("create snapshot dir: {e}")))?;
        }
        let tmp = path.with_extension(format!("tmp-{}", dg_types::new_short_id()));
        {
            use std::io::Write;
            let mut file = std::fs::File::create(&tmp)
                .map_err(|e| DgError::Storage(format!("create snapshot temp: {e}")))?;
            file.write_all(bytes)
                .map_err(|e| DgError::Storage(format!("write snapshot temp: {e}")))?;
            file.sync_all()
                .map_err(|e| DgError::Storage(format!("flush snapshot temp: {e}")))?;
        }
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            DgError::Storage(format!("rename snapshot blob: {e}"))
        })?;
        Ok(sha)
    }

    /// Reads a snapshot blob by digest.
    pub fn read_snapshot_blob(&self, sha: &str) -> Result<Vec<u8>> {
        std::fs::read(self.snapshot_blob_path(sha))
            .map_err(|e| DgError::Storage(format!("read snapshot blob {sha}: {e}")))
    }

    /// True when a blob exists on disk.
    #[must_use]
    pub fn snapshot_blob_exists(&self, sha: &str) -> bool {
        self.snapshot_blob_path(sha).exists()
    }

    // ------------------------------------------------------------------
    // Secrets (§4.3)
    // ------------------------------------------------------------------

    /// Encrypts and stores a secret (Immediate).
    pub async fn put_secret(
        &self,
        id: impl Into<String>,
        plaintext: impl Into<String>,
    ) -> Result<()> {
        let id = id.into();
        let plaintext = Zeroizing::new(plaintext.into());
        let store = Arc::clone(&self.inner.secrets);
        self.write(Durability::Immediate, move |conn| {
            store.put(conn, &id, &plaintext)
        })
        .await
    }

    /// Decrypts a secret into zeroizing memory.
    pub async fn get_secret(&self, id: impl Into<String>) -> Result<Zeroizing<String>> {
        let id = id.into();
        let store = Arc::clone(&self.inner.secrets);
        self.read(move |conn| store.get(conn, &id)).await
    }

    /// Deletes a secret.
    pub async fn delete_secret(&self, id: impl Into<String>) -> Result<()> {
        let id = id.into();
        let store = Arc::clone(&self.inner.secrets);
        self.write(Durability::Immediate, move |conn| store.delete(conn, &id))
            .await
    }

    /// Lists secret ids (never ciphertext).
    pub async fn list_secret_ids(&self) -> Result<Vec<String>> {
        self.read(|conn| {
            let mut stmt = conn
                .prepare("SELECT id FROM secrets ORDER BY id")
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
        .await
    }

    // ------------------------------------------------------------------
    // Session / project deletion and file cleanup (§4.6, §16.4)
    // ------------------------------------------------------------------

    /// Deletes a session and cleans up its dependent files after commit.
    pub async fn delete_session(&self, session_id: &SessionId) -> Result<CleanupReport> {
        let session_id = session_id.clone();
        let dg_home = self.inner.dg_home.clone();
        let info = self
            .write(Durability::Immediate, move |conn| {
                let project_path: Option<String> = conn
                    .query_row(
                        "SELECT p.path FROM sessions s JOIN projects p ON p.id = s.project_id WHERE s.id = ?1",
                        params![session_id.as_str()],
                        |r| r.get(0),
                    )
                    .ok();
                let log_paths = collect_strings(
                    conn,
                    "SELECT log_path FROM shells WHERE session_id = ?1 AND log_path IS NOT NULL",
                    session_id.as_str(),
                )?;
                let image_paths = collect_images(conn, session_id.as_str())?;
                conn.execute(
                    "DELETE FROM sessions WHERE id = ?1",
                    params![session_id.as_str()],
                )
                .map_err(|e| DgError::Storage(e.to_string()))?;
                Ok(DeleteInfo {
                    project_path,
                    session_ids: vec![session_id.to_string()],
                    log_paths,
                    image_paths,
                })
            })
            .await?;

        let mut report = CleanupReport::default();
        if let Some(root) = info.project_path {
            let root = PathBuf::from(root);
            for sid in &info.session_ids {
                for sub in ["outputs", "reports"] {
                    remove_dir_if_exists(
                        &root.join(".DigitalGhost").join(sub).join(sid),
                        &mut report,
                    );
                }
                remove_dir_if_exists(&dg_home.join("diffs").join(sid), &mut report);
            }
        }
        for log in &info.log_paths {
            remove_file_if_exists(Path::new(log), &mut report);
        }
        let images_root = dg_home.join("images");
        for (path, source) in &info.image_paths {
            // Safety rule (§12.2): never delete `local` originals or files outside DG_HOME/images.
            if source == "local" || path.is_empty() {
                continue;
            }
            let p = PathBuf::from(path);
            if path_is_under(&p, &images_root) {
                remove_file_if_exists(&p, &mut report);
            }
        }
        report.orphan_snapshots = gc_snapshot_blobs(self)?;
        self.record_orphans(&report.failed_paths).await?;
        Ok(report)
    }

    /// Deletes a project, its sessions, and trusted files; project files are never touched.
    pub async fn delete_project(&self, project_id: &dg_types::ProjectId) -> Result<CleanupReport> {
        let project_id = project_id.clone();
        let dg_home = self.inner.dg_home.clone();
        let info = self
            .write(Durability::Immediate, move |conn| {
                let project_path: Option<String> = conn
                    .query_row(
                        "SELECT path FROM projects WHERE id = ?1",
                        params![project_id.as_str()],
                        |r| r.get(0),
                    )
                    .ok();
                let session_ids = collect_strings(
                    conn,
                    "SELECT id FROM sessions WHERE project_id = ?1",
                    project_id.as_str(),
                )?;
                let mut log_paths = Vec::new();
                let mut image_paths = Vec::new();
                for sid in &session_ids {
                    log_paths.extend(collect_strings(
                        conn,
                        "SELECT log_path FROM shells WHERE session_id = ?1 AND log_path IS NOT NULL",
                        sid,
                    )?);
                    image_paths.extend(collect_images(conn, sid)?);
                }
                conn.execute(
                    "DELETE FROM projects WHERE id = ?1",
                    params![project_id.as_str()],
                )
                .map_err(|e| DgError::Storage(e.to_string()))?;
                Ok(DeleteInfo {
                    project_path,
                    session_ids,
                    log_paths,
                    image_paths,
                })
            })
            .await?;

        let mut report = CleanupReport::default();
        if let Some(root) = info.project_path {
            let root = PathBuf::from(root);
            for sid in &info.session_ids {
                for sub in ["outputs", "reports"] {
                    remove_dir_if_exists(
                        &root.join(".DigitalGhost").join(sub).join(sid),
                        &mut report,
                    );
                }
                remove_dir_if_exists(&dg_home.join("diffs").join(sid), &mut report);
            }
        }
        for log in &info.log_paths {
            remove_file_if_exists(Path::new(log), &mut report);
        }
        let images_root = dg_home.join("images");
        for (path, source) in &info.image_paths {
            if source == "local" || path.is_empty() {
                continue;
            }
            let p = PathBuf::from(path);
            if path_is_under(&p, &images_root) {
                remove_file_if_exists(&p, &mut report);
            }
        }
        report.orphan_snapshots = gc_snapshot_blobs(self)?;
        self.record_orphans(&report.failed_paths).await?;
        Ok(report)
    }

    async fn record_orphans(&self, failed: &[String]) -> Result<()> {
        if failed.is_empty() {
            return Ok(());
        }
        let failed = failed.to_vec();
        self.write(Durability::Immediate, move |conn| {
            for path in &failed {
                conn.execute(
                    "INSERT INTO kv_state(ns, key, value_json) VALUES('orphans', ?1, ?2)
                     ON CONFLICT(ns, key) DO UPDATE SET value_json = excluded.value_json",
                    params![path, "{\"retry\":true}"],
                )
                .map_err(|e| DgError::Storage(e.to_string()))?;
            }
            Ok(())
        })
        .await
    }
}

struct DeleteInfo {
    project_path: Option<String>,
    session_ids: Vec<String>,
    log_paths: Vec<String>,
    image_paths: Vec<(String, String)>,
}

fn collect_images(conn: &Connection, session_id: &str) -> Result<Vec<(String, String)>> {
    let mut stmt = conn
        .prepare("SELECT COALESCE(path,''), source FROM images WHERE session_id = ?1")
        .map_err(|e| DgError::Storage(e.to_string()))?;
    let rows = stmt
        .query_map(params![session_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| DgError::Storage(e.to_string()))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| DgError::Storage(e.to_string()))?);
    }
    Ok(out)
}

fn remove_file_if_exists(path: &Path, report: &mut CleanupReport) {
    if !path.exists() {
        return;
    }
    match std::fs::remove_file(path) {
        Ok(()) => report
            .removed_paths
            .push(path.to_string_lossy().into_owned()),
        Err(_) => report
            .failed_paths
            .push(path.to_string_lossy().into_owned()),
    }
}

fn remove_dir_if_exists(path: &Path, report: &mut CleanupReport) {
    if !path.exists() {
        return;
    }
    match std::fs::remove_dir_all(path) {
        Ok(()) => report
            .removed_paths
            .push(path.to_string_lossy().into_owned()),
        Err(_) => report
            .failed_paths
            .push(path.to_string_lossy().into_owned()),
    }
}

fn path_is_under(path: &Path, root: &Path) -> bool {
    let (Ok(p), Ok(r)) = (path.canonicalize(), root.canonicalize()) else {
        return false;
    };
    p.starts_with(r)
}

fn collect_strings(conn: &Connection, sql: &str, arg: &str) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| DgError::Storage(e.to_string()))?;
    let rows = stmt
        .query_map(params![arg], |r| r.get::<_, String>(0))
        .map_err(|e| DgError::Storage(e.to_string()))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| DgError::Storage(e.to_string()))?);
    }
    Ok(out)
}

/// Startup crash recovery (§4.7): stale running rows become terminal/lost.
fn recover_after_crash(conn: &Connection) -> Result<()> {
    let now = dg_types::now_ms();
    conn.execute_batch("BEGIN IMMEDIATE;")
        .map_err(|e| DgError::Storage(e.to_string()))?;
    let result = (|| -> Result<()> {
        conn.execute(
            "UPDATE turns SET status = 'cancelled', ended_at = ?1 WHERE status = 'running'",
            params![now],
        )
        .map_err(|e| DgError::Storage(e.to_string()))?;
        conn.execute(
            "UPDATE agent_runs SET status = 'failed', ended_at = ?1,
                    summary = COALESCE(summary, 'app_exit')
             WHERE kind = 'sub' AND status = 'running'",
            params![now],
        )
        .map_err(|e| DgError::Storage(e.to_string()))?;
        conn.execute(
            "UPDATE agent_runs SET status = 'idle' WHERE kind = 'main' AND status != 'idle'",
            [],
        )
        .map_err(|e| DgError::Storage(e.to_string()))?;
        conn.execute(
            "UPDATE shells SET status = 'lost', ended_at = ?1 WHERE status = 'running'",
            params![now],
        )
        .map_err(|e| DgError::Storage(e.to_string()))?;
        Ok(())
    })();
    match result {
        Ok(()) => conn
            .execute_batch("COMMIT;")
            .map_err(|e| DgError::Storage(e.to_string())),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(e)
        }
    }
}

/// Opens (or creates) a SQLite database with WAL, foreign keys, and forward migrations.
pub fn open_db(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path).map_err(|e| DgError::Storage(e.to_string()))?;
    let backup_dir = path
        .parent()
        .map(|p| p.join("backups"))
        .unwrap_or_else(|| PathBuf::from("backups"));
    configure_and_migrate(&conn, path, &backup_dir)?;
    Ok(conn)
}

/// Opens an in-memory SQLite database and runs migrations (for tests).
pub fn open_in_memory() -> Result<Connection> {
    let conn = Connection::open_in_memory().map_err(|e| DgError::Storage(e.to_string()))?;
    configure_and_migrate(&conn, Path::new(":memory:"), Path::new("backups"))?;
    Ok(conn)
}

/// Raw event row for insertion.
pub(crate) struct EventRow {
    pub seq: i64,
    pub session_id: String,
    pub run_id: Option<String>,
    pub turn_id: Option<String>,
    pub ts: i64,
    pub kind: String,
    pub payload_json: String,
}

pub(crate) fn insert_event_row(conn: &Connection, row: &EventRow) -> Result<()> {
    conn.execute(
        "INSERT INTO events(seq, session_id, run_id, turn_id, ts, kind, payload_json)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            row.seq,
            row.session_id,
            row.run_id,
            row.turn_id,
            row.ts,
            row.kind,
            row.payload_json
        ],
    )
    .map_err(|e| DgError::Storage(format!("insert event {}: {e}", row.seq)))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_creates_all_tables() {
        let conn = open_in_memory().expect("open in-memory db");
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, latest_version());

        for table in [
            "projects",
            "sessions",
            "agent_runs",
            "turns",
            "messages",
            "events",
            "compactions",
            "endpoints",
            "secrets",
            "endpoint_keys",
            "models",
            "chains",
            "web_keys",
            "usage",
            "file_states",
            "snapshots",
            "images",
            "shells",
            "permission_rules",
            "permission_log",
            "trusted_files",
            "tg_commands",
            "skills",
            "skill_assignments",
            "mcp_servers",
            "memories",
            "review_items",
            "kv_state",
        ] {
            let count: i64 = conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    params![table],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "missing table {table}");
        }
    }

    #[test]
    fn newer_database_version_is_rejected() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA user_version = 999;").unwrap();
        let err = configure_and_migrate(&conn, Path::new(":memory:"), Path::new("backups"))
            .expect_err("newer db must be rejected");
        assert!(err.to_string().contains("newer version"));
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_roundtrip_in_db() {
        let conn = open_in_memory().unwrap();
        let store = DpapiSecretStore;
        let secret = "sk-test-roundtrip-value";
        store.put(&conn, "sec_test", secret).unwrap();
        let got = store.get(&conn, "sec_test").unwrap();
        assert_eq!(got.as_str(), secret);
        store.delete(&conn, "sec_test").unwrap();
        assert!(store.get(&conn, "sec_test").is_err());
    }
}
