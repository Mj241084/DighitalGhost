//! Shared test fixtures: an in-memory store, scripted mock providers and event sinks.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dg_providers::{ProviderSettings, stream};
use dg_store::{ChainStep, EndpointRow, ModelRow, Store};
use dg_types::{
    BoxStream, ChatRequest, Endpoint, EndpointId, ErrorClass, EventKind, EventSink, KeyId,
    ModelError, ModelId, Protocol, RemoteModel, RunId, SessionId, StreamEvent, TurnId, new_ulid,
};
use tokio_util::sync::CancellationToken;

/// One scripted provider reaction.
pub enum Script {
    /// Emit these events.
    Events(Vec<StreamEvent>),
    /// Fail the call before streaming.
    Fail(ModelError),
    /// Stream that never yields.
    Hang,
}

/// Scripted [`dg_types::Provider`] for executor tests (§20.4).
pub struct MockProvider {
    protocol: Protocol,
    scripts: Mutex<VecDeque<Script>>,
    requests: Mutex<Vec<ChatRequest>>,
}

impl MockProvider {
    /// Creates a mock for a protocol with the given script sequence.
    #[must_use]
    pub fn new(protocol: Protocol, scripts: Vec<Script>) -> Self {
        Self {
            protocol,
            scripts: Mutex::new(scripts.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// Number of `stream` calls seen so far.
    #[must_use]
    pub fn call_count(&self) -> usize {
        self.requests.lock().expect("requests poisoned").len()
    }
}

#[async_trait]
impl dg_types::Provider for MockProvider {
    fn protocol(&self) -> Protocol {
        self.protocol
    }

    async fn list_models(
        &self,
        _ep: &Endpoint,
        _key: &str,
    ) -> Result<Vec<RemoteModel>, ModelError> {
        Ok(Vec::new())
    }

    async fn stream(
        &self,
        _ep: &Endpoint,
        _key: &str,
        req: ChatRequest,
        _cancel: CancellationToken,
    ) -> Result<BoxStream<StreamEvent>, ModelError> {
        self.requests.lock().expect("requests poisoned").push(req);
        match self.scripts.lock().expect("scripts poisoned").pop_front() {
            Some(Script::Events(events)) => Ok(stream::scripted_stream(
                events.into_iter().map(Ok).collect(),
            )),
            Some(Script::Fail(err)) => Err(err),
            Some(Script::Hang) => Ok(stream::pending_stream()),
            None => Err(ModelError::new(
                ErrorClass::Unknown,
                "mock provider ran out of scripted responses",
            )),
        }
    }
}

/// Event sink that records everything it receives.
#[derive(Default)]
pub struct TestSink {
    events: Mutex<Vec<EventKind>>,
}

impl TestSink {
    /// All events received so far.
    #[must_use]
    pub fn kinds(&self) -> Vec<EventKind> {
        self.events.lock().expect("events poisoned").clone()
    }

    /// Counts events matching a predicate.
    #[must_use]
    pub fn count(&self, predicate: impl Fn(&EventKind) -> bool) -> usize {
        self.kinds().iter().filter(|kind| predicate(kind)).count()
    }
}

impl EventSink for TestSink {
    fn emit(
        &self,
        _session_id: &SessionId,
        _run_id: Option<&RunId>,
        _turn_id: Option<&TurnId>,
        kind: EventKind,
    ) {
        self.events.lock().expect("events poisoned").push(kind);
    }
}

/// Delta sink that counts forwarded deltas.
#[derive(Default)]
pub struct TestDeltas {
    count: Mutex<usize>,
}

impl TestDeltas {
    /// Number of forwarded deltas.
    #[must_use]
    pub fn count(&self) -> usize {
        *self.count.lock().expect("deltas poisoned")
    }
}

impl dg_types::event::DeltaSink for TestDeltas {
    fn on_delta(&self, _call_id: &str, _event: &StreamEvent) {
        *self.count.lock().expect("deltas poisoned") += 1;
    }
}

/// Test store rooted in a temporary directory.
pub struct TestEnv {
    pub store: Store,
    /// Kept alive so `DG_HOME` (backups, snapshots) lives as long as the store.
    pub _dir: tempfile::TempDir,
    pub session_id: SessionId,
    pub run_id: RunId,
    pub turn_id: TurnId,
}

impl TestEnv {
    /// Opens an in-memory database with one project and one main run.
    pub async fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open_in_memory(dir.path(), 5, 64).expect("store");
        let path = dir.path().to_str().expect("path").to_owned();
        let path_key = path.to_lowercase();
        let project = store
            .upsert_project("test".to_owned(), path, path_key)
            .await
            .expect("project");
        let session = store
            .create_session(
                &project.id,
                Some("main".to_owned()),
                dg_types::Mode::Safe,
                None,
                None,
            )
            .await
            .expect("session");
        let session_id = session.id;
        let run = store
            .get_main_run(&session_id)
            .await
            .expect("main run")
            .expect("main run exists");
        Self {
            store,
            _dir: dir,
            session_id,
            run_id: run.id,
            turn_id: TurnId::new(new_ulid()),
        }
    }
}

/// Inserts an endpoint row with default quirks.
pub async fn add_endpoint(
    env: &TestEnv,
    name: &str,
    protocol: Protocol,
    base_url: &str,
) -> EndpointId {
    add_endpoint_with_quirks(env, name, protocol, base_url, "{}").await
}

/// Inserts an endpoint row with explicit `quirks_json`.
pub async fn add_endpoint_with_quirks(
    env: &TestEnv,
    name: &str,
    protocol: Protocol,
    base_url: &str,
    quirks_json: &str,
) -> EndpointId {
    let id = EndpointId::new(new_ulid());
    env.store
        .upsert_endpoint(EndpointRow {
            id: id.clone(),
            name: name.to_owned(),
            protocol: protocol.as_str().to_owned(),
            base_url: base_url.to_owned(),
            headers_json: "{}".to_owned(),
            quirks_json: quirks_json.to_owned(),
            enabled: true,
            created_at: dg_types::now_ms(),
        })
        .await
        .expect("endpoint");
    id
}

/// Adds a key plus its secret and returns the key id.
pub async fn add_key(env: &TestEnv, endpoint_id: &EndpointId, label: &str) -> KeyId {
    let secret_id = new_ulid();
    env.store
        .put_secret(secret_id.clone(), format!("sk-{label}"))
        .await
        .expect("secret");
    env.store
        .insert_endpoint_key(endpoint_id, label, &secret_id)
        .await
        .expect("key")
        .id
}

/// Adds a model row with prices.
pub async fn add_model(
    env: &TestEnv,
    endpoint_id: &EndpointId,
    remote_id: &str,
    price_in: Option<f64>,
    price_out: Option<f64>,
) -> ModelId {
    let id = ModelId::new(new_ulid());
    env.store
        .upsert_model(ModelRow {
            id: id.clone(),
            endpoint_id: endpoint_id.clone(),
            remote_id: remote_id.to_owned(),
            display_name: None,
            context_window: Some(200_000),
            max_output: Some(8192),
            supports_tools: true,
            supports_vision: false,
            supports_reasoning: true,
            effort_levels_json: None,
            effort_map_json: None,
            price_in,
            price_out,
            price_cache_read: Some(0.1),
            price_cache_write: None,
            hidden: false,
            overrides_json: "{}".to_owned(),
            fetched_at: None,
        })
        .await
        .expect("model");
    id
}

/// Sets a one-step chain for a profile.
pub async fn set_single_step_chain(
    env: &TestEnv,
    profile: &str,
    model_id: &ModelId,
    max_failures: u32,
) {
    env.store
        .set_chain(
            profile,
            vec![ChainStep {
                profile: profile.to_owned(),
                position: 0,
                model_id: model_id.clone(),
                effort: None,
                key_ids_json: None,
                max_failures,
                timeout_s: None,
                params_json: "{}".to_owned(),
            }],
        )
        .await
        .expect("chain");
}

/// Call context for the executor.
pub fn call_ctx(
    env: &TestEnv,
    sink: Arc<TestSink>,
    cancel: CancellationToken,
) -> dg_types::CallCtx {
    dg_types::CallCtx {
        session_id: env.session_id.clone(),
        run_id: env.run_id.clone(),
        turn_id: Some(env.turn_id.clone()),
        profile: "general".to_owned(),
        call_id: "call_test".to_owned(),
        cancel,
        timeout_s: None,
        events: sink,
        deltas: None,
        is_main: false,
    }
}

/// Fast settings: no real backoff or long probes.
#[must_use]
pub fn fast_settings() -> ProviderSettings {
    ProviderSettings {
        backoff_base_ms: 1,
        backoff_cap_s: 1,
        backoff_jitter: 0.0,
        probe_min_s: 1,
        probe_max_s: 1,
        key_cooldown_429_s: 1,
        ..ProviderSettings::default()
    }
}

/// Placeholder to keep the scripted-success shape in one place.
#[must_use]
pub fn success_events(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.to_owned()),
        StreamEvent::Usage(dg_types::RawUsage {
            input_uncached: 100,
            cache_read: 50,
            cache_write: 0,
            output: 20,
            reasoning: 5,
        }),
        StreamEvent::Done {
            stop: dg_types::StopReason::EndTurn,
        },
    ]
}
