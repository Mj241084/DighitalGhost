//! Shared test harness for tool integration tests (`feature = "testing"`).
//!
//! Builds a real [`ToolCtx`] over a throwaway project directory and an in-memory
//! database, so tools run through their real permission/guard/store pipeline.

use std::sync::{Arc, Mutex};

use dg_bus::EventBus;
use dg_permissions::{PathPolicy, PermissionEngine, key_of};
use dg_store::{NewRun, RunKind, Store};
use dg_types::{CallUid, EventKind, Mode, RunId, SessionId, TurnId};
use tokio_util::sync::CancellationToken;

use crate::guard::Guard;
use crate::shell_tools::ShellManager;
use crate::{Tool, ToolCtx, ToolOutput, ToolSettings};

/// Captures every emitted event so tests can assert on the event stream.
#[derive(Default)]
pub struct TestSink {
    events: Mutex<Vec<EventKind>>,
}

impl dg_types::EventSink for TestSink {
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
    /// Stable names of every event emitted so far.
    #[must_use]
    pub fn kinds(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|k| k.kind_name().to_owned())
            .collect()
    }

    /// True when an event with this `kind_name()` was emitted.
    #[must_use]
    pub fn has(&self, name: &str) -> bool {
        self.kinds().iter().any(|k| k == name)
    }
}

/// Everything a tool test needs: a context, the event sink and the shell manager.
pub struct Harness {
    pub ctx: ToolCtx,
    pub sink: Arc<TestSink>,
    pub manager: Arc<ShellManager>,
    pub temp: tempfile::TempDir,
}

/// Builds a `ToolCtx` over a throwaway project in `mode`.
pub async fn harness(mode: Mode) -> Harness {
    let temp = tempfile::tempdir().expect("temp dir");
    let root = temp.path().join("proj");
    let dg_home = temp.path().join("dg");
    std::fs::create_dir_all(&root).expect("project dir");
    std::fs::create_dir_all(&dg_home).expect("dg home");

    let store = Store::open_in_memory(&dg_home, 5, 16).expect("store");
    let project = store
        .upsert_project("proj".to_owned(), root.display().to_string(), key_of(&root))
        .await
        .expect("project");
    let session = store
        .create_session(&project.id, None, mode, None, None)
        .await
        .expect("session");
    let run = store
        .get_main_run(&session.id)
        .await
        .expect("main run query")
        .expect("main run");
    let bus = EventBus::new(store.clone(), 128, 256 * 1024)
        .await
        .expect("bus");
    let policy = Arc::new(PathPolicy::new(
        &root,
        &dg_home,
        vec!["AGENTS.md".to_owned()],
        Vec::new(),
        false,
    ));
    let sink = Arc::new(TestSink::default());
    let manager = Arc::new(ShellManager::new(session.id.clone()));
    let settings = ToolSettings {
        shell_foreground_timeout_s: 120,
        shell_max_timeout_s: 300,
        shell_wait_max_s: 300,
        ..Default::default()
    };
    let ctx = ToolCtx {
        session_id: session.id.clone(),
        run_id: run.id.clone(),
        turn_id: TurnId::new("turn1"),
        project_root: root,
        policy,
        mode,
        cancel: CancellationToken::new(),
        call_id: "call1".to_owned(),
        call_uid: CallUid::new(dg_types::new_ulid()),
        events: sink.clone(),
        store: store.clone(),
        permissions: PermissionEngine::new(store.clone(), bus),
        guard: Arc::new(Guard::new(store)),
        shell_manager: Arc::clone(&manager),
        redactor: dg_types::Redactor::new(&[]),
        settings,
        project_trusted: true,
        shell_flavor: dg_permissions::ShellFlavor::PowerShell,
        max_payload_bytes: 256 * 1024,
        permission_timeout: None,
    };
    Harness {
        ctx,
        sink,
        manager,
        temp,
    }
}

/// A second run of the same session (sub-agent style): its own `file_states`
/// rows live under a different `run_id` (§6.5, acceptance 12).
pub async fn second_run(h: &Harness) -> ToolCtx {
    let session = h
        .ctx
        .store
        .get_session(&h.ctx.session_id)
        .await
        .expect("session query")
        .expect("session");
    let run = h
        .ctx
        .store
        .create_run(NewRun {
            id: RunId::new(dg_types::new_ulid()),
            short_id: None,
            session_id: session.id.clone(),
            parent_run_id: Some(h.ctx.run_id.clone()),
            profile: "general".to_owned(),
            kind: RunKind::Sub,
            // `agent_runs.mode` is the run's execution mode (`foreground`/`background`),
            // not the permission mode — a sub-run of this harness runs in the background.
            mode: Some("background".to_owned()),
            task: Some("second run".to_owned()),
            status: "running".to_owned(),
        })
        .await
        .expect("second run");
    let mut ctx = h.ctx.clone();
    ctx.run_id = run.id;
    ctx.call_uid = CallUid::new(dg_types::new_ulid());
    ctx
}

/// Runs `tool` with `input` and returns its output.
pub async fn run_tool<T: Tool + ?Sized>(
    tool: &T,
    input: serde_json::Value,
    ctx: &ToolCtx,
) -> ToolOutput {
    tool.run(input, ctx.clone()).await
}

/// Waits until at least one shell of the session is registered and returns its id.
pub async fn only_shell_id(manager: &Arc<ShellManager>) -> String {
    for _ in 0..100 {
        let shells = manager.list().await;
        if let Some(first) = shells.first() {
            return first.id.clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("no shell was registered");
}
