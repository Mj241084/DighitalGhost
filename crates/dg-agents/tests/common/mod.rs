//! Shared harness for `dg-agents` integration tests.
//!
//! Builds the whole agent loop without `dg-core`: in-memory store, real tool
//! registry, real permission engine, and a scripted mock provider behind the real
//! `ModelExecutor` (retry/fallback included).

#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dg_agents::history::History;
use dg_agents::runtime::{AgentSettings, InboxItem, RunDeps, RunRuntime, Selection};
use dg_bus::EventBus;
use dg_permissions::{PathPolicy, PermissionEngine, key_of};
use dg_providers::mock::{MockProvider, MockStep};
use dg_providers::{ModelExecutor, ProviderRegistry, ProviderSettings};
use dg_store::{EndpointRow, ModelRow, Project, Store, Turn};
use dg_tools::{Guard, ShellManager, Tool, ToolOutput, ToolRegistry, ToolSettings};
use dg_types::{
    Block, Concurrency, EndpointId, EventKind, EventSink, Mode, ModelId, Origin, RunId, SessionId,
    TurnId,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// Captures every emitted event.
#[derive(Default, Clone)]
pub struct TestSink {
    events: Arc<Mutex<Vec<EventKind>>>,
}

impl EventSink for TestSink {
    fn emit(
        &self,
        _session: &SessionId,
        _run: Option<&RunId>,
        _turn: Option<&TurnId>,
        kind: EventKind,
    ) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(kind);
    }
}

