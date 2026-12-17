//! F1: a chain of compactions must leave exactly one active Summary, and a
//! failed commit must change nothing (§6.5 rules 2 and 3).

use dg_store::{CompactionCommit, NewMessage, Store};
use dg_types::{Block, Mode, RunId, SessionId, TurnId};

fn temp_home(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("dg-{tag}-{}", dg_types::new_short_id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

async fn session_with_main_run() -> (Store, SessionId, RunId) {
    let home = temp_home("compaction-chain");
    let root = home.join("proj");
    std::fs::create_dir_all(&root).expect("project dir");
    let store = Store::open_in_memory(&home, 5, 16).expect("store");
    let project = store
        .upsert_project(
            "proj".to_owned(),
            root.display().to_string(),
            root.display().to_string().to_lowercase(),
        )
        .await
        .expect("project");
    let session = store
        .create_session(&project.id, None, Mode::Safe, None, None)
        .await
        .expect("session");
    let run = store
        .get_main_run(&session.id)
        .await
        .expect("main run query")
        .expect("main run");
    (store, session.id, run.id)
}

fn msg(session: &SessionId, run: &RunId, turn: &TurnId, seq: i64, role: &str) -> NewMessage {
    NewMessage {
        session_id: session.clone(),
        run_id: run.clone(),
        turn_id: turn.clone(),
        seq,
        role: role.to_owned(),
        blocks_json: serde_json::to_string(&vec![Block::text(format!("m{seq}"))]).unwrap(),
        state: "complete".to_owned(),
        model_id: None,
    }
}

fn commit(
    session: &SessionId,
    run: &RunId,
    turn: &TurnId,
    round: i64,
    to_msg_seq: i64,
    summary_seq: i64,
) -> CompactionCommit {
    CompactionCommit {
        id: format!("cp{round}"),
        session_id: session.clone(),
        run_id: run.clone(),
        turn_id: turn.clone(),
        ts: dg_types::now_ms(),
        from_msg_seq: 1,
        to_msg_seq,
        summary_seq,
        summary_blocks_json: serde_json::to_string(&vec![Block::summary(format!(
            "SUMMARY-{round}"
        ))])
        .unwrap(),
        tokens_before: 1000,
        tokens_after: 100,
        model_id: None,
        mark_incomplete_paths: vec![],
    }
}

fn summaries(rows: &[dg_store::MessageRow]) -> usize {
    rows.iter()
        .filter(|m| m.blocks_json.contains("\"summary\""))
        .count()
}

#[tokio::test]
async fn three_compactions_leave_exactly_one_active_summary_and_failed_commit_has_no_effect() {
    let (store, session, run) = session_with_main_run().await;
    let turn = TurnId::new("t1");
    let mut seq = 1;
    for round in 0..3 {
        for _ in 0..4 {
            store
                .append_message(msg(&session, &run, &turn, seq, "user"))
                .await
                .unwrap();
            seq += 1;
        }
        let to = seq - 1;
        store
            .commit_compaction(commit(&session, &run, &turn, round, to, seq))
            .await
            .unwrap();
        seq += 1; // the summary took `seq`
    }

    let active = store.load_active_history(&run).await.unwrap();
    assert_eq!(
        summaries(&active),
        1,
        "exactly one Summary may stay active: {active:?}"
    );
    assert_eq!(store.list_compactions(&run).await.unwrap().len(), 3);
    assert!(
        active
            .first()
            .is_some_and(|m| m.blocks_json.contains("SUMMARY-2")),
        "the newest Summary comes first: {active:?}"
    );

    // Injected failure: a duplicate summary_seq violates UNIQUE(run_id, seq) -> nothing changes.
    let before = store.load_active_history(&run).await.unwrap().len();
    let bad = commit(&session, &run, &turn, 9, seq - 1, 1);
    assert!(store.commit_compaction(bad).await.is_err());
    assert_eq!(store.load_active_history(&run).await.unwrap().len(), before);
    assert_eq!(store.list_compactions(&run).await.unwrap().len(), 3);

    // The old summaries are compacted, the newest one is active.
    let all = store.list_messages(&run).await.unwrap();
    let compacted = all
        .iter()
        .filter(|m| m.state == "compacted" && m.blocks_json.contains("summary"))
        .count();
    assert_eq!(compacted, 2, "{all:?}");
}
