//! §21 #4 — startup crash recovery: stale `running` rows become terminal on the next open
//! (§4.7).

use std::time::Duration;

use dg_store::{NewRun, RunKind, ShellRow, Store};
use dg_types::{Mode, RunId, ShellId, TurnId};

#[tokio::test]
async fn crash_recovery_terminates_every_stale_row() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let db = tmp.path().join("dg.db");
    let turn = TurnId::new("turn_stale");
    let sub = RunId::new("run_sub_stale");
    let shell = ShellId::new("sh_stale");
    let (session_id, main_run);

    {
        let store = Store::open(&db, tmp.path(), 5, 16).expect("open");
        let project = store
            .upsert_project(
                "p".to_owned(),
                tmp.path().display().to_string(),
                "path-key".to_owned(),
            )
            .await
            .expect("project");
        let session = store
            .create_session(&project.id, None, Mode::Safe, None, None)
            .await
            .expect("session");
        let main = store
            .get_main_run(&session.id)
            .await
            .expect("main run query")
            .expect("main run");

        store
            .create_turn(&turn, &session.id, &main.id, 0)
            .await
            .expect("turn");
        store
            .create_run(NewRun {
                id: sub.clone(),
                short_id: None,
                session_id: session.id.clone(),
                parent_run_id: Some(main.id.clone()),
                profile: "general".to_owned(),
                kind: RunKind::Sub,
                mode: Some("background".to_owned()),
                task: Some("stale sub run".to_owned()),
                status: "running".to_owned(),
            })
            .await
            .expect("sub run");
        store
            .insert_shell(ShellRow {
                id: shell.clone(),
                session_id: session.id.clone(),
                run_id: Some(main.id.clone()),
                kind: "background".to_owned(),
                command: Some("Start-Sleep -Seconds 60".to_owned()),
                cwd: None,
                flavor: None,
                status: "running".to_owned(),
                exit_code: None,
                pid: None,
                log_path: None,
                started_at: Some(dg_types::now_ms()),
                ended_at: None,
            })
            .await
            .expect("shell");
        // The main run is left `running` as a killed process would leave it.
        store
            .update_run_status(&main.id, "running")
            .await
            .expect("main running");
        store.barrier().await.expect("barrier");

        session_id = session.id;
        main_run = main.id;
    }

    // Let the writer thread finish before reopening the same file.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let store = Store::open(&db, tmp.path(), 5, 16).expect("reopen");

    let t = store
        .get_turn(&turn)
        .await
        .expect("turn query")
        .expect("turn");
    assert_eq!(t.status, "cancelled");
    assert!(t.ended_at.is_some(), "the recovered turn must be closed");

    let sub_row = store.get_run(&sub).await.expect("run query").expect("sub");
    assert_eq!(sub_row.status, "failed");
    assert_eq!(sub_row.summary.as_deref(), Some("app_exit"));

    assert_eq!(
        store
            .get_shell(&shell)
            .await
            .expect("shell query")
            .expect("shell")
            .status,
        "lost"
    );

    assert_eq!(
        store
            .get_run(&main_run)
            .await
            .expect("main query")
            .expect("main")
            .status,
        "idle"
    );
    // Recovery must not touch the session itself.
    assert!(
        store
            .get_session(&session_id)
            .await
            .expect("session query")
            .is_some()
    );
}