impl TestSink {
    pub fn kinds(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|k| k.kind_name().to_owned())
            .collect()
    }

    pub fn has(&self, name: &str) -> bool {
        self.kinds().iter().any(|k| k == name)
    }

    pub fn notices(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(|k| match k {
                EventKind::Notice { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }
}

/// One flat tool result read back from the message rows.
#[derive(Debug, Clone)]
pub struct ToolRes {
    pub call_id: String,
    pub is_error: bool,
    pub text: String,
}

/// A fully wired single-run agent.
pub struct Fixture {
    pub rt: Arc<RunRuntime>,
    pub store: Store,
    pub project: Project,
    pub session: SessionId,
    pub run: RunId,
    pub mock: Arc<MockProvider>,
    pub sink: TestSink,
    pub root: PathBuf,
    pub cancel: CancellationToken,
    pub temp: tempfile::TempDir,
}

impl Fixture {
    /// Builds the fixture; `files` are written into the project root first.
    pub async fn new(
        steps: Vec<MockStep>,
        files: Vec<(&str, String)>,
        extra_tools: Vec<Box<dyn Tool>>,
        settings: AgentSettings,
    ) -> Self {
        let temp = tempfile::tempdir().expect("temp dir");
        let root = temp.path().join("proj");
        let dg_home = temp.path().join("dg");
        std::fs::create_dir_all(&root).expect("project dir");
        std::fs::create_dir_all(&dg_home).expect("dg home");
        for (name, content) in &files {
            let path = root.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("parent dir");
            }
            std::fs::write(path, content).expect("fixture file");
        }

        let store = Store::open_in_memory(&dg_home, 5, 16).expect("store");
        let project = store
            .upsert_project("proj".to_owned(), root.display().to_string(), key_of(&root))
            .await
            .expect("project");
        let session = store
            .create_session(&project.id, None, Mode::Unrestricted, None, None)
            .await
            .expect("session");
        let run = store
            .get_main_run(&session.id)
            .await
            .expect("main run query")
            .expect("main run");

        // Endpoint + key + model rows the executor resolves from the store.
        let endpoint = store
            .upsert_endpoint(EndpointRow {
                id: EndpointId::new("ep-mock"),
                name: "mock".to_owned(),
                protocol: "openai_chat".to_owned(),
                base_url: "http://127.0.0.1:9".to_owned(),
                headers_json: "{}".to_owned(),
                quirks_json: "{}".to_owned(),
                enabled: true,
                created_at: dg_types::now_ms(),
            })
            .await
            .expect("endpoint");
        store
            .put_secret("key_mock".to_owned(), "test-key".to_owned())
            .await
            .expect("secret");
        store
            .insert_endpoint_key(&endpoint.id, "default", "key_mock")
            .await
            .expect("endpoint key");
        let model = store
            .upsert_model(ModelRow {
                id: ModelId::new("mock-model"),
                endpoint_id: endpoint.id.clone(),
                remote_id: "mock-model".to_owned(),
                display_name: Some("mock".to_owned()),
                context_window: Some(100_000),
                max_output: Some(4096),
                supports_tools: true,
                supports_vision: false,
                supports_reasoning: false,
                effort_levels_json: None,
                effort_map_json: None,
                price_in: Some(3.0),
                price_out: Some(15.0),
                price_cache_read: None,
                price_cache_write: None,
                hidden: false,
                overrides_json: "{}".to_owned(),
                fetched_at: None,
            })
            .await
            .expect("model");

        let bus = EventBus::new(store.clone(), 512, 256 * 1024)
            .await
            .expect("bus");
        let mock = Arc::new(MockProvider::new(dg_types::Protocol::OpenaiChat, steps));
        let mut providers = ProviderRegistry::new();
        providers.insert(Arc::clone(&mock) as Arc<dyn dg_types::Provider>);
        let executor = ModelExecutor::with_registry(
            store.clone(),
            ProviderSettings {
                backoff_base_ms: 1,
                backoff_jitter: 0.0,
                ..ProviderSettings::default()
            },
            providers,
        );

        let mut registry = ToolRegistry::new();
        dg_tools::fs_tools::register_fs_tools(&mut registry);
        dg_tools::shell_tools::register_shell_tools(&mut registry);
        dg_tools::ask_user::register_ask_user_tool(&mut registry);
        for tool in extra_tools {
            registry.register(tool);
        }

        let policy = Arc::new(PathPolicy::new(
            &root,
            &dg_home,
            vec!["AGENTS.md".to_owned()],
            Vec::new(),
            false,
        ));
        let sink = TestSink::default();
        let cancel = CancellationToken::new();
        let history = History::load(&store, &run.id).await.expect("history");
        let deps = RunDeps {
            session_id: session.id.clone(),
            project_id: project.id.clone(),
            run_id: run.id.clone(),
            project_root: root.clone(),
            store: store.clone(),
            events: Arc::new(sink.clone()) as Arc<dyn EventSink>,
            model: Arc::new(executor),
            registry: Arc::new(registry),
            permissions: PermissionEngine::new(store.clone(), bus),
            guard: Arc::new(Guard::new(store.clone())),
            shells: Arc::new(ShellManager::new(session.id.clone())),
            policy,
            redactor: Arc::new(std::sync::RwLock::new(dg_types::Redactor::new(&[]))),
            tool_settings: ToolSettings::default(),
            settings,
            shell_flavor: dg_permissions::ShellFlavor::PowerShell,
            project_trusted: true,
            system_prompt: "You are a test agent.".to_owned(),
            is_main: true,
            permission_timeout: None,
            max_payload_bytes: 256 * 1024,
        };
        let rt = RunRuntime::new(
            deps,
            Selection {
                model_id: Some(model.id.clone()),
                effort: None,
                mode: Mode::Unrestricted,
            },
            history,
            0,
            cancel.clone(),
        );

        Self {
            rt,
            store,
            project,
            session: session.id,
            run: run.id,
            mock,
            sink,
            root,
            cancel,
            temp,
        }
    }

    /// Sends a user message and waits for the run to go idle.
    pub async fn say(&self, text: &str) {
        self.submit_user(text).await;
        self.rt.wait_idle().await;
    }

    /// Sends a user message without waiting for the turn to finish.
    pub async fn submit_user(&self, text: &str) {
        self.rt
            .submit(InboxItem::User {
                text: text.to_owned(),
                attachments: vec![],
                origin: Origin::Ui,
            })
            .await
            .expect("submit");
    }

    /// Waits until a predicate matches an event, up to `secs`.
    pub async fn wait_event(
        &self,
        pred: impl Fn(&EventKind) -> bool,
        secs: u64,
    ) -> Option<EventKind> {
        let deadline = std::time::Instant::now() + Duration::from_secs(secs);
        loop {
            let found = self
                .sink
                .events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .find(|k| pred(k))
                .cloned();
            if let Some(k) = found {
                return Some(k);
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// All flat tool results of the run, in message order.
    pub async fn tool_results(&self) -> Vec<ToolRes> {
        let rows = self.store.list_messages(&self.run).await.expect("messages");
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

    /// Last turns of the main run.
    pub async fn turns(&self) -> Vec<Turn> {
        self.store.list_turns(&self.run).await.expect("turns")
    }
}

/// A tool that sleeps before answering; used to force a slow first call.
pub struct SlowTool {
    pub name: &'static str,
    pub delay_ms: u64,
    pub text: &'static str,
}

#[async_trait::async_trait]
impl Tool for SlowTool {
    fn spec(&self) -> dg_types::ToolSpec {
        dg_tools::spec(
            self.name,
            "test probe",
            dg_tools::object_schema(serde_json::json!({}), &[]),
            Concurrency::Parallel,
            10,
        )
    }

    fn classify(&self, _input: &Value, _ctx: &dg_tools::ToolCtx) -> Vec<dg_types::PermissionNeed> {
        vec![]
    }

    async fn run(&self, _input: Value, _ctx: dg_tools::ToolCtx) -> ToolOutput {
        if self.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        }
        ToolOutput::text(self.text.to_owned(), self.name)
    }
}
