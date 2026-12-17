//! Executor tests: retry, fallback, key health, learned drops, usage recording and
//! cancellation (§7.6, §24.2, §24.3) using a scripted mock provider (§20.4).

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{
    MockProvider, Script, TestDeltas, TestEnv, TestSink, add_endpoint, add_key, add_model,
    call_ctx, fast_settings, set_single_step_chain, success_events,
};
use dg_providers::{ModelExecutor, ProviderRegistry};
use dg_store::ChainStep;
use dg_types::{
    CallTarget, ChatRequest, ErrorClass, EventKind, ModelCaller, ModelError, Protocol, StopReason,
    StreamEvent,
};
use tokio_util::sync::CancellationToken;

fn executor_with(env: &TestEnv, provider: Arc<MockProvider>) -> ModelExecutor {
    let mut registry = ProviderRegistry::new();
    registry.insert(provider);
    ModelExecutor::with_registry(env.store.clone(), fast_settings(), registry)
}

fn profile_request() -> ChatRequest {
    ChatRequest::new("placeholder")
}

#[tokio::test]
async fn transient_overload_is_retried_then_succeeds() {
    let env = TestEnv::new().await;
    let endpoint = add_endpoint(&env, "mock", Protocol::OpenaiChat, "http://127.0.0.1:9/").await;
    add_key(&env, &endpoint, "primary").await;
    let model = add_model(&env, &endpoint, "mock-model", Some(1.0), Some(2.0)).await;
    set_single_step_chain(&env, "general", &model, 3).await;

    let provider = Arc::new(MockProvider::new(
        Protocol::OpenaiChat,
        vec![
            Script::Fail(ModelError::new(ErrorClass::Overloaded, "503 upstream")),
            Script::Events(success_events("hello from the second attempt")),
        ],
    ));
    let executor = executor_with(&env, Arc::clone(&provider));
    let sink = Arc::new(TestSink::default());
    let ctx = call_ctx(&env, Arc::clone(&sink), CancellationToken::new());

    let response = executor
        .call(
            CallTarget::Profile("general".to_owned()),
            profile_request(),
            ctx,
        )
        .await
        .expect("second attempt succeeds");

    assert_eq!(response.text, "hello from the second attempt");
    assert_eq!(response.stop, StopReason::EndTurn);
    assert_eq!(provider.call_count(), 2);

    // Event stream: two starts (attempt 1 and 2), one finished-ok, one usage row.
    let starts: Vec<u32> = sink
        .kinds()
        .into_iter()
        .filter_map(|kind| match kind {
            EventKind::ModelCallStarted { attempt, .. } => Some(attempt),
            _ => None,
        })
        .collect();
    assert_eq!(starts, vec![1, 2]);
    assert_eq!(
        sink.count(|kind| matches!(kind, EventKind::ModelCallFinished { ok: true, .. })),
        1
    );
    assert_eq!(
        sink.count(|kind| matches!(kind, EventKind::UsageRecorded { .. })),
        1
    );

    // Both attempts are recorded in `usage`: one failure, one success.
    let rows = env
        .store
        .list_usage(dg_types::UsageQuery {
            session_id: Some(env.session_id.to_string()),
            ..Default::default()
        })
        .await
        .expect("usage rows");
    assert_eq!(rows.len(), 2);
    let failed = rows.iter().find(|row| !row.ok).expect("failure row");
    assert_eq!(failed.error_class.as_deref(), Some("overloaded"));
    let ok = rows.iter().find(|row| row.ok).expect("success row");
    assert_eq!(ok.usage.input_uncached, 100);
    assert_eq!(ok.usage.cache_read, 50);
    // 100*1.0 + 50*0.1 (cache read price) + 20*2.0, per 1M tokens (§7.5).
    let expected = (100.0 * 1.0 + 50.0 * 0.1 + 20.0 * 2.0) / 1_000_000.0;
    assert!((ok.cost_usd.expect("cost") - expected).abs() < 1e-12);
    assert!(!ok.estimated);
}

