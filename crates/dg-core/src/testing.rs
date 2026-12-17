//! Test fixture: a fully wired [`Core`] with a scripted provider (§20.4, §21 #1).
//!
//! Enabled by the `testing` feature so `dg-cli --mock` and the acceptance tests can
//! use the same wiring as production without duplicating it.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dg_providers::mock::{MockProvider, MockStep};
use dg_store::{EndpointRow, ModelRow, Project};
use dg_types::{
    Block, CallCtx, CallTarget, ChatRequest, Concurrency, EndpointId, Event, EventKind, Mode,
    ModelError, ModelId, ModelResponse, Origin, Protocol, Provider, RunId, SessionId, ToolSpec,
    TurnId,
};

use crate::core::{Core, CoreOptions};
pub use crate::keepawake::RecordingBackend;
use crate::types::{EventFilter, SessionOpts, ToolFactory, UserInput};

/// Options of a [`Fixture`].
#[derive(Default)]
pub struct FixtureOpts {
    /// Scripted model responses.
    pub steps: Vec<MockStep>,
    /// `--set key=value` overrides.
    pub set: Vec<(&'static str, &'static str)>,
    /// Extra tools registered after the built-ins.
    pub extra_tools: Vec<ToolFactory>,
    /// Files written into the project root before startup.
    pub files: Vec<(&'static str, String)>,
    /// Keep-awake backend (tests record its calls).
    pub keep_awake: Option<Arc<dyn crate::keepawake::KeepAwakeBackend>>,
    /// `(price_in, price_out)` of the seeded model.
    pub price: Option<(f64, f64)>,
}

/// One flat tool result read back from the message rows.
#[derive(Debug, Clone)]
pub struct ToolRes {
    /// Provider call id.
    pub call_id: String,
    /// True when the tool failed.
    pub is_error: bool,
    /// Concatenated text content.
    pub text: String,
}

/// A live core, a project, a session and the mock provider behind it.
pub struct Fixture {
    /// The core handle.
    pub core: Core,
    /// The registered project.
    pub project: Project,
    /// The project root inside a temp dir.
    pub root: PathBuf,
    /// The scripted provider.
    pub mock: Arc<MockProvider>,
    /// Seeded endpoint.
    pub endpoint: EndpointId,
    /// Seeded model.
    pub model: ModelId,
    /// The port the fixture's TCP listener holds open (for connection probes).
    pub port: u16,
    listener: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Temp dir kept alive for the whole fixture lifetime.
    pub tmp: tempfile::TempDir,
}

/// Registers an endpoint that answers on `http://127.0.0.1:<port>` with one key.
pub async fn seed_endpoint(core: &Core, name: &str, port: u16) -> EndpointId {
    let ep = core
        .store()
        .upsert_endpoint(EndpointRow {
            id: EndpointId::new(format!("ep_{}", dg_types::new_ulid())),
            name: name.to_owned(),
            protocol: Protocol::OpenaiChat.as_str().to_owned(),
            base_url: format!("http://127.0.0.1:{port}"),
            headers_json: "{}".to_owned(),
            quirks_json: "{}".to_owned(),
            enabled: true,
            created_at: dg_types::now_ms(),
        })
        .await
        .expect("upsert endpoint");
    let secret_id = format!("key_{}", dg_types::new_ulid());
    core.store()
        .put_secret(secret_id.clone(), "test-key")
        .await
        .expect("put secret");
    core.store()
        .insert_endpoint_key(&ep.id, "default", &secret_id)
        .await
        .expect("endpoint key");
    ep.id
}

/// Seeds a model row on `ep`.
pub async fn seed_model(
    core: &Core,
    ep: &EndpointId,
    remote: &str,
    price: Option<(f64, f64)>,
) -> ModelId {
    let m = core
        .store()
        .upsert_model(ModelRow {
            id: ModelId::new(format!("md_{}", dg_types::new_ulid())),
            endpoint_id: ep.clone(),
            remote_id: remote.to_owned(),
            display_name: Some(remote.to_owned()),
            context_window: Some(100_000),
            max_output: Some(4096),
            supports_tools: true,
            supports_vision: false,
            supports_reasoning: false,
            effort_levels_json: None,
            effort_map_json: None,
            price_in: price.map(|p| p.0),
            price_out: price.map(|p| p.1),
            price_cache_read: None,
            price_cache_write: None,
            hidden: false,
            overrides_json: "{}".to_owned(),
            fetched_at: None,
        })
        .await
        .expect("upsert model");
    m.id
}

/// Seeds the standard `mock` endpoint + `mock-model` used by the CLI and tests.
pub async fn seed_mock(core: &Core, port: u16, price: Option<(f64, f64)>) -> (EndpointId, ModelId) {
    let ep = seed_endpoint(core, "mock", port).await;
    let model = seed_model(core, &ep, "mock-model", price).await;
    (ep, model)
}

/// A tool that always answers with a fixed text (no permissions needed).
#[must_use]
pub fn stub_tool(name: &'static str, output: &'static str) -> ToolFactory {
    struct Stub {
        name: &'static str,
        output: &'static str,
    }

    #[async_trait::async_trait]
    impl dg_tools::Tool for Stub {
        fn spec(&self) -> ToolSpec {
            dg_tools::spec(
                self.name,
                "test stub",
                dg_tools::object_schema(serde_json::json!({}), &[]),
                Concurrency::Serial,
                10,
            )
        }

        fn classify(
            &self,
            _input: &serde_json::Value,
            _ctx: &dg_tools::ToolCtx,
        ) -> Vec<dg_types::PermissionNeed> {
            vec![]
        }

        async fn run(
            &self,
            _input: serde_json::Value,
            _ctx: dg_tools::ToolCtx,
        ) -> dg_tools::ToolOutput {
            dg_tools::ToolOutput::text(self.output.to_owned(), self.name)
        }
    }

    Arc::new(move || Box::new(Stub { name, output }) as Box<dyn dg_tools::Tool>)
}

impl Fixture {
    /// Builds a temp project, a core with the mock provider and a held-open port.
    pub async fn new(o: FixtureOpts) -> Self {
        let tmp = tempfile::tempdir().expect("temp dir");
        let root = tmp.path().join("proj");
        let dg_home = tmp.path().join("dg");
        std::fs::create_dir_all(&root).expect("project dir");
        std::fs::create_dir_all(&dg_home).expect("dg home");
        for (name, content) in &o.files {
            let path = root.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("parent dir");
            }
            std::fs::write(path, content).expect("fixture file");
        }

