//! `Core`/`CoreHandle`: one process-wide handle that owns the store, the bus, the
//! permission engine, the model caller and one runtime per session (§2.3, §6.1).

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use dg_agents::history::History;
use dg_agents::{InboxItem, RunDeps, RunRuntime, Selection};
use dg_bus::EventBus;
use dg_permissions::{PathPolicy, PermissionEngine, ShellFlavor};
use dg_providers::{ModelExecutor, ProviderRegistry};
use dg_store::{Project, Store};
use dg_tools::{Guard, ShellManager, ToolRegistry};
use dg_types::{
    Decision, DgError, Effort, Event, EventKind, Mode, ModelCaller, ModelId, Origin, ProjectId,
    Provider, ReqId, ResolveOutcome, Result, SessionId, ShellId, TurnId, UsageQuery, UsageReport,
};

use crate::keepawake::KeepAwakeBackend;
use crate::settings::{ConfigIssue, ConfigService, EffectiveConfig, Layers, bridge};
use crate::types::{
    CancelScope, EventFilter, EventStream, RevertOutcome, RevertScope, SessionOpts, ToolFactory,
    UserInput,
};
use crate::{keepawake_service, maintenance, project_dir, trust};

/// Everything [`Core::start`] needs.
pub struct CoreOptions {
    /// `DG_HOME` (config, database, logs).
    pub dg_home: PathBuf,
    /// Use an in-memory database (tests).
    pub in_memory_db: bool,
    /// `--set key=value` overrides.
    pub cli_overrides: Vec<(String, String)>,
    /// Replaces every HTTP adapter (mock provider in tests and `dg-cli --mock`).
    pub provider_override: Option<Arc<dyn Provider>>,
    /// Extra tools registered after the built-ins, in this order (§6.4).
    pub extra_tools: Vec<ToolFactory>,
    /// Keep-awake backend; `None` uses Win32 on Windows and a no-op elsewhere.
    pub keep_awake: Option<Arc<dyn KeepAwakeBackend>>,
    /// Keep-awake tick interval.
    pub keep_awake_tick_ms: u64,
}

impl Default for CoreOptions {
    fn default() -> Self {
        Self {
            dg_home: PathBuf::from(".digitalghost"),
            in_memory_db: false,
            cli_overrides: Vec::new(),
            provider_override: None,
            extra_tools: Vec::new(),
            keep_awake: None,
            keep_awake_tick_ms: 5000,
        }
    }
}

/// The live runtime of one session.
pub struct SessionEntry {
    /// The run runtime of the session's main run.
    pub rt: Arc<RunRuntime>,
    /// Cancels everything belonging to this session (§4.7).
    pub cancel: tokio_util::sync::CancellationToken,
    /// Effective configuration snapshot of this runtime.
    pub config: Arc<EffectiveConfig>,
}

struct CoreInner {
    store: Store,
    bus: EventBus,
    permissions: PermissionEngine,
    config: Arc<ConfigService>,
    model: Arc<dyn ModelCaller>,
    redactor: Arc<RwLock<dg_types::Redactor>>,
    dg_home: PathBuf,
    extra_tools: Vec<ToolFactory>,
    sessions: tokio::sync::Mutex<HashMap<SessionId, Arc<SessionEntry>>>,
}

/// The process-wide core handle (§2.3). Cheap to clone.
#[derive(Clone)]
pub struct Core {
    inner: Arc<CoreInner>,
}

/// Public alias of [`Core`] (§2.3).
pub type CoreHandle = Core;

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Core")
            .field("dg_home", &self.inner.dg_home)
            .finish()
    }
}

