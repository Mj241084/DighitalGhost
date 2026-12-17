//! §21 #8 — schema v2 and session/project deletion (§4.4, §4.6, §16.4).

use std::path::PathBuf;

use dg_store::{
    CompactionCommit, FileStateRow, NewMessage, NewRun, NewUsageRow, RunKind, ShellRow,
    SnapshotRow, Store, TrustedFile,
};
use dg_types::{Mode, RawUsage, RunId, ShellId, TurnId};
use rusqlite::params;

const EXPECTED_TABLES: &[&str] = &[
    "agent_runs",
    "chains",
    "compactions",
    "endpoint_keys",
    "endpoints",
    "events",
    "file_states",
    "images",
    "kv_state",
    "mcp_servers",
    "memories",
    "messages",
    "models",
    "permission_log",
    "permission_rules",
    "projects",
    "review_items",
    "secrets",
    "sessions",
    "shells",
    "skill_assignments",
    "skills",
    "snapshots",
    "tg_commands",
    "turns",
    "usage",
    "web_keys",
];

async fn scalar(store: &Store, sql: &str, arg: String) -> i64 {
    let sql = sql.to_owned();
    store
        .read(move |conn| {
            conn.query_row(&sql, params![arg], |r| r.get::<_, i64>(0))
                .map_err(|e| dg_types::DgError::Storage(e.to_string()))
        })
        .await
        .expect("count")
}

#[tokio::test]
async fn schema_v2_has_every_table_index_and_new_column() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let store = Store::open(&tmp.path().join("dg.db"), tmp.path(), 5, 16).expect("open");

    let tables = store
        .read(|conn| {
            let mut stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
                .map_err(|e| dg_types::DgError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| dg_types::DgError::Storage(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| dg_types::DgError::Storage(e.to_string()))?);
            }
            Ok(out)
        })
        .await
        .expect("tables");
    for t in EXPECTED_TABLES {
        assert!(
            tables.iter().any(|x| x == t),
            "missing table {t}: {tables:?}"
        );
    }

    // Both partial unique indexes over `skills` exist and really are partial.
    let indexes = store
        .read(|conn| {
            let mut stmt = conn
                .prepare("SELECT name, COALESCE(sql, '') FROM sqlite_master WHERE type = 'index'")
                .map_err(|e| dg_types::DgError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| dg_types::DgError::Storage(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| dg_types::DgError::Storage(e.to_string()))?);
            }
            Ok(out)
        })
        .await
        .expect("indexes");
    for name in ["skills_global_name", "skills_project_name"] {
        let sql = indexes
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, s)| s.clone())
            .unwrap_or_else(|| panic!("missing index {name}: {indexes:?}"));
        assert!(sql.contains("WHERE"), "index {name} is not partial: {sql}");
    }

    // Migration 2 added the produced-hash columns (§8.3).
    let columns = store
        .read(|conn| {
            let mut stmt = conn
                .prepare("PRAGMA table_info(snapshots)")
                .map_err(|e| dg_types::DgError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .map_err(|e| dg_types::DgError::Storage(e.to_string()))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| dg_types::DgError::Storage(e.to_string()))?);
            }
            Ok(out)
        })
        .await
        .expect("columns");
    for c in ["after_sha256", "after_set"] {
        assert!(
            columns.iter().any(|x| x == c),
            "missing column {c}: {columns:?}"
        );
    }
}

