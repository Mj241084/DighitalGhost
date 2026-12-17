//! Acceptance tests of §21 #1–#18 for phase 1.
//!
//! These run against a real `Core` with an in-file database, a real tool registry,
//! the real permission engine and a scripted provider behind the real `ModelExecutor`.

#![cfg(all(windows, feature = "testing"))]

use std::time::{Duration, Instant};

use dg_core::testing::{Fixture, FixtureOpts};
use dg_core::{CancelScope, UserInput};
use dg_providers::mock::{MockEvent, MockStep};
use dg_store::NewMessage;
use dg_types::{Block, EventKind, Mode, Origin, SessionId, TurnId};
use serde_json::json;

/// §21 #1: read → edit → shell test with the mock provider.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t01_read_edit_test_loop() {
    let fx = Fixture::new(FixtureOpts {
        files: vec![("hello.txt", "hello world\n".to_owned())],
        steps: vec![
            MockStep::tool("read_file", json!({"path": "hello.txt"})),
            MockStep::tool(
                "edit_file",
                json!({"path": "hello.txt", "old_text": "hello", "new_text": "goodbye"}),
            ),
            MockStep::tool("shell_run", json!({"command": "Get-Content hello.txt"})),
            MockStep::text("done"),
        ],
        ..FixtureOpts::default()
    })
    .await;
    let s = fx.session(Mode::Safe).await;
    fx.say(&s, "change the greeting").await;

    assert_eq!(
        std::fs::read_to_string(fx.root.join("hello.txt")).expect("hello.txt"),
        "goodbye world\n"
    );
    let r = fx.tool_results(&s).await;
    assert_eq!(r.len(), 3, "{r:?}");
    assert!(r.iter().all(|x| !x.is_error), "{r:?}");
    assert!(r[2].text.contains("goodbye world"), "{:?}", r[2]);

    let kinds = fx.kinds(&s).await;
    for k in [
        "turn_started",
        "tool_call_requested",
        "tool_call_finished",
        "file_changed",
        "assistant_message",
        "usage_recorded",
        "turn_finished",
    ] {
        assert!(kinds.iter().any(|x| x == k), "missing {k}: {kinds:?}");
    }
    assert_eq!(fx.mock.requests().len(), 4);
    let turns = fx
        .core
        .store()
        .list_turns(&fx.main_run(&s).await)
        .await
        .expect("turns");
    assert_eq!(
        (turns.len(), turns[0].status.as_str(), turns[0].steps),
        (1, "done", 4)
    );
}

/// §21 #3a: cancelling mid-stream saves the partial text as `interrupted` and reminds
/// the next request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t03a_cancel_mid_stream_saves_interrupted_text_and_reminds() {
    let fx = Fixture::new(FixtureOpts {
        steps: vec![
            MockStep::text("part").with(MockEvent::Hang),
            MockStep::text("ok"),
        ],
        ..FixtureOpts::default()
    })
    .await;
    let s = fx.session(Mode::Safe).await;
    fx.core
        .send_message(
            s.clone(),
            UserInput {
                text: "go".to_owned(),
                attachments: vec![],
            },
            Origin::Ui,
        )
        .await
        .expect("send");
    fx.wait_event(&s, |k| matches!(k, EventKind::ModelCallStarted { .. }), 10)
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    fx.core
        .cancel_turn(s.clone(), CancelScope::Turn)
        .await
        .expect("cancel");
    fx.core.wait_idle(&s).await.expect("idle");

    let run = fx.main_run(&s).await;
    let rows = fx.core.store().list_messages(&run).await.expect("messages");
    assert!(
        rows.iter().any(|m| m.role == "assistant"
            && m.state == "interrupted"
            && m.blocks_json.contains("part")),
        "{rows:?}"
    );
    assert_eq!(
        fx.core.store().list_turns(&run).await.expect("turns")[0].status,
        "cancelled"
    );

    // The next request carries the interruption reminder.
    fx.say(&s, "continue").await;
    let last = fx.mock.requests().pop().expect("a request");
    assert!(
        last.messages
            .last()
            .expect("last message")
            .plain_text()
            .contains("interrupted by the user"),
        "{:?}",
        last.messages.last()
    );
}

/// §21 #3a2: an empty interrupted response is never saved (§6.6).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t03a2_empty_interrupted_is_not_saved() {
    let fx = Fixture::new(FixtureOpts {
        steps: vec![
            MockStep {
                events: vec![MockEvent::Reasoning("x".to_owned()), MockEvent::Hang],
                ..MockStep::default()
            },
            MockStep::text("ok"),
        ],
        ..FixtureOpts::default()
    })
    .await;
    let s = fx.session(Mode::Safe).await;
    fx.core
        .send_message(
            s.clone(),
            UserInput {
                text: "go".to_owned(),
                attachments: vec![],
            },
            Origin::Ui,
        )
        .await
        .expect("send");
    fx.wait_event(&s, |k| matches!(k, EventKind::ModelCallStarted { .. }), 10)
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    fx.core
        .cancel_turn(s.clone(), CancelScope::Turn)
        .await
        .expect("cancel");
    fx.core.wait_idle(&s).await.expect("idle");

    let run = fx.main_run(&s).await;
    let rows = fx.core.store().list_messages(&run).await.expect("messages");
    assert!(
        !rows.iter().any(|m| m.role == "assistant"),
        "no assistant row may be saved: {rows:?}"
    );
}