impl Core {
    /// Opens the database, builds every service and spawns the background tasks.
    pub async fn start(options: CoreOptions) -> Result<Self> {
        let dg_home = options.dg_home.clone();
        std::fs::create_dir_all(&dg_home)
            .map_err(|e| DgError::Io(format!("create DG_HOME {}: {e}", dg_home.display())))?;

        let mut sets = HashMap::new();
        for (k, v) in &options.cli_overrides {
            sets.insert(
                k.clone(),
                serde_json::from_str(v).unwrap_or_else(|_| serde_json::Value::String(v.clone())),
            );
        }
        let config = Arc::new(ConfigService::load(&dg_home, sets.into_iter().collect()));
        let effective = config.effective();

        let store = if options.in_memory_db {
            Store::open_in_memory(&dg_home, 5, 16)?
        } else {
            Store::open(
                &dg_home.join("dg.db"),
                &dg_home,
                effective.u("store.batch_ms"),
                effective.u("store.batch_ops") as usize,
            )?
        };

        let bus = EventBus::new(
            store.clone(),
            effective.u("events.bus_capacity") as usize,
            effective.u("events.max_payload_kb") as usize * 1024,
        )
        .await?;
        let permissions = PermissionEngine::new(store.clone(), bus.clone());

        let provider_settings = bridge::provider_settings(&effective);
        let model: Arc<dyn ModelCaller> = match &options.provider_override {
            Some(p) => {
                let mut registry = ProviderRegistry::new();
                registry.insert(Arc::clone(p));
                Arc::new(ModelExecutor::with_registry(
                    store.clone(),
                    provider_settings,
                    registry,
                ))
            }
            None => Arc::new(
                ModelExecutor::new(store.clone(), provider_settings)
                    .map_err(|e| DgError::Provider(e.to_string()))?,
            ),
        };

        let redactor = Arc::new(RwLock::new(build_redactor(&store).await));

        let inner = Arc::new(CoreInner {
            store,
            bus,
            permissions,
            config,
            model,
            redactor,
            dg_home: dg_home.clone(),
            extra_tools: options.extra_tools,
            sessions: tokio::sync::Mutex::new(HashMap::new()),
        });
        let core = Self { inner };

        let backend: Arc<dyn KeepAwakeBackend> = options.keep_awake.unwrap_or_else(default_backend);
        keepawake_service::spawn(
            core.inner.bus.clone(),
            Arc::clone(&core.inner.config),
            backend,
            options.keep_awake_tick_ms,
        );
        maintenance::spawn(core.inner.store.clone(), Arc::clone(&core.inner.config));
        core.watch_config();
        Ok(core)
    }

    /// Publishes `SettingsChanged` for external `config.toml` edits (§27.5).
    fn watch_config(&self) {
        let bus = self.inner.bus.clone();
        let store = self.inner.store.clone();
        let redactor = Arc::clone(&self.inner.redactor);
        self.inner.config.spawn_watcher(move |keys| {
            let text = format!("Settings changed on disk: {}.", keys.join(", "));
            let bus = bus.clone();
            let store = store.clone();
            let redactor = Arc::clone(&redactor);
            tokio::spawn(async move {
                *redactor.write().unwrap_or_else(|e| e.into_inner()) = build_redactor(&store).await;
                if let Ok(sessions) = store.list_all_session_ids().await {
                    for sid in sessions {
                        let _ = bus.publish(
                            &sid,
                            None,
                            None,
                            EventKind::SettingsChanged {
                                area: "config".to_owned(),
                            },
                        );
                        let _ = bus.publish(
                            &sid,
                            None,
                            None,
                            EventKind::Notice {
                                level: "info".to_owned(),
                                text: text.clone(),
                            },
                        );
                    }
                }
            });
        });
    }