#[tokio::test]
async fn exhausted_step_switches_to_the_next_chain_step() {
    let env = TestEnv::new().await;
    let first_endpoint =
        add_endpoint(&env, "first", Protocol::OpenaiChat, "http://127.0.0.1:9/").await;
    let second_endpoint =
        add_endpoint(&env, "second", Protocol::OpenaiChat, "http://127.0.0.1:8/").await;
    add_key(&env, &first_endpoint, "k1").await;
    add_key(&env, &second_endpoint, "k2").await;
    let first_model = add_model(&env, &first_endpoint, "model-a", None, None).await;
    let second_model = add_model(&env, &second_endpoint, "model-b", None, None).await;
    env.store
        .set_chain(
            "general",
            vec![
                ChainStep {
                    profile: "general".to_owned(),
                    position: 0,
                    model_id: first_model.clone(),
                    effort: None,
                    key_ids_json: None,
                    max_failures: 2,
                    timeout_s: None,
                    params_json: "{}".to_owned(),
                },
                ChainStep {
                    profile: "general".to_owned(),
                    position: 1,
                    model_id: second_model.clone(),
                    effort: None,
                    key_ids_json: None,
                    max_failures: 2,
                    timeout_s: None,
                    params_json: "{}".to_owned(),
                },
            ],
        )
        .await
        .expect("chain");

    let provider = Arc::new(MockProvider::new(
        Protocol::OpenaiChat,
        vec![
            Script::Fail(ModelError::new(ErrorClass::Overloaded, "503 upstream")),
            Script::Fail(ModelError::new(ErrorClass::Overloaded, "503 upstream")),
            Script::Events(success_events("served by the fallback step")),
        ],
    ));
    let executor = executor_with(&env, Arc::clone(&provider));
    let sink = Arc::new(TestSink::default());
    let ctx = call_ctx(&env, Arc::clone(&sink), CancellationToken::new());

    let response = executor
        .call(
            CallTarget::Profile("general".to_owned()),
            profile_request(),
            ctx,
        )
        .await
        .expect("fallback step answers");

    assert_eq!(response.text, "served by the fallback step");
    assert_eq!(response.model_id.as_ref(), Some(&second_model));
    assert_eq!(
        provider.call_count(),
        3,
        "two attempts on step 1, one on step 2"
    );
    assert_eq!(
        sink.count(|kind| matches!(kind, EventKind::FallbackSwitched { .. })),
        1,
        "one fallback switch is announced"
    );
    // Transient overloads never affect key health (§24.2).
    let first_keys = env
        .store
        .list_endpoint_keys(&first_endpoint)
        .await
        .expect("keys");
    assert_eq!(first_keys[0].status, "ok");
}

#[tokio::test]
async fn auth_error_invalidates_the_key_and_the_next_key_is_used() {
    let env = TestEnv::new().await;
    let endpoint = add_endpoint(&env, "mock", Protocol::Anthropic, "http://127.0.0.1:9/").await;
    let first_key = add_key(&env, &endpoint, "first").await;
    let second_key = add_key(&env, &endpoint, "second").await;
    let model = add_model(&env, &endpoint, "claude-mock", None, None).await;
    set_single_step_chain(&env, "general", &model, 3).await;

    let provider = Arc::new(MockProvider::new(
        Protocol::Anthropic,
        vec![
            Script::Fail(ModelError::new(ErrorClass::Auth, "invalid api key").with_status(401)),
            Script::Events(success_events("authorised")),
        ],
    ));
    let executor = executor_with(&env, Arc::clone(&provider));
    let sink = Arc::new(TestSink::default());
    let ctx = call_ctx(&env, Arc::clone(&sink), CancellationToken::new());

    let response = executor
        .call(
            CallTarget::Profile("general".to_owned()),
            profile_request(),
            ctx,
        )
        .await
        .expect("second key works");
    assert_eq!(response.text, "authorised");

    let keys = env.store.list_endpoint_keys(&endpoint).await.expect("keys");
    let invalid = keys
        .iter()
        .find(|key| key.id == first_key)
        .expect("first key row");
    assert_eq!(invalid.status, "invalid");
    let healthy = keys
        .iter()
        .find(|key| key.id == second_key)
        .expect("second key row");
    assert_eq!(healthy.status, "ok");
}