        // A real listener so the connection probe sees the endpoint as reachable.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let port = listener.local_addr().expect("local addr").port();
        let handle = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => drop(stream),
                    Err(_) => return,
                }
            }
        });

        let mock = Arc::new(MockProvider::new(Protocol::OpenaiChat, o.steps));
        let mut set = vec![
            ("backoff.base_ms", "1"),
            ("net.probe_min_s", "1"),
            ("net.probe_max_s", "1"),
            ("store.batch_ms", "5"),
        ];
        set.extend(o.set.iter().copied());

        let core = Core::start(CoreOptions {
            dg_home,
            in_memory_db: false,
            cli_overrides: set
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
            provider_override: Some(Arc::clone(&mock) as Arc<dyn Provider>),
            extra_tools: o.extra_tools,
            keep_awake: o.keep_awake,
            keep_awake_tick_ms: 20,
        })
        .await
        .expect("core start");

        let project = core.open_project(&root, None).await.expect("open project");
        let (endpoint, model) = seed_mock(&core, port, o.price).await;

        Self {
            core,
            project,
            root,
            mock,
            endpoint,
            model,
            port,
            listener: Mutex::new(Some(handle)),
            tmp,
        }
    }

    /// Creates a session with the mock model preselected.
    pub async fn session(&self, mode: Mode) -> SessionId {
        self.core
            .create_session(
                self.project.id.clone(),
                SessionOpts {
                    title: None,
                    mode: Some(mode),
                    model: Some(self.model.clone()),
                    effort: None,
                },
            )
            .await
            .expect("create session")
    }

    /// Sends a user message and waits for the turn to finish.
    pub async fn say(&self, s: &SessionId, text: &str) {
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
        self.core.wait_idle(s).await.expect("wait idle");
    }

    /// The session's main run id.
    pub async fn main_run(&self, s: &SessionId) -> RunId {
        self.core
            .store()
            .get_main_run(s)
            .await
            .expect("main run query")
            .expect("main run")
            .id
    }

    /// Every persisted event of the session.
    pub async fn events(&self, s: &SessionId) -> Vec<Event> {
        self.core
            .events_since(s.clone(), 0, 10_000)
            .await
            .expect("events")
    }

    /// `kind_name()` of every persisted event, in order.
    pub async fn kinds(&self, s: &SessionId) -> Vec<String> {
        self.events(s)
            .await
            .iter()
            .map(|e| e.kind.kind_name().to_owned())
            .collect()
    }

    /// Texts of every `Notice` event.
    pub async fn notice_texts(&self, s: &SessionId) -> Vec<String> {
        self.events(s)
            .await
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::Notice { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// All `ToolUse` blocks of the main run, in message order.
    pub async fn tool_uses(&self, s: &SessionId) -> Vec<(String, String)> {
        let run = self.main_run(s).await;
        let rows = self
            .core
            .store()
            .list_messages(&run)
            .await
            .expect("messages");
        let mut out = vec![];
        for row in rows {
            let blocks: Vec<Block> = serde_json::from_str(&row.blocks_json).unwrap_or_default();
            for b in blocks {
                if let Block::ToolUse { call_id, name, .. } = b {
                    out.push((call_id, name));
                }
            }
        }
        out
    }

    /// All `ToolResult` blocks of the main run, in message order.
    pub async fn tool_results(&self, s: &SessionId) -> Vec<ToolRes> {
        let run = self.main_run(s).await;
        let rows = self
            .core
            .store()
            .list_messages(&run)
            .await
            .expect("messages");
        let mut out = vec![];
        for row in rows {
            let blocks: Vec<Block> = serde_json::from_str(&row.blocks_json).unwrap_or_default();
            for b in blocks {
                if let Block::ToolResult {
                    call_id,
                    content,
                    is_error,
                } = b
                {
                    let text = content
                        .iter()
                        .filter_map(|c| c.as_text())
                        .collect::<Vec<_>>()
                        .join("\n");
                    out.push(ToolRes {
                        call_id,
                        is_error,
                        text,
                    });
                }
            }
        }
        out
    }

    /// Polls the event log until `pred` matches, up to `secs`.
    pub async fn wait_event(
        &self,
        s: &SessionId,
        pred: impl Fn(&EventKind) -> bool,
        secs: u64,
    ) -> Event {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(ev) = self.events(s).await.into_iter().find(|e| pred(&e.kind)) {
                return ev;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for an event of the session"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Closes the fixture's port so a later connection probe fails.
    pub fn kill_listener(&self) {
        if let Some(h) = self
            .listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            h.abort();
        }
    }

    /// Calls a model chain profile directly through the `ModelCaller` (§7.7).
    pub async fn call_profile(
        &self,
        profile: &str,
        s: &SessionId,
    ) -> Result<ModelResponse, ModelError> {
        let model = self
            .core
            .store()
            .get_model(&self.model)
            .await
            .expect("model")
            .expect("model row");
        let mut req = ChatRequest::new(model.remote_id.clone());
        req.messages = vec![dg_types::Message::user_text("probe".to_owned())];
        let ctx = CallCtx {
            session_id: s.clone(),
            run_id: self.main_run(s).await,
            turn_id: None,
            profile: profile.to_owned(),
            call_id: format!("pc_{}", dg_types::new_ulid()),
            cancel: tokio_util::sync::CancellationToken::new(),
            timeout_s: None,
            events: Arc::new(self.core.bus().clone()),
            deltas: None,
            is_main: false,
        };
        self.core
            .model_caller()
            .call(CallTarget::Profile(profile.to_owned()), req, ctx)
            .await
    }

    /// Events of a session, restricted by a subscription filter (§5.2).
    pub async fn collect_subscription(&self, s: &SessionId, want: usize, secs: u64) -> Vec<Event> {
        use futures_util::StreamExt;
        let stream = self.core.subscribe(EventFilter::session(s));
        tokio::pin!(stream);
        let mut out = vec![];
        let deadline = Instant::now() + Duration::from_secs(secs);
        while out.len() < want && Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), stream.next()).await {
                Ok(Some(e)) => out.push(e),
                Ok(None) => break,
                Err(_) => {}
            }
        }
        out
    }

    /// A `TurnId` helper for tests that need to name a turn.
    #[must_use]
    pub fn turn_id(name: &str) -> TurnId {
        TurnId::new(name)
    }
}