    /// The storage handle.
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.inner.store
    }

    /// The event bus.
    #[must_use]
    pub fn bus(&self) -> &EventBus {
        &self.inner.bus
    }

    /// The permission engine.
    #[must_use]
    pub fn permissions(&self) -> &PermissionEngine {
        &self.inner.permissions
    }

    /// The model caller (`ModelExecutor`).
    #[must_use]
    pub fn model_caller(&self) -> Arc<dyn ModelCaller> {
        Arc::clone(&self.inner.model)
    }

    /// The configuration service.
    #[must_use]
    pub fn settings(&self) -> &ConfigService {
        &self.inner.config
    }

    /// `DG_HOME`.
    #[must_use]
    pub fn dg_home(&self) -> &Path {
        &self.inner.dg_home
    }

    /// Registers (or replaces) a project by folder path.
    pub async fn open_project(&self, path: &Path, name: Option<String>) -> Result<Project> {
        let canon = dg_permissions::canonical_or_lexical(path);
        if !canon.is_dir() {
            return Err(DgError::NotFound(format!(
                "project folder {} does not exist",
                canon.display()
            )));
        }
        let name = name.unwrap_or_else(|| {
            canon.file_name().map_or_else(
                || "project".to_owned(),
                |n| n.to_string_lossy().into_owned(),
            )
        });
        self.inner
            .store
            .upsert_project(
                name,
                canon.display().to_string(),
                dg_permissions::key_of(&canon),
            )
            .await
    }

    /// Creates a session on `project` and publishes `SessionCreated`.
    pub async fn create_session(&self, project: ProjectId, opts: SessionOpts) -> Result<SessionId> {
        let g = self.inner.config.effective();
        let mode = opts
            .mode
            .or_else(|| Mode::from_name(&g.s("defaults.mode")))
            .unwrap_or_default();
        let model = opts
            .model
            .map(|m| m.to_string())
            .or_else(|| g.opt_s("defaults.main_model"));
        let effort = opts
            .effort
            .map(|e| e.as_str().to_owned())
            .or_else(|| Some(g.s("defaults.effort")));
        let s = self
            .inner
            .store
            .create_session(&project, opts.title, mode, model.clone(), effort)
            .await?;
        self.inner.bus.publish(
            &s.id,
            None,
            None,
            EventKind::SessionCreated {
                project_id: project,
                mode: mode.as_str().to_owned(),
                model_id: model,
            },
        )?;
        Ok(s.id)
    }

    /// Queues a message on the session's run (§6.6).
    pub async fn send_message(&self, s: SessionId, m: UserInput, origin: Origin) -> Result<()> {
        let e = self.ensure_runtime(&s).await?;
        e.rt.submit(InboxItem::User {
            text: m.text,
            attachments: m.attachments,
            origin,
        })
        .await?;
        self.inner.store.touch_session(&s).await
    }

    /// Cancels the running turn (and, for [`CancelScope::All`], the session's shells).
    pub async fn cancel_turn(&self, s: SessionId, scope: CancelScope) -> Result<()> {
        let e = self.ensure_runtime(&s).await?;
        e.rt.cancel_turn_token();
        if matches!(scope, CancelScope::All) {
            for sh in
                e.rt.deps
                    .shells
                    .list()
                    .await
                    .into_iter()
                    .filter(|i| i.status == "running" || i.status == "waiting_input")
            {
                let _ = e.rt.deps.shells.kill(&ShellId::new(sh.id)).await;
            }
        }
        Ok(())
    }

    /// Applies the user's decision to a pending permission request.
    pub async fn resolve_permission(
        &self,
        req: ReqId,
        d: Decision,
        by: Origin,
    ) -> Result<ResolveOutcome> {
        Ok(self.inner.permissions.resolve_permission(&req, d, by))
    }

    /// Answers a pending `ask_user` question.
    pub async fn answer_question(
        &self,
        req: ReqId,
        a: serde_json::Value,
        by: Origin,
    ) -> Result<ResolveOutcome> {
        Ok(self.inner.permissions.answer_question(&req, a, by))
    }

    /// Switches the session model (and effort) for the next request (§7.8).
    pub async fn set_model(&self, s: SessionId, m: ModelId, effort: Option<Effort>) -> Result<()> {
        let e = self.ensure_runtime(&s).await?;
        self.inner
            .store
            .get_model(&m)
            .await?
            .ok_or_else(|| DgError::NotFound(format!("model {m} does not exist")))?;
        let from = {
            let mut g =
                e.rt.selection
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            let f = g.model_id.replace(m.clone());
            g.effort = effort;
            f
        };
        self.inner
            .store
            .update_session_model(
                &s,
                Some(m.to_string()),
                effort.map(|x| x.as_str().to_owned()),
            )
            .await?;
        dg_agents::reset_token_state(&e.rt);
        self.inner.bus.publish(
            &s,
            Some(&e.rt.deps.run_id),
            None,
            EventKind::ModelSwitched {
                from: from.map(|x| x.to_string()),
                to: m.to_string(),
                effort: effort.map(|x| x.as_str().to_owned()),
                by: Origin::Ui,
            },
        )?;
        Ok(())
    }

    /// Switches the session mode; the reminder is injected at the next turn (§8.4).
    pub async fn set_mode(&self, s: SessionId, mode: Mode) -> Result<()> {
        let e = self.ensure_runtime(&s).await?;
        e.rt.selection
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mode = mode;
        self.inner.store.update_session_mode(&s, mode).await?;
        self.inner.bus.publish(
            &s,
            None,
            None,
            EventKind::SettingsChanged {
                area: "session_mode".to_owned(),
            },
        )?;
        Ok(())
    }

    /// Reverts the file changes of one turn (§8.3).
    pub async fn revert_turn(
        &self,
        s: SessionId,
        turn: TurnId,
        scope: RevertScope,
    ) -> Result<RevertOutcome> {
        let e = self.ensure_runtime(&s).await?;
        if e.rt.state.lock().await.busy {
            return Err(DgError::InvalidArgument(
                "the agent is running; stop it before reverting a turn".to_owned(),
            ));
        }
        let filter = match &scope {
            RevertScope::Turn => None,
            RevertScope::File(p) => Some(p.to_string_lossy().into_owned()),
        };
        let paths: Vec<String> = self
            .inner
            .store
            .list_turn_snapshots(&turn)
            .await?
            .into_iter()
            .filter(|sn| {
                filter
                    .as_ref()
                    .is_none_or(|f| sn.path_display.eq_ignore_ascii_case(f))
            })
            .map(|sn| sn.path_display)
            .collect();
        let out = dg_tools::guard::revert_turn(
            &e.rt.deps.guard,
            &self.inner.store,
            &s,
            &turn,
            filter.as_deref(),
        )
        .await?;
        if let RevertOutcome::Reverted { files } = &out {
            for p in paths {
                // §8.3: reverting does not take a new snapshot, it only reports (deviation 26).
                self.inner.bus.publish(
                    &s,
                    Some(&e.rt.deps.run_id),
                    Some(&turn),
                    EventKind::FileChanged {
                        call_id: "revert".to_owned(),
                        path: p,
                        op: "revert".to_owned(),
                        added: 0,
                        removed: 0,
                        diff: None,
                        diff_ref: None,
                    },
                )?;
            }
            self.inner.bus.publish(
                &s,
                None,
                None,
                EventKind::Notice {
                    level: "info".to_owned(),
                    text: format!("Reverted {files} file(s)."),
                },
            )?;
        }
        Ok(out)
    }

    /// Manual `/compact` (§6.5).
    pub async fn compact(&self, s: SessionId) -> Result<()> {
        self.ensure_runtime(&s).await?.rt.compact_now().await
    }

    /// Persisted events of a session after `seq`.
    pub async fn events_since(&self, s: SessionId, seq: u64, limit: u32) -> Result<Vec<Event>> {
        self.inner.bus.events_since(&s, seq, limit).await
    }

    /// Usage / cost report (§7.5, §17.4).
    pub async fn usage_report(&self, q: UsageQuery) -> Result<UsageReport> {
        self.inner.store.usage_report(q).await
    }

    /// Waits until the session's run is idle.
    pub async fn wait_idle(&self, s: &SessionId) -> Result<()> {
        self.ensure_runtime(s).await?.rt.wait_idle().await;
        Ok(())
    }

    /// Live shells of the session.
    pub async fn shell_list(&self, s: SessionId) -> Result<Vec<dg_tools::shell_tools::ShellInfo>> {
        Ok(self.ensure_runtime(&s).await?.rt.deps.shells.list().await)
    }

    /// Tail of a shell's log.
    pub async fn shell_tail(&self, s: SessionId, id: ShellId, lines: u32) -> Result<String> {
        let e = self.ensure_runtime(&s).await?;
        e.rt.deps
            .shells
            .tail(&id, lines, e.rt.deps.tool_settings.shell_line_max_chars)
            .await
            .ok_or_else(|| DgError::NotFound(format!("shell {id} not found")))
    }

    /// Kills a shell.
    pub async fn shell_kill(&self, s: SessionId, id: ShellId) -> Result<()> {
        if self
            .ensure_runtime(&s)
            .await?
            .rt
            .deps
            .shells
            .kill(&id)
            .await
        {
            Ok(())
        } else {
            Err(DgError::NotFound(format!("shell {id} not found")))
        }
    }

    /// Rebuilds the runtime, taking a new system-prompt snapshot (§6.4).
    pub async fn reload_session_context(&self, s: SessionId) -> Result<()> {
        let e = self.ensure_runtime(&s).await?;
        if e.rt.state.lock().await.busy
            || e.rt
                .deps
                .shells
                .list()
                .await
                .iter()
                .any(|i| i.status == "running")
        {
            return Err(DgError::InvalidArgument(
                "the session is busy; reload when it is idle and has no live shells".to_owned(),
            ));
        }
        self.inner.sessions.lock().await.remove(&s);
        self.ensure_runtime(&s).await?;
        self.inner.bus.publish(
            &s,
            None,
            None,
            EventKind::Notice {
                level: "warn".to_owned(),
                text: "Context reloaded; the prompt cache is rebuilt on the next request."
                    .to_owned(),
            },
        )?;
        Ok(())
    }

    /// Debug/test only: the frozen system prompt of a session.
    pub async fn debug_system_prompt(&self, s: &SessionId) -> Result<String> {
        Ok(self.ensure_runtime(s).await?.rt.deps.system_prompt.clone())
    }

    /// Debug/test only: the effective configuration of a session runtime.
    pub async fn debug_config(&self, s: &SessionId) -> Result<Arc<EffectiveConfig>> {
        Ok(Arc::clone(&self.ensure_runtime(s).await?.config))
    }

    /// Debug/test only: the session state derived from the main run (§4.5).
    pub async fn debug_session_state(&self, s: &SessionId) -> Result<dg_types::SessionState> {
        Ok(self
            .inner
            .store
            .session_state(s)
            .await?
            .unwrap_or(dg_types::SessionState::Idle))
    }

    /// The taint hook of phase 3 (§19.2).
    pub async fn taint_from_report(&self, s: &SessionId, child_tainted: bool) -> Result<()> {
        self.ensure_runtime(s)
            .await?
            .rt
            .taint_from_report(child_tainted)
            .await
    }

    /// Cached runtime of a session, building it on first use.
    pub async fn ensure_runtime(&self, sid: &SessionId) -> Result<Arc<SessionEntry>> {
        let mut map = self.inner.sessions.lock().await;
        if let Some(e) = map.get(sid) {
            return Ok(Arc::clone(e));
        }
        let entry = self.build_runtime(sid).await?;
        map.insert(sid.clone(), Arc::clone(&entry));
        Ok(entry)
    }

    async fn build_runtime(&self, sid: &SessionId) -> Result<Arc<SessionEntry>> {
        let store = &self.inner.store;
        let session = store
            .get_session(sid)
            .await?
            .ok_or_else(|| DgError::NotFound(format!("session {sid} does not exist")))?;
        let project = store
            .get_project(&session.project_id)
            .await?
            .ok_or_else(|| DgError::NotFound("the session project no longer exists".to_owned()))?;
        let run = store
            .get_main_run(sid)
            .await?
            .ok_or_else(|| DgError::NotFound("the session has no main run".to_owned()))?;
        let root = PathBuf::from(&project.path);

        let names = self.inner.config.effective().list("prompt.agents_md_names");
        let inputs = trust::gather(store, &project, &self.inner.dg_home, &names).await?;
        for text in inputs.notices.clone() {
            self.inner.bus.publish(
                sid,
                None,
                None,
                EventKind::Notice {
                    level: "warn".to_owned(),
                    text,
                },
            )?;
        }

        // Layers: defaults < config.toml < project.toml (trusted + unchanged) < session < env < cli
        let layers = Layers {
            global: self.inner.config.global_layer(),
            project: inputs.project_toml.clone().unwrap_or_default(),
            session: session_settings(&session.meta_json),
            env: self.inner.config.env_layer(),
            cli: self.inner.config.cli_layer(),
        };
        let (cfg, issues) = EffectiveConfig::build(&layers);
        let known: Vec<(String, String)> = self
            .inner
            .config
            .startup_issues()
            .iter()
            .map(|i| (i.key.clone(), i.message.clone()))
            .collect();
        for i in issues
            .iter()
            .filter(|i| !known.contains(&(i.key.clone(), i.message.clone())))
            .take(5)
        {
            self.inner.bus.publish(
                sid,
                None,
                None,
                EventKind::Notice {
                    level: "warn".to_owned(),
                    text: format!("project settings: `{}` ignored: {}", i.key, i.message),
                },
            )?;
        }
        let cfg = Arc::new(cfg);

        project_dir::ensure(&root, &self.inner.bus, sid).await;

        let project_trusted = store
            .kv_get("project_trust", project.id.as_str())
            .await?
            .as_deref()
            == Some("true");
        let policy = Arc::new(PathPolicy::new(
            &root,
            &self.inner.dg_home,
            cfg.list("prompt.agents_md_names"),
            cfg.list("permissions.protected_paths_extra"),
            false,
        ));
        let shell_flavor =
            ShellFlavor::from_name(&cfg.s("shell.default")).unwrap_or(ShellFlavor::Pwsh);

        let mut registry = ToolRegistry::new();
        dg_tools::fs_tools::register_fs_tools(&mut registry);
        dg_tools::shell_tools::register_shell_tools(&mut registry);
        dg_tools::ask_user::register_ask_user_tool(&mut registry);
        for f in &self.inner.extra_tools {
            registry.register(f());
        }

        let instructions = std::fs::read_to_string(self.inner.dg_home.join("instructions.md")).ok();
        let system_prompt =
            dg_agents::prompt::build_system_prompt(&dg_agents::prompt::PromptInputs {
                os: std::env::consts::OS.to_owned(),
                shell: shell_flavor.as_str().to_owned(),
                project_root: project.path.clone(),
                instructions_md: instructions,
                agents_md: inputs.agents_md.clone(),
                skills: vec![],
                memory: vec![],
                has_subagents: false,
            });

        let min = cfg.u("permissions.timeout_min");
        let deps = RunDeps {
            session_id: sid.clone(),
            project_id: project.id.clone(),
            run_id: run.id.clone(),
            project_root: root.clone(),
            store: store.clone(),
            events: Arc::new(self.inner.bus.clone()),
            model: Arc::clone(&self.inner.model),
            registry: Arc::new(registry),
            permissions: self.inner.permissions.clone(),
            guard: Arc::new(Guard::new(store.clone())),
            shells: Arc::new(ShellManager::new(sid.clone())),
            policy,
            redactor: Arc::clone(&self.inner.redactor),
            tool_settings: bridge::tool_settings(&cfg),
            settings: bridge::agent_settings(&cfg),
            shell_flavor,
            project_trusted,
            system_prompt,
            is_main: true,
            permission_timeout: (min > 0).then(|| Duration::from_secs(min * 60)),
            max_payload_bytes: usize::try_from(cfg.u("events.max_payload_kb")).unwrap_or(256)
                * 1024,
        };
        let selection = Selection {
            model_id: session.model_id.clone().map(ModelId::new),
            effort: session.effort.as_deref().and_then(Effort::from_name),
            mode: session.mode,
        };
        let history = History::load(store, &run.id).await?;
        let cancel = tokio_util::sync::CancellationToken::new();
        let rt = RunRuntime::new(deps, selection, history, run.steps, cancel.clone());
        dg_agents::status::spawn_status_watcher(Arc::downgrade(&rt), self.inner.bus.subscribe());
        Ok(Arc::new(SessionEntry {
            rt,
            cancel,
            config: cfg,
        }))
    }

    /// A stream of bus events that fills gaps and survives `Lagged` (§5.2).
    pub fn subscribe(&self, filter: EventFilter) -> EventStream {
        Box::pin(futures_util::stream::unfold(
            Sub {
                rx: self.inner.bus.subscribe(),
                bus: self.inner.bus.clone(),
                filter,
                last: HashMap::new(),
                backlog: VecDeque::new(),
            },
            next_event,
        ))
    }

    /// Cancels every session, kills its shells and flushes the writer (§4.7).
    pub async fn shutdown(&self) -> Result<()> {
        let entries: Vec<Arc<SessionEntry>> =
            self.inner.sessions.lock().await.values().cloned().collect();
        for e in &entries {
            e.rt.closing.store(true, Ordering::SeqCst);
            e.rt.cancel_turn_token();
            e.cancel.cancel();
        }
        for e in &entries {
            for sh in e.rt.deps.shells.list().await {
                let _ = e.rt.deps.shells.kill(&ShellId::new(sh.id)).await;
            }
            let _ = tokio::time::timeout(Duration::from_secs(3), e.rt.wait_idle()).await;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            let mut alive = false;
            for e in &entries {
                alive |=
                    e.rt.deps
                        .shells
                        .list()
                        .await
                        .iter()
                        .any(|i| i.status == "running" || i.status == "waiting_input");
            }
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = tokio::time::timeout(Duration::from_secs(3), self.inner.store.barrier()).await;
        Ok(())
    }

    /// The startup configuration issues (shown by `dg-cli --dump-config`).
    #[must_use]
    pub fn config_issues(&self) -> Vec<ConfigIssue> {
        self.inner.config.startup_issues()
    }
}

