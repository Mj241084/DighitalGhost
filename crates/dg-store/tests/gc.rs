//! §21 #17 — garbage collection: outputs/reports TTL & size cap, diffs, orphan secrets and
//! unreferenced snapshot blobs (§4.6).

use std::collections::HashSet;
use std::fs::File;
use std::path::Path;
use std::time::{Duration, SystemTime};

use dg_store::{
    SnapshotRow, Store, gc_diffs, gc_orphan_secrets, gc_outputs, gc_snapshot_blobs, secret_refs,
};
use dg_types::Mode;

fn touch(path: &Path, bytes: usize, modified: SystemTime) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    std::fs::write(path, vec![b'x'; bytes]).expect("write file");
    File::options()
        .write(true)
        .open(path)
        .expect("open for mtime")
        .set_modified(modified)
        .expect("set mtime");
}

fn days_ago(d: u64) -> SystemTime {
    SystemTime::now() - Duration::from_secs(d * 86_400)
}

#[test]
fn gc_outputs_honours_the_ttl_and_then_the_size_cap() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let root = tmp.path().join("proj");
    let old = root
        .join(".DigitalGhost")
        .join("outputs")
        .join("s1")
        .join("old.txt");
    let fresh = root
        .join(".DigitalGhost")
        .join("reports")
        .join("s1")
        .join("new.txt");
    touch(&old, 32, days_ago(20));
    touch(&fresh, 32, SystemTime::now());

    let report = gc_outputs(&root, 14, 64).expect("gc");
    assert!(!old.exists(), "a file older than the TTL must be removed");
    assert!(fresh.exists(), "a fresh file must stay");
    assert_eq!(report.removed_files, 1);
    assert_eq!(report.removed_bytes, 32);

    // Size cap: with two 1 MiB artefacts and a 1 MiB cap the older one goes first.
    let tmp = tempfile::tempdir().expect("temp dir");
    let root = tmp.path().join("proj");
    let older = root
        .join(".DigitalGhost")
        .join("outputs")
        .join("s1")
        .join("older.bin");
    let newer = root
        .join(".DigitalGhost")
        .join("reports")
        .join("s1")
        .join("newer.bin");
    touch(&older, 1024 * 1024, days_ago(2));
    touch(&newer, 1024 * 1024, days_ago(1));

    let report = gc_outputs(&root, 14, 1).expect("gc");
    assert!(!older.exists(), "the oldest artefact must be dropped first");
    assert!(newer.exists(), "the cap is reached after one removal");
    assert_eq!(report.removed_files, 1);

    // `retention_days = 0` means "keep forever": an ancient artefact stays.
    let tmp = tempfile::tempdir().expect("temp dir");
    let root = tmp.path().join("proj");
    let ancient = root
        .join(".DigitalGhost")
        .join("outputs")
        .join("s1")
        .join("ancient.txt");
    touch(&ancient, 4096, days_ago(400));
    let report = gc_outputs(&root, 0, 64).expect("gc");
    assert_eq!(report.removed_files, 0, "{report:?}");
    assert!(
        ancient.exists(),
        "retention_days = 0 must keep every artefact"
    );
}

#[tokio::test]
async fn gc_diffs_removes_directory_of_deleted_sessions_only() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let dg_home = tmp.path().join("dg");
    let store = Store::open(&dg_home.join("dg.db"), &dg_home, 5, 16).expect("open");
    let project = store
        .upsert_project(
            "p".to_owned(),
            tmp.path().display().to_string(),
            "key".to_owned(),
        )
        .await
        .expect("project");
    let live = store
        .create_session(&project.id, None, Mode::Safe, None, None)
        .await
        .expect("session");

    let live_dir = dg_home.join("diffs").join(live.id.as_str());
    let dead_dir = dg_home.join("diffs").join("01DEADSESSION00000000000000");
    std::fs::create_dir_all(&live_dir).expect("live dir");
    std::fs::create_dir_all(&dead_dir).expect("dead dir");
    std::fs::write(live_dir.join("a.diff"), "d").expect("live diff");
    std::fs::write(dead_dir.join("b.diff"), "d").expect("dead diff");

    assert_eq!(gc_diffs(&store).await.expect("gc diffs"), 1);
    assert!(live_dir.exists(), "a live session's diffs must stay");
    assert!(!dead_dir.exists(), "a deleted session's diffs must go");
}