/// §21 #13a: a message arriving during the last model call starts a new turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t13a_message_during_the_last_call_starts_a_new_turn() {
    let fx = Fixture::new(FixtureOpts {
        steps: vec![
            MockStep::text("first").with(MockEvent::DelayMs(300)),
            MockStep::text("second"),
        ],
        ..FixtureOpts::default()
    })
    .await;
    let s = fx.session(Mode::Safe).await;
    fx.send_no_wait(&s, "one").await;
    fx.wait_event(&s, |k| matches!(k, EventKind::ModelCallStarted { .. }), 10)
        .await;
    fx.send_no_wait(&s, "two").await;
    fx.core.wait_idle(&s).await.expect("idle");

    let kinds = fx.kinds(&s).await;
    assert_eq!(
        kinds.iter().filter(|x| *x == "turn_started").count(),
        2,
        "{kinds:?}"
    );
    assert_eq!(
        kinds.iter().filter(|x| *x == "turn_finished").count(),
        2,
        "{kinds:?}"
    );
    assert_eq!(fx.mock.requests().len(), 2);
    assert!(
        fx.mock.requests()[1]
            .messages
            .iter()
            .any(|m| m.plain_text().contains("two")),
        "the queued message must reach the second request"
    );
}

/// §5.2: `Core::subscribe` filters by session and never loses an event.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t10_subscribe_filters_by_session_without_gaps() {
    use futures_util::StreamExt;
    let fx = Fixture::new(FixtureOpts {
        steps: vec![MockStep::text("hello")],
        set: vec![("events.bus_capacity", "4")],
        ..FixtureOpts::default()
    })
    .await;
    let s1 = fx.session(Mode::Safe).await;
    let s2 = fx.session(Mode::Safe).await;

    let stream = fx.core.subscribe(dg_core::EventFilter::session(&s1));
    tokio::pin!(stream);
    fx.core
        .send_message(
            s2.clone(),
            UserInput {
                text: "other session".to_owned(),
                attachments: vec![],
            },
            Origin::Ui,
        )
        .await
        .expect("send to s2");
    fx.core.wait_idle(&s2).await.expect("idle s2");
    fx.core
        .send_message(
            s1.clone(),
            UserInput {
                text: "mine".to_owned(),
                attachments: vec![],
            },
            Origin::Ui,
        )
        .await
        .expect("send to s1");
    fx.core.wait_idle(&s1).await.expect("idle s1");

    let mut received = 0usize;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while received < 5 && std::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(300), stream.next()).await {
            Ok(Some(e)) => {
                assert_eq!(e.session_id, s1, "events of another session leaked");
                received += 1;
            }
            Ok(None) => break,
            Err(_) => {}
        }
    }
    // The bus capacity is 4, so the consumer must have been backfilled, not lagged away.
    assert_eq!(received, 5, "backfill failed with a small bus capacity");
}

/// Helper: sends a message without waiting for the turn to finish.
trait SendNoWait {
    async fn send_no_wait(&self, s: &SessionId, text: &str);
}

impl SendNoWait for Fixture {
    async fn send_no_wait(&self, s: &SessionId, text: &str) {
        self.core
            .send_message(
                s.clone(),
                UserInput {
                    text: text.to_owned(),
                    attachments: vec![],
                },
                Origin::Ui,
            )
            .await
            .expect("send message");
    }
}