#[tokio::test]
async fn deleting_a_session_removes_every_dependent_row_and_file() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let root = tmp.path().join("proj");
    let dg_home = tmp.path().join("dg");
    std::fs::create_dir_all(&root).expect("project dir");
    std::fs::create_dir_all(&dg_home).expect("dg home");
    // Project files must survive every deletion.
    std::fs::write(root.join("keep.txt"), "project file\n").expect("project file");

    let store = Store::open(&dg_home.join("dg.db"), &dg_home, 5, 16).expect("open");
    let project = store
        .upsert_project(
            "p".to_owned(),
            root.display().to_string(),
            dg_permissions_key(&root),
        )
        .await
        .expect("project");
    store
        .upsert_trusted_file(TrustedFile {
            project_id: project.id.clone(),
            rel_path: "AGENTS.md".to_owned(),
            kind: "agents_md".to_owned(),
            content_hash: "hash".to_owned(),
            decision: "trusted".to_owned(),
            decided_at: dg_types::now_ms(),
        })
        .await
        .expect("trusted file");

    let s1 = store
        .create_session(&project.id, None, Mode::Safe, None, None)
        .await
        .expect("session 1");
    let s2 = store
        .create_session(&project.id, None, Mode::Safe, None, None)
        .await
        .expect("session 2");
    let main = store
        .get_main_run(&s1.id)
        .await
        .expect("main query")
        .expect("main run");

    // Depth-1 and depth-2 sub runs, chained through `parent_run_id`.
    let depth1 = RunId::new("run_depth1");
    let depth2 = RunId::new("run_depth2");
    for (id, parent) in [(&depth1, &main.id), (&depth2, &depth1)] {
        store
            .create_run(NewRun {
                id: id.clone(),
                short_id: None,
                session_id: s1.id.clone(),
                parent_run_id: Some(parent.clone()),
                profile: "general".to_owned(),
                kind: RunKind::Sub,
                mode: Some("background".to_owned()),
                task: None,
                status: "running".to_owned(),
            })
            .await
            .expect("sub run");
    }

    let turn = TurnId::new("turn_1");
    store
        .create_turn(&turn, &s1.id, &main.id, 0)
        .await
        .expect("turn");
    for seq in [1i64, 2] {
        store
            .append_message(NewMessage {
                session_id: s1.id.clone(),
                run_id: main.id.clone(),
                turn_id: turn.clone(),
                seq,
                role: "user".to_owned(),
                blocks_json: "[]".to_owned(),
                state: "complete".to_owned(),
                model_id: None,
            })
            .await
            .expect("message");
    }
    store
        .upsert_file_state(FileStateRow {
            run_id: main.id.clone(),
            path: "path-key".to_owned(),
            hash: "hash".to_owned(),
            mtime_ns: 0,
            size: 7,
            ranges: vec![(1, 1)],
            total_lines: 1,
            complete: true,
            origin: "write".to_owned(),
            updated_at: dg_types::now_ms(),
        })
        .await
        .expect("file state");
    store
        .commit_compaction(CompactionCommit {
            id: "cmp_1".to_owned(),
            session_id: s1.id.clone(),
            run_id: main.id.clone(),
            turn_id: turn.clone(),
            ts: dg_types::now_ms(),
            from_msg_seq: 1,
            to_msg_seq: 1,
            summary_seq: 3,
            summary_blocks_json: "[{\"type\":\"text\",\"kind\":\"summary\",\"text\":\"s\"}]"
                .to_owned(),
            tokens_before: 10,
            tokens_after: 2,
            model_id: None,
            mark_incomplete_paths: vec![],
        })
        .await
        .expect("compaction");
    store
        .insert_snapshot(SnapshotRow {
            id: "snap_1".to_owned(),
            session_id: s1.id.clone(),
            turn_id: turn.clone(),
            path: "path-key".to_owned(),
            path_display: root.join("keep.txt").display().to_string(),
            existed: true,
            blob_sha256: None,
            created_at: dg_types::now_ms(),
            after_sha256: None,
            after_set: false,
        })
        .await
        .expect("snapshot");

    // A shell with a log file on disk, plus the session's own artefact directories.
    let log = dg_home.join("logs").join("shell_1.log");
    std::fs::create_dir_all(log.parent().expect("log parent")).expect("logs dir");
    std::fs::write(&log, "shell output\n").expect("log file");
    store
        .insert_shell(ShellRow {
            id: ShellId::new("sh_1"),
            session_id: s1.id.clone(),
            run_id: Some(main.id.clone()),
            kind: "background".to_owned(),
            command: Some("x".to_owned()),
            cwd: None,
            flavor: None,
            status: "exited".to_owned(),
            exit_code: Some(0),
            pid: None,
            log_path: Some(log.display().to_string()),
            started_at: Some(dg_types::now_ms()),
            ended_at: Some(dg_types::now_ms()),
        })
        .await
        .expect("shell");

    for sub in ["outputs", "reports"] {
        let dir = root.join(".DigitalGhost").join(sub).join(s1.id.as_str());
        std::fs::create_dir_all(&dir).expect("artefact dir");
        std::fs::write(dir.join("a.txt"), "x").expect("artefact");
    }
    let diffs = dg_home.join("diffs").join(s1.id.as_str());
    std::fs::create_dir_all(&diffs).expect("diffs dir");
    std::fs::write(diffs.join("a.diff"), "diff").expect("diff file");

    // Two registered images: a downloaded one (deletable) and a `local` one (§12.2).
    let images = dg_home.join("images");
    std::fs::create_dir_all(&images).expect("images dir");
    let web_png = images.join("web.png");
    let local_png = images.join("local.png");
    std::fs::write(&web_png, "web").expect("web image");
    std::fs::write(&local_png, "local").expect("local image");
    let (web, local, dg_home_for_sql) = (web_png.clone(), local_png.clone(), dg_home.clone());
    let (sid, mid) = (s1.id.clone(), main.id.clone());
    store
        .write(dg_store::Durability::Immediate, move |conn| {
            for (id, source, path) in [
                ("img_web", "web", web.display().to_string()),
                ("img_local", "local", local.display().to_string()),
            ] {
                conn.execute(
                    "INSERT INTO images(id, session_id, source, path, created_at) VALUES(?1, ?2, ?3, ?4, ?5)",
                    params![id, sid.as_str(), source, path, dg_types::now_ms()],
                )
                .map_err(|e| dg_types::DgError::Storage(e.to_string()))?;
            }
            let _ = dg_home_for_sql;
            let _ = &mid;
            Ok(())
        })
        .await
        .expect("images");

    // Usage rows belong to the session but must survive its deletion (§7.5 keeps the ledger).
    store
        .insert_usage(NewUsageRow {
            session_id: s1.id.to_string(),
            run_id: main.id.to_string(),
            profile: "main".to_owned(),
            ts: dg_types::now_ms(),
            endpoint_id: None,
            model_id: None,
            key_id: None,
            usage: RawUsage::default(),
            cost_usd: Some(0.5),
            latency_ms: Some(1),
            ok: true,
            error_class: None,
            attempt: 1,
            estimated: false,
        })
        .await
        .expect("usage");
    store.barrier().await.expect("barrier");

    let report = store.delete_session(&s1.id).await.expect("delete session");
    assert!(
        report.orphan_snapshots.is_empty(),
        "{:?}",
        report.orphan_snapshots
    );

    for (table, column) in [
        ("messages", "session_id"),
        ("turns", "session_id"),
        ("snapshots", "session_id"),
        ("shells", "session_id"),
        ("images", "session_id"),
        ("agent_runs", "session_id"),
    ] {
        let n = scalar(
            &store,
            &format!("SELECT COUNT(*) FROM {table} WHERE {column} = ?1"),
            s1.id.to_string(),
        )
        .await;
        assert_eq!(n, 0, "{table} still has rows of the deleted session");
    }
    // `file_states` and `compactions` hang off the run, not the session.
    for table in ["file_states", "compactions"] {
        let n = scalar(
            &store,
            &format!("SELECT COUNT(*) FROM {table} WHERE run_id = ?1"),
            main.id.to_string(),
        )
        .await;
        assert_eq!(n, 0, "{table} still has rows of the deleted session");
    }

    assert_eq!(
        scalar(
            &store,
            "SELECT COUNT(*) FROM usage WHERE session_id = ?1",
            s1.id.to_string()
        )
        .await,
        1,
        "the usage ledger must survive a session deletion"
    );
    assert_eq!(
        scalar(
            &store,
            "SELECT COUNT(*) FROM sessions WHERE id = ?1",
            s1.id.to_string()
        )
        .await,
        0
    );
    assert_eq!(
        scalar(
            &store,
            "SELECT COUNT(*) FROM sessions WHERE id = ?1",
            s2.id.to_string()
        )
        .await,
        1
    );

    assert!(
        !log.exists(),
        "the shell log of the session must be removed"
    );
    assert!(
        !root
            .join(".DigitalGhost")
            .join("outputs")
            .join(s1.id.as_str())
            .exists()
    );
    assert!(
        !root
            .join(".DigitalGhost")
            .join("reports")
            .join(s1.id.as_str())
            .exists()
    );
    assert!(!diffs.exists(), "DG_HOME/diffs/<session> must be removed");
    assert!(!web_png.exists(), "a downloaded image must be removed");
    assert!(
        local_png.exists(),
        "a `local` original must never be deleted"
    );
    assert!(
        root.join("keep.txt").exists(),
        "project files are untouched"
    );

    // Deleting the project removes it and its trusted files, and nothing else on disk.
    let report = store
        .delete_project(&project.id)
        .await
        .expect("delete project");
    assert!(report.failed_paths.is_empty(), "{:?}", report.failed_paths);
    assert_eq!(
        scalar(
            &store,
            "SELECT COUNT(*) FROM projects WHERE id = ?1",
            project.id.to_string()
        )
        .await,
        0
    );
    assert_eq!(
        scalar(
            &store,
            "SELECT COUNT(*) FROM sessions WHERE project_id = ?1",
            project.id.to_string()
        )
        .await,
        0
    );
    assert_eq!(
        scalar(
            &store,
            "SELECT COUNT(*) FROM trusted_files WHERE project_id = ?1",
            project.id.to_string()
        )
        .await,
        0
    );
    assert!(root.join("keep.txt").exists());
    assert!(local_png.exists());
    assert_eq!(
        scalar(
            &store,
            "SELECT COUNT(*) FROM usage WHERE session_id = ?1",
            s1.id.to_string()
        )
        .await,
        1
    );
}

/// Path key of a directory (`dg_permissions` is not a dependency of `dg-store`).
fn dg_permissions_key(path: &std::path::Path) -> String {
    let full: PathBuf = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    full.to_string_lossy().to_lowercase()
}