/// Phase-2 hooks that do not exist yet (§21). They exist so the UI can call them
/// unconditionally and only handle the error while the phase is unfinished.
macro_rules! phase_stub {
    ($name:ident, $phase:literal) => {
        impl Core {
            #[doc = concat!("Not available before phase ", $phase, ".")]
            pub fn $name(&self) -> Result<()> {
                Err(DgError::InvalidArgument(format!(
                    "not available before phase {}",
                    $phase
                )))
            }
        }
    };
}

phase_stub!(resolve_review, 4);
phase_stub!(confirm, 2);
phase_stub!(git, 6);
phase_stub!(term_open, 6);
phase_stub!(unpin_image, 3);
phase_stub!(apply_memory_now, 4);

fn default_backend() -> Arc<dyn KeepAwakeBackend> {
    #[cfg(windows)]
    {
        Arc::new(crate::keepawake::Win32Backend::new())
    }
    #[cfg(not(windows))]
    {
        Arc::new(crate::keepawake::NoopBackend)
    }
}

async fn build_redactor(store: &Store) -> dg_types::Redactor {
    let mut values = Vec::new();
    if let Ok(ids) = store.list_secret_ids().await {
        for id in ids {
            if let Ok(secret) = store.get_secret(id).await {
                values.push(secret.to_string());
            }
        }
    }
    dg_types::Redactor::new(&values)
}