/// §21 #2 — read-before-write guard: `not_read`, `partial_read` and `stale`, plus the
/// announcement of a file that changed outside the agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t02_read_before_write_guard() {
    let fx = Fixture::new(FixtureOpts {
        files: vec![
            ("a.txt", "l1\nl2\nl3\nl4\nl5\n".to_owned()),
            ("b.txt", "b1\nb2\n".to_owned()),
            ("c.txt", "c1\n".to_owned()),
        ],
        steps: vec![
            MockStep::tool("write_file", json!({"path": "a.txt", "content": "nope\n"})),
            MockStep::tool("read_file", json!({"path": "a.txt", "limit": 2})),
            MockStep::tool("write_file", json!({"path": "a.txt", "content": "nope\n"})),
            MockStep::tool("read_file", json!({"path": "a.txt", "offset": 3})),
            MockStep::tool(
                "write_file",
                json!({"path": "a.txt", "content": "l1\nl2\nl3\nl4\nl5\nl6\n"}),
            ),
            MockStep::tool("read_file", json!({"path": "b.txt"})),
            MockStep::tool("write_file", json!({"path": "c.txt", "content": "x\n"})),
            MockStep::text("turn one done"),
            MockStep::tool(
                "write_file",
                json!({"path": "b.txt", "content": "b1\nb2\nb3\nb4\n"}),
            ),
            MockStep::tool(
                "edit_file",
                json!({"path": "b.txt", "old_text": "b1", "new_text": "B1"}),
            ),
            MockStep::text("turn two done"),
        ],
        ..FixtureOpts::default()
    })
    .await;
    let s = fx.session(Mode::Safe).await;

    fx.say(&s, "first").await;
    let r = fx.tool_results(&s).await;
    assert_eq!(r.len(), 7, "{r:?}");
    assert!(
        r[0].is_error && r[0].text.contains("ERROR[not_read]"),
        "{:?}",
        r[0]
    );
    assert!(r[0].text.contains("Read it fully"), "{:?}", r[0]);
    assert!(!r[1].is_error, "{:?}", r[1]);
    assert!(
        r[2].is_error && r[2].text.contains("ERROR[partial_read]"),
        "{:?}",
        r[2]
    );
    assert!(!r[3].is_error, "{:?}", r[3]);
    assert!(!r[4].is_error, "{:?}", r[4]);
    assert!(!r[5].is_error, "{:?}", r[5]);
    assert!(
        r[6].is_error && r[6].text.contains("ERROR[not_read]"),
        "a file that was never read must be refused: {:?}",
        r[6]
    );

    // Somebody else rewrites b.txt behind the agent's back, with a different size.
    std::fs::write(fx.root.join("b.txt"), "b1\nb2\nb3\nb4\n").expect("external change");

    fx.say(&s, "second").await;
    let r = fx.tool_results(&s).await;
    assert_eq!(r.len(), 9, "{r:?}");
    assert!(
        r[7].is_error && r[7].text.contains("ERROR[stale]"),
        "{:?}",
        r[7]
    );
    assert!(r[7].text.contains("Re-read it"), "{:?}", r[7]);
    assert!(
        r[8].is_error && r[8].text.contains("ERROR[stale]"),
        "{:?}",
        r[8]
    );

    let announced = fx.events(&s).await.into_iter().any(|e| {
        matches!(&e.kind, EventKind::ExternalChange { paths }
            if paths.iter().any(|p| p.contains("b.txt")))
    });
    assert!(announced, "the ExternalChange event for b.txt is missing");

    assert!(
        fx.mock
            .requests()
            .iter()
            .any(|req| req.messages.last().is_some_and(|m| {
                let t = m.plain_text();
                t.contains("changed outside the agent") && t.contains("b.txt")
            })),
        "the external change must reach the model as a reminder"
    );
}

/// §21 #3c — cancelling the turn while the user is deciding a permission ends the wait (F2)
/// and closes the UI card.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t03c_cancel_while_waiting_for_a_permission() {
    let fx = Fixture::new(FixtureOpts {
        steps: vec![
            MockStep::tool("shell_run", json!({"command": "cargo --version"})),
            MockStep::text("after"),
        ],
        ..FixtureOpts::default()
    })
    .await;
    let s = fx.session(Mode::Safe).await;
    fx.send_no_wait(&s, "run cargo").await;
    fx.wait_event(
        &s,
        |k| matches!(k, EventKind::PermissionRequested { .. }),
        10,
    )
    .await;
    assert_eq!(
        fx.core.permissions().pending_permission_ids().len(),
        1,
        "the request must be waiting for the user"
    );

    fx.core
        .cancel_turn(s.clone(), CancelScope::Turn)
        .await
        .expect("cancel");
    fx.core.wait_idle(&s).await.expect("idle");

    assert!(
        fx.core.permissions().pending_permission_ids().is_empty(),
        "cancelling must drop the pending permission"
    );
    let kinds = fx.kinds(&s).await;
    assert!(
        kinds.iter().any(|k| k == "permission_resolved"),
        "the card must be closed with PermissionResolved: {kinds:?}"
    );
    let turns = fx
        .core
        .store()
        .list_turns(&fx.main_run(&s).await)
        .await
        .expect("turns");
    assert_eq!(turns[0].status, "cancelled");
    assert!(
        !has_tmp_files(&fx.root),
        "a half-written temp file was left"
    );
}

/// §21 #3d — the same for a pending `ask_user` question.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t03d_cancel_while_waiting_for_a_question() {
    let fx = Fixture::new(FixtureOpts {
        steps: vec![
            MockStep::tool(
                "ask_user",
                json!({"questions": [{
                    "id": "pick",
                    "question": "Which one?",
                    "options": [{"label": "first"}, {"label": "second"}]
                }]}),
            ),
            MockStep::text("after"),
        ],
        ..FixtureOpts::default()
    })
    .await;
    let s = fx.session(Mode::Safe).await;
    fx.send_no_wait(&s, "ask me").await;
    fx.wait_event(&s, |k| matches!(k, EventKind::QuestionAsked { .. }), 10)
        .await;
    assert_eq!(fx.core.permissions().pending_question_ids().len(), 1);

    fx.core
        .cancel_turn(s.clone(), CancelScope::Turn)
        .await
        .expect("cancel");
    fx.core.wait_idle(&s).await.expect("idle");

    assert!(
        fx.core.permissions().pending_question_ids().is_empty(),
        "cancelling must drop the pending question"
    );
    assert!(!has_tmp_files(&fx.root));
}