#[tokio::test]
async fn context_length_is_terminal_and_not_retried() {
    let env = TestEnv::new().await;
    let endpoint = add_endpoint(&env, "mock", Protocol::OpenaiChat, "http://127.0.0.1:9/").await;
    add_key(&env, &endpoint, "primary").await;
    let model = add_model(&env, &endpoint, "mock-model", None, None).await;
    set_single_step_chain(&env, "general", &model, 5).await;

    let provider = Arc::new(MockProvider::new(
        Protocol::OpenaiChat,
        vec![
            Script::Fail(ModelError::new(
                ErrorClass::ContextLength,
                "context length exceeded",
            )),
            Script::Events(success_events("should never be reached")),
        ],
    ));
    let executor = executor_with(&env, Arc::clone(&provider));
    let sink = Arc::new(TestSink::default());
    let ctx = call_ctx(&env, Arc::clone(&sink), CancellationToken::new());

    let error = executor
        .call(
            CallTarget::Profile("general".to_owned()),
            profile_request(),
            ctx,
        )
        .await
        .expect_err("context overflow is terminal");
    assert_eq!(error.class, ErrorClass::ContextLength);
    assert_eq!(provider.call_count(), 1, "no retry for context overflow");
    assert_eq!(
        sink.count(|kind| matches!(kind, EventKind::FallbackSwitched { .. })),
        0
    );
}

#[tokio::test]
async fn rejected_parameter_is_learned_and_the_request_retried() {
    let env = TestEnv::new().await;
    let endpoint = add_endpoint(&env, "mock", Protocol::OpenaiChat, "http://127.0.0.1:9/").await;
    add_key(&env, &endpoint, "primary").await;
    let model = add_model(&env, &endpoint, "mock-model", None, None).await;
    set_single_step_chain(&env, "general", &model, 3).await;

    let provider = Arc::new(MockProvider::new(
        Protocol::OpenaiChat,
        vec![
            Script::Fail(
                ModelError::new(
                    ErrorClass::BadRequest,
                    "Unsupported parameter: 'temperature'",
                )
                .with_status(400)
                .with_rejected_param("temperature"),
            ),
            Script::Events(success_events("ok after dropping the parameter")),
        ],
    ));
    let executor = executor_with(&env, Arc::clone(&provider));
    let sink = Arc::new(TestSink::default());
    let ctx = call_ctx(&env, Arc::clone(&sink), CancellationToken::new());

    let response = executor
        .call(
            CallTarget::Profile("general".to_owned()),
            profile_request(),
            ctx,
        )
        .await
        .expect("retried without the parameter");
    assert_eq!(response.text, "ok after dropping the parameter");

    let row = env
        .store
        .get_endpoint(&endpoint)
        .await
        .expect("endpoint")
        .expect("row");
    let quirks: dg_types::Quirks = serde_json::from_str(&row.quirks_json).expect("quirks");
    assert_eq!(quirks.learned_drop, vec!["temperature".to_owned()]);
}

