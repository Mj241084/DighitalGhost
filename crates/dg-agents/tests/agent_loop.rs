//! Internal agent-loop tests (M4, §6.1–§6.3).
//!
//! The whole loop runs against the real `ToolRegistry`, the real permission engine
//! and a scripted provider behind the real `ModelExecutor` — no `dg-core` needed.

mod common;

use common::Fixture;
use dg_agents::runtime::AgentSettings;
use dg_providers::mock::{MockEvent, MockStep};
use dg_types::EventKind;
use serde_json::json;

fn settings_with(mut f: impl FnMut(&mut AgentSettings)) -> AgentSettings {
    let mut s = AgentSettings::default();
    f(&mut s);
    s
}

/// §6.3: parallel tools keep the model's call order in the persisted ToolResults.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_tool_results_keep_the_call_order() {
    let fx = Fixture::new(
        vec![
            MockStep::tools(vec![
                ("read_file", json!({"path": "a.txt"})),
                ("read_file", json!({"path": "b.txt"})),
                ("read_file", json!({"path": "c.txt"})),
            ]),
            MockStep::text("done"),
        ],
        vec![
            ("a.txt", "AAA-only\n".to_owned()),
            ("b.txt", "BBB-only\n".to_owned()),
            ("c.txt", "CCC-only\n".to_owned()),
        ],
        vec![],
        AgentSettings::default(),
    )
    .await;

    fx.say("read all three").await;

    let results = fx.tool_results().await;
    assert_eq!(results.len(), 3, "{results:?}");
    assert!(results.iter().all(|r| !r.is_error), "{results:?}");
    assert!(results[0].text.contains("AAA-only"), "{:?}", results[0]);
    assert!(results[1].text.contains("BBB-only"), "{:?}", results[1]);
    assert!(results[2].text.contains("CCC-only"), "{:?}", results[2]);
}

/// §20.4: a streamed tool call whose arguments are not valid JSON must come back
/// as `tool_args_invalid`, and the turn must survive it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invalid_tool_arguments_become_tool_args_invalid() {
    let fx = Fixture::new(
        vec![
            MockStep {
                events: vec![MockEvent::ToolRaw {
                    name: "read_file".to_owned(),
                    raw_args: "{\"path\": \"a.txt\"".to_owned(),
                }],
                ..MockStep::default()
            },
            MockStep::text("recovered"),
        ],
        vec![("a.txt", "A\n".to_owned())],
        vec![],
        AgentSettings::default(),
    )
    .await;

    fx.say("read it").await;

    let results = fx.tool_results().await;
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(results[0].is_error, "{results:?}");
    assert!(
        results[0].text.contains("ERROR[tool_args_invalid]"),
        "{:?}",
        results[0]
    );
    assert_eq!(fx.turns().await[0].status, "done");
    // The model answered again after the invalid call.
    assert_eq!(fx.mock.requests().len(), 2);
}

/// §6.6: an empty model response is retried once; a second empty one ends the turn
/// with a warning Notice instead of looping.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_empty_responses_end_the_turn_with_a_notice() {
    let fx = Fixture::new(
        vec![
            MockStep::default(),
            MockStep::default(),
            MockStep::text("never reached"),
        ],
        vec![],
        vec![],
        settings_with(|s| s.empty_response_retries = 1),
    )
    .await;

    fx.say("hello").await;

    let notices = fx.sink.notices();
    assert!(
        notices.iter().any(|n| n.contains("empty response twice")),
        "{notices:?}"
    );
    assert_eq!(fx.turns().await[0].status, "done");
    assert!(!fx.sink.has("error"), "{:?}", fx.sink.kinds());
    // Exactly two model calls: the retry plus the final empty one.
    assert_eq!(fx.mock.requests().len(), 2);
}

/// §6.1: hitting `max_steps_main` stops the turn with a Notice (a new user message
/// continues it) instead of running forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn max_steps_stops_the_turn_with_a_notice() {
    let fx = Fixture::new(
        vec![
            MockStep::tool("list_dir", json!({"path": "."})),
            MockStep::tool("list_dir", json!({"path": "."})),
            MockStep::tool("list_dir", json!({"path": "."})),
            MockStep::text("unreachable"),
        ],
        vec![],
        vec![],
        settings_with(|s| s.max_steps_main = 2),
    )
    .await;
    fx.say("keep going").await;

    let notices = fx.sink.notices();
    assert!(
        notices
            .iter()
            .any(|n| n.contains("Reached the step limit (2)")),
        "{notices:?}"
    );
    let turns = fx.turns().await;
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, "done");
    assert_eq!(turns[0].steps, 2);
    // Both tool calls ran, the third step was never requested.
    assert_eq!(fx.mock.requests().len(), 2);
    assert_eq!(fx.tool_results().await.len(), 2);
}

/// §8.2: `tools.parallel_max` groups only `Parallel` tools; a `Serial` tool between
/// them is not batched (the observable contract is: every call still gets a result).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn serial_tools_between_parallel_ones_still_all_run() {
    let fx = Fixture::new(
        vec![
            MockStep::tools(vec![
                ("read_file", json!({"path": "a.txt"})),
                (
                    "write_file",
                    json!({"path": "b.txt", "content": "written\n"}),
                ),
                ("read_file", json!({"path": "a.txt"})),
            ]),
            MockStep::text("done"),
        ],
        vec![("a.txt", "A\n".to_owned())],
        vec![],
        settings_with(|s| s.max_steps_main = 4),
    )
    .await;

    fx.say("read, write, read").await;

    let results = fx.tool_results().await;
    assert_eq!(results.len(), 3, "{results:?}");
    assert!(results.iter().all(|r| !r.is_error), "{results:?}");
    assert_eq!(
        std::fs::read_to_string(fx.root.join("b.txt")).expect("b.txt"),
        "written\n"
    );
}

/// §6.1: the turn is recorded with its step count and the run returns to `idle`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_is_recorded_and_the_run_returns_to_idle() {
    let fx = Fixture::new(
        vec![MockStep::text("hi there")],
        vec![],
        vec![],
        AgentSettings::default(),
    )
    .await;
    fx.say("hello").await;

    let turns = fx.turns().await;
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, "done");
    assert_eq!(turns[0].steps, 1);
    assert!(fx.sink.has("turn_started"));
    assert!(fx.sink.has("turn_finished"));
    assert!(fx.sink.has("usage_recorded"));
    assert_eq!(
        fx.store
            .get_run(&fx.run)
            .await
            .expect("run")
            .expect("run row")
            .status,
        "idle"
    );
}

/// §6.6: a message queued while a turn runs starts a second turn afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_arriving_mid_turn_runs_as_a_new_turn() {
    let fx = Fixture::new(
        vec![
            MockStep::text("first").with(MockEvent::DelayMs(250)),
            MockStep::text("second"),
        ],
        vec![],
        vec![],
        AgentSettings::default(),
    )
    .await;

    fx.submit_user("one").await;
    // Send the second message only once the first call is streaming: it must be
    // queued (the run is busy) and start a second turn afterwards (§6.6).
    fx.wait_event(|k| matches!(k, EventKind::ModelCallStarted { .. }), 10)
        .await
        .expect("the first model call must start");
    fx.submit_user("two").await;
    fx.rt.wait_idle().await;

    let kinds = fx.sink.kinds();
    assert_eq!(
        kinds.iter().filter(|k| *k == "turn_started").count(),
        2,
        "{kinds:?}"
    );
    assert_eq!(
        kinds.iter().filter(|k| *k == "turn_finished").count(),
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
