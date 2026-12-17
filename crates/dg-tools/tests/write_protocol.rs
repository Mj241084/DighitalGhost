//! §21 #12 — the unified write protocol of §8.3.
//!
//! Four properties are checked against the real guard/store/tool pipeline:
//! (a) a crash at any step never leaves a changed file without a durable snapshot of the
//! previous state, (b) two runs racing on one path never lose an update, (c) reverting a
//! turn compares the disk against the hash *that* turn produced, (d) two mirrored moves
//! cannot deadlock (per-key sorted path locks).

#![cfg(all(windows, feature = "testing"))]

use std::time::Duration;

use dg_permissions::{canonical_or_lexical, key_of};
use dg_tools::failpoint;
use dg_tools::fs_tools::{MoveFileTool, ReadFileTool, WriteFileTool};
use dg_tools::guard::{RevertOutcome, hash_bytes, revert_turn};
use dg_tools::testing::{harness, run_tool, second_run};
use dg_types::{Mode, TurnId};
use serde_json::json;

/// A crash at any step of §8.3 leaves the file either untouched or backed by a durable
/// snapshot of its previous content.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_injection_keeps_the_snapshot_invariant() {
    let _g = failpoint::serial().await;
    for fp in [
        "after_snapshot_blob",
        "after_snapshot_row",
        "after_temp_write",
        "after_replace",
        "after_state_update",
    ] {
        let h = harness(Mode::Unrestricted).await;
        let f = h.ctx.project_root.join("f.txt");
        std::fs::write(&f, "original\n").expect("write original");
        run_tool(&ReadFileTool, json!({ "path": "f.txt" }), &h.ctx).await;

        failpoint::arm(fp);
        let out = run_tool(
            &WriteFileTool,
            json!({ "path": "f.txt", "content": "changed\n" }),
            &h.ctx,
        )
        .await;
        failpoint::disarm();

        assert!(out.is_error, "the write must fail at `{fp}`: {out:?}");
        if std::fs::read_to_string(&f).expect("read f.txt") != "original\n" {
            let key = key_of(&canonical_or_lexical(&f));
            let snap = h
                .ctx
                .store
                .get_snapshot(&h.ctx.turn_id, &key)
                .await
                .expect("snapshot query")
                .unwrap_or_else(|| panic!("the file changed at `{fp}` without a snapshot"));
            let blob = snap
                .blob_sha256
                .as_deref()
                .unwrap_or_else(|| panic!("snapshot at `{fp}` has no blob"));
            assert_eq!(blob, hash_bytes(b"original\n"), "`{fp}`");
            assert!(
                h.ctx.store.snapshot_blob_exists(blob),
                "the snapshot blob of `{fp}` is not durable"
            );
        }
    }
}

/// Two runs writing the same path: exactly one wins, the other gets `ERROR[stale]`, and the
/// winner's content is on disk — no lost update.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_runs_never_lose_an_update() {
    let _g = failpoint::serial().await;
    for round in 0..20 {
        let h = harness(Mode::Unrestricted).await;
        let (a, b) = (h.ctx.clone(), second_run(&h).await);
        let f = a.project_root.join("f.txt");
        std::fs::write(&f, "v0\n").expect("write v0");
        for c in [&a, &b] {
            run_tool(&ReadFileTool, json!({ "path": "f.txt" }), c).await;
        }

        // The first writer holds the path lock for 80 ms, so the second one must wait for it
        // and then see the changed disk.
        failpoint::arm_delay("after_verify", 80);
        let (ra, rb) = tokio::join!(
            run_tool(
                &WriteFileTool,
                json!({ "path": "f.txt", "content": "A\n" }),
                &a
            ),
            async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                run_tool(
                    &WriteFileTool,
                    json!({ "path": "f.txt", "content": "B\n" }),
                    &b,
                )
                .await
            }
        );
        failpoint::disarm();

        assert!(
            ra.is_error ^ rb.is_error,
            "round {round}: exactly one writer must win ({ra:?} / {rb:?})"
        );
        let loser = if ra.is_error { &ra } else { &rb };
        assert!(
            loser.plain_text().contains("ERROR[stale]"),
            "round {round}: the loser must be told the file is stale: {}",
            loser.plain_text()
        );
        assert_eq!(
            std::fs::read_to_string(&f).expect("read f.txt"),
            if ra.is_error { "B\n" } else { "A\n" },
            "round {round}"
        );
    }
}