/// `sessions.meta_json["settings"]` as a layer (§27.1 case E).
#[must_use]
pub fn session_settings(meta_json: &str) -> serde_json::Map<String, serde_json::Value> {
    serde_json::from_str::<serde_json::Value>(meta_json)
        .ok()
        .and_then(|v| {
            v.get("settings")
                .and_then(serde_json::Value::as_object)
                .cloned()
        })
        .unwrap_or_default()
}

struct Sub {
    rx: tokio::sync::broadcast::Receiver<Event>,
    bus: EventBus,
    filter: EventFilter,
    last: HashMap<SessionId, u64>,
    backlog: VecDeque<Event>,
}

async fn next_event(mut st: Sub) -> Option<(Event, Sub)> {
    loop {
        if let Some(e) = st.backlog.pop_front() {
            return Some((e, st));
        }
        match st.rx.recv().await {
            Ok(ev) if !st.filter.accepts(&ev) => continue,
            Ok(ev) => {
                if ev.seq != 0 {
                    let last = st.last.get(&ev.session_id).copied();
                    match last {
                        Some(l) if ev.seq <= l => continue,
                        Some(l) if ev.seq > l + 1 => {
                            if let Ok(fill) = st.bus.events_since(&ev.session_id, l, 100_000).await
                            {
                                st.backlog.extend(
                                    fill.into_iter().filter(|f| f.seq > l && f.seq < ev.seq),
                                );
                            }
                        }
                        _ => {}
                    }
                    st.last.insert(ev.session_id.clone(), ev.seq);
                }
                st.backlog.push_back(ev);
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                for (sid, l) in st.last.clone() {
                    if let Ok(fill) = st.bus.events_since(&sid, l, 100_000).await {
                        for f in fill {
                            st.last.insert(sid.clone(), f.seq);
                            st.backlog.push_back(f);
                        }
                    }
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
        }
    }
}