#[tokio::test]
async fn gc_orphan_secrets_keeps_every_referenced_secret() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let store = Store::open(&tmp.path().join("dg.db"), tmp.path(), 5, 16).expect("open");
    store
        .write(dg_store::Durability::Immediate, |conn| {
            conn.execute_batch(
                "INSERT INTO secrets(id, ciphertext, created_at) VALUES('a', x'00', 0), ('b', x'00', 0), ('c', x'00', 0);
                 INSERT INTO endpoints(id, name, protocol, base_url, created_at)
                   VALUES('e1', 'ep', 'openai_chat', 'http://x', 0);
                 INSERT INTO endpoint_keys(id, endpoint_id, label, secret_id) VALUES('k1', 'e1', 'default', 'a');
                 INSERT INTO mcp_servers(id, name, scope, transport, config_json)
                   VALUES('m1', 'fs', 'global', 'stdio', '{\"env\":{\"TOKEN\":\"secret:b\"}}');",
            )
            .map_err(|e| dg_types::DgError::Storage(e.to_string()))?;
            Ok(())
        })
        .await
        .expect("seed refs");

    let refs = store.read(secret_refs).await.expect("secret refs");
    assert_eq!(refs, vec!["a".to_owned(), "b".to_owned()], "{refs:?}");

    assert_eq!(gc_orphan_secrets(&store).await.expect("gc secrets"), 1);
    let left = store
        .read(|conn| {
            let mut stmt = conn
                .prepare("SELECT id FROM secrets ORDER BY id")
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
        .expect("secrets");
    assert_eq!(left, vec!["a".to_owned(), "b".to_owned()], "{left:?}");
}

/// Every table carrying a `secret_id` column must be registered in `secret_refs()`,
/// otherwise GC would delete a secret that is still in use.
#[tokio::test]
async fn every_secret_id_column_is_registered() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let store = Store::open(&tmp.path().join("dg.db"), tmp.path(), 5, 16).expect("open");
    let holders: Vec<String> = store
        .read(|conn| {
            let mut stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
                .map_err(|e| dg_types::DgError::Storage(e.to_string()))?;
            let names: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| dg_types::DgError::Storage(e.to_string()))?
                .collect::<Result<_, _>>()
                .map_err(|e| dg_types::DgError::Storage(e.to_string()))?;
            let mut out = Vec::new();
            for name in names {
                let mut info = conn
                    .prepare(&format!("PRAGMA table_info(\"{name}\")"))
                    .map_err(|e| dg_types::DgError::Storage(e.to_string()))?;
                let cols: Vec<String> = info
                    .query_map([], |r| r.get::<_, String>(1))
                    .map_err(|e| dg_types::DgError::Storage(e.to_string()))?
                    .collect::<Result<_, _>>()
                    .map_err(|e| dg_types::DgError::Storage(e.to_string()))?;
                if cols.iter().any(|c| c == "secret_id") {
                    out.push(name);
                }
            }
            Ok(out)
        })
        .await
        .expect("scan tables");
    let set: HashSet<String> = holders.into_iter().collect();
    let expected: HashSet<String> = ["endpoint_keys".to_owned(), "web_keys".to_owned()]
        .into_iter()
        .collect();
    assert_eq!(
        set, expected,
        "a new `secret_id` holder must be added to `secret_refs()` (§4.6)"
    );
}

#[tokio::test]
async fn snapshot_blobs_are_kept_while_any_session_references_them() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let dg_home = tmp.path().join("dg");
    let store = Store::open(&dg_home.join("dg.db"), &dg_home, 5, 16).expect("open");
    let project = store
        .upsert_project(
            "p".to_owned(),
            tmp.path().display().to_string(),
            "key".to_owned(),
        )
        .await
        .expect("project");
    let s1 = store
        .create_session(&project.id, None, Mode::Safe, None, None)
        .await
        .expect("s1");
    let s2 = store
        .create_session(&project.id, None, Mode::Safe, None, None)
        .await
        .expect("s2");

    // One blob shared by both sessions and one only used by s1.
    let shared = store
        .write_snapshot_blob(b"shared content\n")
        .expect("shared blob");
    let only_s1 = store.write_snapshot_blob(b"only s1\n").expect("s1 blob");
    for (snap, session, path) in [("snap_a", &s1, "a.txt"), ("snap_b", &s2, "b.txt")] {
        store
            .insert_snapshot(SnapshotRow {
                id: snap.to_owned(),
                session_id: session.id.clone(),
                turn_id: dg_types::TurnId::new("t1"),
                path: path.to_owned(),
                path_display: path.to_owned(),
                existed: true,
                blob_sha256: Some(shared.clone()),
                created_at: dg_types::now_ms(),
                after_sha256: None,
                after_set: false,
            })
            .await
            .expect("snapshot");
    }
    store
        .insert_snapshot(SnapshotRow {
            id: "snap_c".to_owned(),
            session_id: s1.id.clone(),
            turn_id: dg_types::TurnId::new("t1"),
            path: "c.txt".to_owned(),
            path_display: "c.txt".to_owned(),
            existed: true,
            blob_sha256: Some(only_s1.clone()),
            created_at: dg_types::now_ms(),
            after_sha256: None,
            after_set: false,
        })
        .await
        .expect("snapshot");

    // An unreferenced blob file plus a leftover temp file.
    let blobs = dg_home.join("snapshots");
    std::fs::create_dir_all(&blobs).expect("blob dir");
    let orphan = blobs.join("f".repeat(64));
    std::fs::write(&orphan, b"nobody references me").expect("orphan blob");
    let leftover = blobs.join("something.tmp-1234");
    std::fs::write(&leftover, b"half-written").expect("temp blob");
    store.barrier().await.expect("barrier");

    let removed = gc_snapshot_blobs(&store).expect("gc blobs");
    assert!(
        removed
            .iter()
            .any(|p| p.ends_with(&orphan.file_name().unwrap().to_string_lossy().into_owned())),
        "{removed:?}"
    );
    assert!(!orphan.exists(), "an unreferenced blob must be deleted");
    assert!(!leftover.exists(), "a leftover temp blob must be deleted");
    assert!(
        store.snapshot_blob_exists(&shared),
        "a referenced blob must stay"
    );
    assert!(store.snapshot_blob_exists(&only_s1));

    // Deleting one session keeps the blob the other session still needs.
    store.delete_session(&s1.id).await.expect("delete s1");
    assert!(
        store.snapshot_blob_exists(&shared),
        "a blob referenced by another session must survive"
    );
    assert!(
        !store.snapshot_blob_exists(&only_s1),
        "a blob only the deleted session referenced must go"
    );
}