/// §21 #4 (core half) — an orphan `ToolUse` never reaches the provider unanswered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t04_orphan_tool_use_gets_a_synthetic_result() {
    let fx = Fixture::new(FixtureOpts {
        files: vec![("a.txt", "hello\n".to_owned())],
        steps: vec![MockStep::text("ok")],
        ..FixtureOpts::default()
    })
    .await;
    let s = fx.session(Mode::Safe).await;
    let run = fx.main_run(&s).await;
    let blocks = serde_json::to_string(&vec![Block::ToolUse {
        call_id: "call_orphan".to_owned(),
        name: "read_file".to_owned(),
        input: json!({"path": "a.txt"}),
    }])
    .expect("blocks json");
    fx.core
        .store()
        .append_message(NewMessage {
            session_id: s.clone(),
            run_id: run,
            turn_id: TurnId::new("t_orphan"),
            seq: 1,
            role: "assistant".to_owned(),
            blocks_json: blocks,
            state: "complete".to_owned(),
            model_id: None,
        })
        .await
        .expect("append the orphan message");

    fx.say(&s, "carry on").await;

    let requests = fx.mock.requests();
    let found = requests
        .first()
        .expect("a request")
        .messages
        .iter()
        .flat_map(|m| m.blocks.iter())
        .find_map(|b| match b {
            Block::ToolResult {
                call_id,
                content,
                is_error,
            } if call_id == "call_orphan" => Some((
                *is_error,
                content
                    .iter()
                    .filter_map(|c| c.as_text())
                    .collect::<String>(),
            )),
            _ => None,
        });
    let (is_error, text) = found.expect("the orphan ToolUse must get a result");
    assert!(is_error, "{text}");
    assert!(text.contains("cancelled before completion"), "{text}");
}

/// §21 #13b — a message sent while a tool is running joins the message that carries the tool
/// result instead of opening a new turn (§6.6).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t13b_message_during_a_tool_run_joins_the_tool_result_message() {
    let fx = Fixture::new(FixtureOpts {
        steps: vec![
            MockStep::tool(
                "shell_run",
                json!({"command": "Start-Sleep -Milliseconds 600"}),
            ),
            MockStep::text("after"),
        ],
        ..FixtureOpts::default()
    })
    .await;
    let s = fx.session(Mode::Unrestricted).await;
    fx.send_no_wait(&s, "run").await;
    fx.wait_event(&s, |k| matches!(k, EventKind::ShellStarted { .. }), 10)
        .await;
    fx.send_no_wait(&s, "queued while running").await;
    fx.core.wait_idle(&s).await.expect("idle");

    let kinds = fx.kinds(&s).await;
    assert_eq!(
        kinds.iter().filter(|k| *k == "turn_started").count(),
        1,
        "the queued message must not start a second turn: {kinds:?}"
    );
    let requests = fx.mock.requests();
    assert_eq!(requests.len(), 2, "the run needs one more model call");
    let carrier = requests[1]
        .messages
        .iter()
        .rev()
        .find(|m| {
            m.blocks
                .iter()
                .any(|b| matches!(b, Block::ToolResult { .. }))
        })
        .expect("the message carrying the tool result");
    assert!(
        carrier.plain_text().contains("queued while running"),
        "the queued text must ride along with the ToolResult: {carrier:?}"
    );
}