#[tokio::test]
async fn waiting_network_is_entered_when_the_endpoint_is_unreachable() {
    let env = TestEnv::new().await;
    // Port 9 (discard) is closed on the test host: every attempt fails at connect.
    let endpoint = add_endpoint(&env, "offline", Protocol::OpenaiChat, "http://127.0.0.1:9/").await;
    add_key(&env, &endpoint, "primary").await;
    let model = add_model(&env, &endpoint, "mock-model", None, None).await;
    set_single_step_chain(&env, "general", &model, 2).await;

    let mut settings = fast_settings();
    settings.circuit_failures = 1;
    settings.net_proxy = "none".to_owned();
    let provider = Arc::new(MockProvider::new(
        Protocol::OpenaiChat,
        vec![
            Script::Fail(ModelError::new(ErrorClass::Network, "connection refused")),
            Script::Fail(ModelError::new(ErrorClass::Network, "connection refused")),
            Script::Fail(ModelError::new(ErrorClass::Network, "connection refused")),
        ],
    ));
    let mut registry = ProviderRegistry::new();
    registry.insert(provider);
    let executor = ModelExecutor::with_registry(env.store.clone(), settings, registry);

    let sink = Arc::new(TestSink::default());
    let cancel = CancellationToken::new();
    let ctx = call_ctx(&env, Arc::clone(&sink), cancel.clone());
    // Cancel shortly after `waiting_network` starts probing.
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        cancel.cancel();
    });

    let error = executor
        .call(
            CallTarget::Profile("general".to_owned()),
            profile_request(),
            ctx,
        )
        .await
        .expect_err("waiting for network ends in cancellation");
    assert_eq!(error.class, ErrorClass::Cancelled);

    let opened =
        sink.count(|kind| matches!(kind, EventKind::NetworkState { state, .. } if state == "open"));
    assert_eq!(opened, 1, "waiting_network announces the offline state");
    assert!(executor.endpoint_offline(endpoint.as_str()));
}

#[tokio::test]
async fn cancellation_during_a_call_returns_cancelled() {
    let env = TestEnv::new().await;
    let endpoint = add_endpoint(&env, "mock", Protocol::OpenaiChat, "http://127.0.0.1:9/").await;
    add_key(&env, &endpoint, "primary").await;
    let model = add_model(&env, &endpoint, "mock-model", None, None).await;
    set_single_step_chain(&env, "general", &model, 3).await;

    let provider = Arc::new(MockProvider::new(
        Protocol::OpenaiChat,
        vec![Script::Hang, Script::Hang],
    ));
    let executor = executor_with(&env, Arc::clone(&provider));
    let sink = Arc::new(TestSink::default());
    let cancel = CancellationToken::new();
    let ctx = call_ctx(&env, Arc::clone(&sink), cancel.clone());
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel.cancel();
    });

    let error = executor
        .call(
            CallTarget::Profile("general".to_owned()),
            profile_request(),
            ctx,
        )
        .await
        .expect_err("cancelled");
    assert_eq!(error.class, ErrorClass::Cancelled);
    assert_eq!(
        sink.count(|kind| matches!(kind, EventKind::ModelCallFinished { ok: false, .. })),
        1
    );
}

#[tokio::test]
async fn deltas_are_forwarded_to_the_delta_sink() {
    let env = TestEnv::new().await;
    let endpoint = add_endpoint(&env, "mock", Protocol::OpenaiChat, "http://127.0.0.1:9/").await;
    add_key(&env, &endpoint, "primary").await;
    let model = add_model(&env, &endpoint, "mock-model", None, None).await;
    set_single_step_chain(&env, "general", &model, 3).await;

    let provider = Arc::new(MockProvider::new(
        Protocol::OpenaiChat,
        vec![Script::Events(vec![
            StreamEvent::TextDelta("hel".to_owned()),
            StreamEvent::TextDelta("lo".to_owned()),
            StreamEvent::Done {
                stop: StopReason::EndTurn,
            },
        ])],
    ));
    let executor = executor_with(&env, Arc::clone(&provider));
    let sink = Arc::new(TestSink::default());
    let deltas = Arc::new(TestDeltas::default());
    let mut ctx = call_ctx(&env, Arc::clone(&sink), CancellationToken::new());
    ctx.deltas = Some(deltas.clone());

    let response = executor
        .call(
            CallTarget::Profile("general".to_owned()),
            profile_request(),
            ctx,
        )
        .await
        .expect("ok");
    assert_eq!(response.text, "hello");
    assert_eq!(
        deltas.count(),
        3,
        "each stream event is forwarded as a delta"
    );
    // No usage from the provider: the estimate is recorded with `estimated = 1`.
    let rows = env
        .store
        .list_usage(dg_types::UsageQuery {
            session_id: Some(env.session_id.to_string()),
            ..Default::default()
        })
        .await
        .expect("usage rows");
    assert_eq!(rows.len(), 1);
    assert!(rows[0].estimated);
    assert_eq!(rows[0].cost_usd, None, "no prices configured");
}