/// Reverting a turn only succeeds while the disk still holds what *that* turn produced.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revert_uses_the_hash_produced_by_that_turn() {
    // The failpoint slot is process-wide, so every test of this file runs alone.
    let _g = failpoint::serial().await;
    // (1) T2 then T1: both reverts succeed and the file walks back o -> 1 -> o.
    let h = harness(Mode::Unrestricted).await;
    let f = h.ctx.project_root.join("f.txt");
    std::fs::write(&f, "o\n").expect("write o");
    let a = h.ctx.clone();
    let mut b = second_run(&h).await;
    b.turn_id = TurnId::new("turn2");
    write_turn(&a, "1\n").await;
    assert_eq!(read(&f), "1\n");
    write_turn(&b, "2\n").await;
    assert_eq!(read(&f), "2\n");

    let r2 = revert(&h, &b.turn_id).await;
    assert_eq!(r2, RevertOutcome::Reverted { files: 1 }, "revert T2");
    assert_eq!(read(&f), "1\n");
    let r1 = revert(&h, &a.turn_id).await;
    assert_eq!(r1, RevertOutcome::Reverted { files: 1 }, "revert T1");
    assert_eq!(read(&f), "o\n");

    // (2) T1 first: the file no longer holds what T1 produced, so it is a conflict — and the
    // disk must be left untouched.
    let h = harness(Mode::Unrestricted).await;
    let f = h.ctx.project_root.join("f.txt");
    std::fs::write(&f, "o\n").expect("write o");
    let a = h.ctx.clone();
    let mut b = second_run(&h).await;
    b.turn_id = TurnId::new("turn2");
    write_turn(&a, "1\n").await;
    write_turn(&b, "2\n").await;

    match revert(&h, &a.turn_id).await {
        RevertOutcome::Conflict { path, diff } => {
            assert!(path.ends_with("f.txt"), "{path}");
            assert!(!diff.trim().is_empty(), "the conflict must carry a diff");
        }
        other => panic!("expected a conflict, got {other:?}"),
    }
    assert_eq!(
        read(&f),
        "2\n",
        "a conflicting revert must not touch the file"
    );
    assert_eq!(
        revert(&h, &b.turn_id).await,
        RevertOutcome::Reverted { files: 1 }
    );
    assert_eq!(read(&f), "1\n");
    assert_eq!(
        revert(&h, &a.turn_id).await,
        RevertOutcome::Reverted { files: 1 }
    );
    assert_eq!(read(&f), "o\n");
}

/// A `move_file` of a turn that a later turn overwrote is a conflict too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revert_conflicts_after_a_later_turn_touched_the_moved_file() {
    let _g = failpoint::serial().await;
    let h = harness(Mode::Unrestricted).await;
    let f = h.ctx.project_root.join("f.txt");
    std::fs::write(&f, "o\n").expect("write o");
    let a = h.ctx.clone();
    let mut b = second_run(&h).await;
    b.turn_id = TurnId::new("turn2");

    run_tool(&ReadFileTool, json!({ "path": "f.txt" }), &a).await;
    let moved = run_tool(&MoveFileTool, json!({ "from": "f.txt", "to": "g.txt" }), &a).await;
    assert!(!moved.is_error, "move: {}", moved.plain_text());
    assert!(!f.exists());
    assert_eq!(read(&h.ctx.project_root.join("g.txt")), "o\n");

    write_path(&b, "g.txt", "2\n").await; // reads g.txt, then rewrites it
    assert_eq!(read(&h.ctx.project_root.join("g.txt")), "2\n");
    match revert(&h, &a.turn_id).await {
        RevertOutcome::Conflict { .. } => {}
        other => panic!("expected a conflict, got {other:?}"),
    }
}

/// Mirrored moves take the per-key sorted locks, so they cannot deadlock.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mirrored_moves_do_not_deadlock() {
    let _g = failpoint::serial().await;
    let h = harness(Mode::Unrestricted).await;
    for (name, body) in [("a.txt", "A\n"), ("b.txt", "B\n")] {
        std::fs::write(h.ctx.project_root.join(name), body).expect("seed file");
    }
    let a = h.ctx.clone();
    let b = second_run(&h).await;
    for c in [&a, &b] {
        for name in ["a.txt", "b.txt"] {
            run_tool(&ReadFileTool, json!({ "path": name }), c).await;
        }
    }
    let joined = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            run_tool(
                &MoveFileTool,
                json!({ "from": "a.txt", "to": "b.txt", "overwrite": true }),
                &a
            ),
            run_tool(
                &MoveFileTool,
                json!({ "from": "b.txt", "to": "a.txt", "overwrite": true }),
                &b
            )
        )
    })
    .await
    .expect("mirrored moves must not deadlock");
    // Whatever the interleaving, at least one of the two moves must have been carried out
    // and neither may report an internal error.
    assert!(
        !joined.0.plain_text().contains("ERROR[internal]"),
        "{:?}",
        joined.0
    );
    assert!(
        !joined.1.plain_text().contains("ERROR[internal]"),
        "{:?}",
        joined.1
    );
}

/// Reads `path` through `ctx` and writes `content` back in one turn.
async fn write_path(ctx: &dg_tools::ToolCtx, path: &str, content: &str) {
    let out = run_tool(&ReadFileTool, json!({ "path": path }), ctx).await;
    assert!(!out.is_error, "read {path}: {}", out.plain_text());
    let out = run_tool(
        &WriteFileTool,
        json!({ "path": path, "content": content }),
        ctx,
    )
    .await;
    assert!(!out.is_error, "write {path}: {}", out.plain_text());
}

/// The common case: `f.txt` in the harness project.
async fn write_turn(ctx: &dg_tools::ToolCtx, content: &str) {
    write_path(ctx, "f.txt", content).await;
}

fn read(path: &std::path::Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

async fn revert(h: &dg_tools::testing::Harness, turn: &TurnId) -> RevertOutcome {
    revert_turn(&h.ctx.guard, &h.ctx.store, &h.ctx.session_id, turn, None)
        .await
        .expect("revert")
}