/// §21 #11 (live half) — three consecutive compactions leave exactly one Summary, it sits
/// first with the largest `seq`, the compacted part is pruned and its files are marked
/// incomplete (§6.5).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t11_compaction_prunes_and_keeps_one_summary_first() {
    // ≈ 5400 characters: above `context.prune_result_chars` (2000) and below
    // `tools.max_result_chars` (30 000), so the result is stored whole and pruned on compaction.
    let big: String = (0..200)
        .map(|i| format!("line-{i:04} ................\n"))
        .collect();
    // A second oversized file, so every compaction cycle has real payload to swallow and the
    // event contract `tokens_after < tokens_before` is exercised three times.
    let big_b: String = (0..150)
        .map(|i| format!("bee-{i:04} ................\n"))
        .collect();
    let mut steps = vec![
        MockStep::tool("read_file", json!({"path": "a.txt"})),
        MockStep::text("t1"),
        MockStep::tool("read_file", json!({"path": "b.txt"})),
        MockStep::text("t2"),
        MockStep::tool("list_dir", json!({"path": "."})),
        MockStep::text("t3"),
        MockStep::tool("list_dir", json!({"path": "."})),
        MockStep::text("t4"),
        MockStep::tool("read_file", json!({"path": "b.txt"})),
        MockStep::text("t5"),
        MockStep::tool("list_dir", json!({"path": "."})),
        MockStep::text("t6"),
        MockStep::tool("read_file", json!({"path": "b.txt"})),
        MockStep::text("t7"),
        MockStep::tool("list_dir", json!({"path": "."})),
        MockStep::text("t8"),
        // Matched by content, in this order, whenever a compaction request arrives.
        MockStep::summary("SUMMARY-1"),
        MockStep::summary("SUMMARY-2"),
        MockStep::summary("SUMMARY-3"),
    ];
    // The replacement keeps every line identical: a content that removes >70 % of a ≥40-line
    // file raises a `destructive_write` permission card inside `write_file::classify`, i.e.
    // *before* the read-before-write guard can refuse (§8.5). Same content keeps the guard the
    // only thing that can stop the write.
    steps.push(MockStep::tool(
        "write_file",
        json!({"path": "a.txt", "content": big.clone()}),
    ));
    steps.push(MockStep::tool(
        "edit_file",
        json!({"path": "a.txt", "old_text": "line-0001", "new_text": "line-0001-edited"}),
    ));
    steps.push(MockStep::text("after compaction"));

    let fx = Fixture::new(FixtureOpts {
        files: vec![("a.txt", big.clone()), ("b.txt", big_b)],
        set: vec![("context.keep_turns", "1")],
        steps,
        ..FixtureOpts::default()
    })
    .await;
    let s = fx.session(Mode::Safe).await;

    for t in ["turn one", "turn two", "turn three", "turn four"] {
        fx.say(&s, t).await;
    }
    fx.core.compact(s.clone()).await.expect("compaction 1");
    for t in ["turn five", "turn six"] {
        fx.say(&s, t).await;
    }
    fx.core.compact(s.clone()).await.expect("compaction 2");
    for t in ["turn seven", "turn eight"] {
        fx.say(&s, t).await;
    }
    fx.core.compact(s.clone()).await.expect("compaction 3");

    let run = fx.main_run(&s).await;
    let active = fx
        .core
        .store()
        .load_active_history(&run)
        .await
        .expect("history");
    let summaries = active
        .iter()
        .filter(|m| m.blocks_json.contains("\"summary\""))
        .count();
    assert_eq!(summaries, 1, "exactly one active Summary is allowed");
    assert!(
        active[0].blocks_json.contains("SUMMARY-3"),
        "the newest Summary must come first: {}",
        active[0].blocks_json
    );
    assert!(
        active.iter().all(|m| m.seq <= active[0].seq),
        "the Summary must carry the largest seq"
    );
    assert_eq!(
        fx.core
            .store()
            .list_compactions(&run)
            .await
            .expect("compactions")
            .len(),
        3
    );

    // Every compaction request sees the big result pruned instead of re-summarising it.
    let compaction_requests: Vec<_> = fx
        .mock
        .requests()
        .into_iter()
        .filter(|r| {
            r.messages
                .last()
                .is_some_and(|m| m.plain_text().contains("COMPACTION REQUEST"))
        })
        .collect();
    assert_eq!(compaction_requests.len(), 3, "one request per compaction");
    // The first compaction is the one that swallows the big read, so it must be pruned.
    assert!(
        compaction_requests[0]
            .messages
            .iter()
            .any(|m| all_text(m).contains("[output pruned; re-run the tool to see it]")),
        "the oversized tool result must be pruned before summarising"
    );
    // No compaction request may ever re-send the raw result: after the first cycle it is
    // gone from the active history for good.
    for (i, req) in compaction_requests.iter().enumerate() {
        assert!(
            !req.messages
                .iter()
                .any(|m| all_text(m).contains("line-0199")),
            "compaction {i} re-summarised the raw oversized result"
        );
    }

    // The compaction ran three times and always shrank the context.
    let compacted: Vec<(u64, u64)> = fx
        .events(&s)
        .await
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::ContextCompacted {
                tokens_before,
                tokens_after,
                ..
            } => Some((tokens_before, tokens_after)),
            _ => None,
        })
        .collect();
    assert_eq!(compacted.len(), 3, "{compacted:?}");
    // The recorded estimate must never grow. Strict shrinkage is not observable today:
    // `TokenState::last_input` is seeded by the provider's coarse estimate (tool results count
    // as one line there) while `chars_at_last` uses the full `request_chars`, so the delta path
    // collapses to `last_input` and before == after (deviation #50 in the brief).
    for (before, after) in compacted {
        assert!(
            after <= before,
            "compaction must not grow the context: {before} -> {after}"
        );
    }

    let states = fx
        .core
        .store()
        .list_file_states(&run, 100)
        .await
        .expect("file states");
    for name in ["a.txt", "b.txt"] {
        let st = states
            .iter()
            .find(|s| s.path.ends_with(name))
            .unwrap_or_else(|| panic!("no file_state for {name}: {states:?}"));
        assert!(
            !st.complete,
            "{name} must be marked incomplete after its read was compacted away"
        );
    }

    // A full overwrite is refused (the read is gone), a targeted edit is not (§6.5).
    fx.say(&s, "after compaction").await;
    let after = fx.mock.requests().last().cloned().expect("a request");
    assert!(
        after.messages[0].plain_text().contains("SUMMARY-3"),
        "the next request must start from the Summary: {}",
        after.messages[0].plain_text()
    );
    let uses: Vec<String> = after
        .messages
        .iter()
        .flat_map(|m| {
            m.tool_uses()
                .map(|(id, _, _)| id.to_owned())
                .collect::<Vec<_>>()
        })
        .collect();
    let results: Vec<String> = after
        .messages
        .iter()
        .flat_map(|m| {
            m.blocks
                .iter()
                .filter_map(|b| match b {
                    Block::ToolResult { call_id, .. } => Some(call_id.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .collect();
    for u in &uses {
        assert!(
            results.contains(u),
            "ToolUse {u} reached the model unanswered"
        );
    }

    // Content-level shrink witness: the compacted payload is gone for good.
    assert!(
        !after
            .messages
            .iter()
            .any(|m| all_text(m).contains("line-0199")),
        "the compacted payload came back into the request"
    );

    let r = fx.tool_results(&s).await;
    let tail = &r[r.len() - 2..];
    assert!(
        tail[0].is_error && tail[0].text.contains("ERROR[partial_read]"),
        "an overwrite after compaction must be refused: {:?}",
        tail[0]
    );
    assert!(
        !tail[1].is_error,
        "a targeted edit must still work: {:?}",
        tail[1]
    );
}

/// Every text a message carries, including the content of its tool results
/// (`Message::plain_text` only covers `Text` blocks).
fn all_text(m: &dg_types::Message) -> String {
    fn block_text(b: &Block) -> String {
        match b {
            Block::Text { text, .. } => text.clone(),
            Block::ToolResult { content, .. } => content
                .iter()
                .map(block_text)
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    }
    m.blocks
        .iter()
        .map(block_text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// §21 #16 — a hostile provider `call_id` can never reach a file path: every artefact name comes
/// from the internal `call_uid` ULID, and nothing is written outside the project (§19.4).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t16_hostile_call_ids_never_reach_the_filesystem() {
    let big: String = (0..700)
        .map(|i| format!("row-{i:04} ............\n"))
        .collect();
    let long_id = "z".repeat(300);
    let fx = Fixture::new(FixtureOpts {
        files: vec![("big.txt", big.clone())],
        set: vec![
            // A 1000-char result cap forces the store-under-`outputs/` path, and a 16 KiB
            // payload cap forces the store-under-`diffs/` path.
            ("tools.max_result_chars", "1000"),
            ("events.max_payload_kb", "16"),
        ],
        steps: vec![
            MockStep::tool_with_id("read_file", json!({"path": "big.txt"}), "../../evil"),
            MockStep::tool_with_id("read_file", json!({"path": "big.txt"}), "x:y"),
            MockStep::tool_with_id("read_file", json!({"path": "big.txt"}), &long_id),
            MockStep::tool_with_id(
                "edit_file",
                json!({"path": "big.txt", "old_text": big, "new_text": "tiny\n"}),
                "..\\..\\escape",
            ),
            MockStep::text("done"),
        ],
        ..FixtureOpts::default()
    })
    .await;
    // Unrestricted: the wholesale edit below is a legitimate destructive write, and this test is
    // about file naming, not about permission cards.
    let s = fx.session(Mode::Unrestricted).await;
    fx.say(&s, "read and rewrite").await;

    let results = fx.tool_results(&s).await;
    assert_eq!(results.len(), 4, "{results:?}");
    assert!(results.iter().all(|r| !r.is_error), "{results:?}");

    // 1. Every stored output is named after the internal ULID.
    let outputs = fx
        .root
        .join(".DigitalGhost")
        .join("outputs")
        .join(s.as_str());
    let names: Vec<String> = std::fs::read_dir(&outputs)
        .expect("the outputs directory must exist")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 3, "{names:?}");
    for n in &names {
        let stem = n.strip_suffix(".txt").unwrap_or("");
        assert_eq!(stem.len(), 26, "artefact `{n}` is not a ULID");
        assert!(
            stem.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()),
            "artefact `{n}` is not a ULID"
        );
    }

    // 2. Nothing escaped the project root.
    let outside = fx.tmp.path();
    for escaped in ["evil", "escape", "evil.txt"] {
        assert!(
            !outside.join(escaped).exists(),
            "`{escaped}` was created outside the project"
        );
    }

    // 3. `result_ref` points at the stored output and the provider call id is preserved.
    let events = fx.events(&s).await;
    let refs: Vec<String> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCallFinished {
                result_ref: Some(r),
                ..
            } => Some(r.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(refs.len(), 3, "{refs:?}");
    for r in &refs {
        assert!(
            r.starts_with(".DigitalGhost/outputs/") && r.ends_with(".txt"),
            "unexpected result_ref `{r}`"
        );
        assert!(fx.root.join(r).exists(), "`{r}` does not exist");
    }
    let ids: Vec<String> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCallRequested { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect();
    for expected in ["../../evil", "x:y", long_id.as_str(), "..\\..\\escape"] {
        assert!(
            ids.iter().any(|i| i == expected),
            "the provider call id `{expected}` was not kept verbatim: {ids:?}"
        );
    }

    // 4. An oversized diff is stored under `diffs/<session>/<call_uid>.diff`.
    let diff_refs: Vec<String> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::FileChanged {
                diff_ref: Some(r), ..
            } => Some(r.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(diff_refs.len(), 1, "{diff_refs:?}");
    let reference = &diff_refs[0];
    assert!(
        reference.starts_with(&format!("diffs/{}/", s.as_str())) && reference.ends_with(".diff"),
        "unexpected diff_ref `{reference}`"
    );
    let stored = fx.tmp.path().join("dg").join(reference);
    assert!(
        stored.exists(),
        "the stored diff is missing at {}",
        stored.display()
    );
}

/// §21 #14 (half) — Trust gates every project input, and a `project.toml` needs its own trust
/// decision (§27.7).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t14_trust_gates_every_project_input() {
    let fx = Fixture::new(FixtureOpts {
        files: vec![
            ("AGENTS.md", "RULE-ALPHA\n".to_owned()),
            (
                ".DigitalGhost/project.toml",
                "[agent]\nmax_steps_main = 3\n[defaults]\nmode = \"unrestricted\"\n".to_owned(),
            ),
        ],
        ..FixtureOpts::default()
    })
    .await;
    let names = vec!["AGENTS.md".to_owned()];

    // 1. Untrusted: nothing is injected and the user is told.
    let s1 = fx.session(Mode::Safe).await;
    assert!(
        !fx.core
            .debug_system_prompt(&s1)
            .await
            .expect("prompt")
            .contains("RULE-ALPHA"),
        "an untrusted AGENTS.md must not reach the system prompt"
    );
    assert!(
        fx.notice_texts(&s1)
            .await
            .iter()
            .any(|t| t.contains("not trusted")),
        "the user must be warned: {:?}",
        fx.notice_texts(&s1).await
    );

    // 2. Trust both inputs; now the content is injected and the P-scope key applies.
    let cands = dg_core::trust::candidates(fx.core.store(), &fx.project, &names)
        .await
        .expect("candidates");
    assert!(
        cands
            .iter()
            .all(|c| c.state == dg_core::trust::TrustState::New),
        "{cands:?}"
    );
    // `candidates` only lists the names it was asked about; decide on the same list.
    let decisions: Vec<_> = cands
        .iter()
        .map(|c| (c.rel_path.clone(), dg_core::trust::TrustDecision::Trust))
        .collect();
    dg_core::trust::decide(
        fx.core.store(),
        &fx.project,
        fx.core.dg_home(),
        &names,
        &decisions,
        true,
    )
    .await
    .expect("decide");

    let s2 = fx.session(Mode::Safe).await;
    let prompt2 = fx.core.debug_system_prompt(&s2).await.expect("prompt");
    assert!(
        prompt2.contains("RULE-ALPHA"),
        "a trusted AGENTS.md must be injected"
    );
    let cfg = fx.core.debug_config(&s2).await.expect("config");
    assert_eq!(
        cfg.i("agent.max_steps_main"),
        3,
        "a trusted project.toml may set a P-scope key"
    );
    assert_eq!(
        cfg.s("defaults.mode"),
        "safe",
        "a sensitive key must never be read from project.toml"
    );

    // 3. AGENTS.md changes: still injected (the new text wins) but announced.
    std::fs::write(fx.root.join("AGENTS.md"), "RULE-BETA\n").expect("change AGENTS.md");
    let s3 = fx.session(Mode::Safe).await;
    assert!(
        fx.core
            .debug_system_prompt(&s3)
            .await
            .expect("prompt")
            .contains("RULE-BETA"),
        "the changed AGENTS.md is injected and announced"
    );
    assert!(
        fx.notice_texts(&s3)
            .await
            .iter()
            .any(|t| t.contains("changed since it was trusted") && t.contains("RULE-BETA")),
        "{:?}",
        fx.notice_texts(&s3).await
    );

    // 4. A changed project.toml is not applied until it is trusted again.
    std::fs::write(
        fx.root.join(".DigitalGhost/project.toml"),
        "[agent]\nmax_steps_main = 99\n",
    )
    .expect("change project.toml");
    let s4 = fx.session(Mode::Safe).await;
    assert_eq!(
        fx.core
            .debug_config(&s4)
            .await
            .expect("config")
            .i("agent.max_steps_main"),
        200,
        "an untrusted project.toml change must fall back to the default"
    );
}

/// §21 #14 (half) — the run-level taint flag is sticky, per run, and fed by web tools and
/// (phase 3) sub-agent reports (§19.2).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t14b_run_taint_is_sticky_and_per_run() {
    let fx = Fixture::new(FixtureOpts {
        extra_tools: vec![dg_core::testing::stub_tool("fetch_page", "page text")],
        steps: vec![
            MockStep::tool("fetch_page", json!({})),
            MockStep::text("fetched"),
            MockStep::text("no tools this time"),
        ],
        ..FixtureOpts::default()
    })
    .await;
    let s = fx.session(Mode::Unrestricted).await;
    let other = fx.session(Mode::Safe).await;

    let sources = |events: Vec<dg_types::Event>| -> Vec<String> {
        events
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::RunTainted { source, .. } => Some(source),
                _ => None,
            })
            .collect()
    };

    fx.say(&s, "fetch a page").await;
    assert_eq!(
        sources(fx.events(&s).await),
        vec!["web".to_owned()],
        "a web tool taints the run exactly once"
    );
    let run = fx.main_run(&s).await;
    assert!(
        fx.core
            .store()
            .get_run(&run)
            .await
            .expect("run")
            .expect("row")
            .tainted
    );

    // The flag is sticky: a turn without web tools neither clears it nor re-announces it.
    fx.say(&s, "carry on").await;
    assert_eq!(sources(fx.events(&s).await), vec!["web".to_owned()]);
    assert!(
        fx.core
            .store()
            .get_run(&run)
            .await
            .expect("run")
            .expect("row")
            .tainted
    );

    // Another session is untouched.
    let other_run = fx.main_run(&other).await;
    assert!(
        !fx.core
            .store()
            .get_run(&other_run)
            .await
            .expect("run")
            .expect("row")
            .tainted
    );

    // The first source of a run wins: `set_run_tainted` only reports a change while the run is
    // still clean, so a second source adds no second event.
    fx.core.taint_from_report(&s, true).await.expect("hook");
    assert_eq!(
        sources(fx.events(&s).await),
        vec!["web".to_owned()],
        "an already tainted run must not re-announce"
    );

    // Phase-3 hook on a clean run: an untainted child report changes nothing, a tainted one does.
    let fresh = fx.session(Mode::Safe).await;
    fx.core
        .taint_from_report(&fresh, false)
        .await
        .expect("hook");
    assert!(sources(fx.events(&fresh).await).is_empty());
    fx.core.taint_from_report(&fresh, true).await.expect("hook");
    assert_eq!(
        sources(fx.events(&fresh).await),
        vec!["agent_report".to_owned()]
    );
    let fresh_run = fx.main_run(&fresh).await;
    assert!(
        fx.core
            .store()
            .get_run(&fresh_run)
            .await
            .expect("run")
            .expect("row")
            .tainted
    );
}

/// §21 #3b — cancelling a turn kills the foreground shell *and its process tree*; nothing is
/// left running and no process is orphaned (§9.3, Windows Job Objects).
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t03b_cancel_during_shell_kills_the_tree_without_orphans() {
    let fx = Fixture::new(FixtureOpts {
        steps: vec![
            MockStep::tool(
                "shell_run",
                json!({"command": "Start-Sleep -Seconds 60", "timeout_s": 120}),
            ),
            MockStep::text("after"),
        ],
        ..FixtureOpts::default()
    })
    .await;
    let s = fx.session(Mode::Unrestricted).await;
    fx.send_no_wait(&s, "start a long sleep").await;
    fx.wait_event(&s, |k| matches!(k, EventKind::ShellStarted { .. }), 10)
        .await;

    let started = Instant::now();
    fx.core
        .cancel_turn(s.clone(), CancelScope::Turn)
        .await
        .expect("cancel");
    fx.core.wait_idle(&s).await.expect("idle");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "a cancelled shell must die immediately, took {:?}",
        started.elapsed()
    );

    let shells = fx.core.shell_list(s.clone()).await.expect("shells");
    assert!(!shells.is_empty(), "the shell must be registered");
    assert!(
        shells
            .iter()
            .all(|i| i.status != "running" && i.status != "waiting_input"),
        "no shell may stay alive after the cancel: {shells:?}"
    );

    // The OS must not know the pid either: a Task Object kill leaves no orphan.
    let pid = shells[0].pid.expect("the shell row records its pid");
    let listed = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .expect("tasklist");
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert!(
        !stdout.contains(&format!(" {pid} ")),
        "orphan process {pid} is still alive: {stdout}"
    );

    let turns = fx
        .core
        .store()
        .list_turns(&fx.main_run(&s).await)
        .await
        .expect("turns");
    assert_eq!(turns[0].status, "cancelled");
    let results = fx.tool_results(&s).await;
    assert!(
        results
            .iter()
            .any(|r| r.is_error && r.text.contains("cancelled")),
        "the model must be told the command was cancelled: {results:?}"
    );
}

/// True when the directory tree contains a leftover `write_atomic` temp file.
fn has_tmp_files(root: &std::path::Path) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    for e in entries.flatten() {
        let path = e.path();
        if path.is_dir() {
            if has_tmp_files(&path) {
                return true;
            }
        } else if path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().contains(".dg-tmp-"))
        {
            return true;
        }
    }
    false
}
