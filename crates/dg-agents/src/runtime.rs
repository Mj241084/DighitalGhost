//! The run runtime: settings, dependencies, run state, and the turn driver (§6.1, §6.6).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::Duration;

use dg_permissions::{PathPolicy, PermissionEngine, ShellFlavor};
use dg_store::{ModelRow, Store};
use dg_tools::{Guard, ShellManager, ToolRegistry, ToolSettings};
use dg_types::*;
use futures_util::FutureExt;
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;

use crate::history::History;
use crate::tokens::TokenState;

/// Tunables of the agent loop, mirrored from the Settings Registry
/// (§28.1–§28.4). `dg-core` fills them from the registry.
#[derive(Debug, Clone)]
pub struct AgentSettings {
    pub max_steps_main: u32,
    pub max_steps_sub: u32,
    pub empty_response_retries: u32,
    pub auto_compact: bool,
    pub compact_threshold: f64,
    pub keep_turns: u32,
    pub summary_max_tokens: u32,
    pub fallback_window_tokens: u32,
    pub prune_result_chars: usize,
    pub image_tokens_estimate: u32,
    pub ctx_warn_yellow: f64,
    pub ctx_warn_red: f64,
    pub tools_parallel_max: usize,
    pub stale_check_max_files: u32,
    pub date_reminder: bool,
    pub wake_on_shell_exit: bool,
    pub cache_hints: bool,
    pub git_path: String,
    pub git_status_timeout_ms: u64,
}

impl AgentSettings {
    /// Characters charged for one image before its real cost is known (§6.5).
    #[must_use]
    pub fn image_chars(&self) -> usize {
        self.image_tokens_estimate as usize * 4
    }
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            max_steps_main: 200,
            max_steps_sub: 60,
            empty_response_retries: 1,
            auto_compact: true,
            compact_threshold: 0.80,
            keep_turns: 4,
            summary_max_tokens: 2500,
            fallback_window_tokens: 100_000,
            prune_result_chars: 2000,
            image_tokens_estimate: 1500,
            ctx_warn_yellow: 0.70,
            ctx_warn_red: 0.90,
            tools_parallel_max: 8,
            stale_check_max_files: 200,
            date_reminder: true,
            wake_on_shell_exit: false,
            cache_hints: true,
            git_path: "git".to_owned(),
            git_status_timeout_ms: 2000,
        }
    }
}

/// Current model, effort and mode of a run (§7.8, §8.4).
#[derive(Clone, Debug)]
pub struct Selection {
    pub model_id: Option<ModelId>,
    pub effort: Option<Effort>,
    pub mode: Mode,
}

/// Input queued for a run (§6.6).
#[derive(Debug, Clone)]
pub enum InboxItem {
    /// Message typed by the user (UI or Telegram).
    User {
        text: String,
        attachments: Vec<Block>,
        origin: Origin,
    },
    /// App-generated wake-up input (finished background agent, phase 3).
    System { text: String },
}

impl InboxItem {
    /// Splits the item into its parts.
    #[must_use]
    pub fn parts(&self) -> (String, Vec<Block>, Origin) {
        match self {
            Self::User {
                text,
                attachments,
                origin,
            } => (text.clone(), attachments.clone(), origin.clone()),
            Self::System { text } => (text.clone(), vec![], Origin::System),
        }
    }
}

/// Busy flag and pending user input of a run.
#[derive(Default)]
pub struct RunState {
    pub busy: bool,
    pub inbox: VecDeque<InboxItem>,
}

/// What [`RunRuntime::submit`] did with the input.
#[derive(Debug, PartialEq, Eq)]
pub enum SubmitOutcome {
    Started,
    Queued,
}

/// Accumulates the waiting time of a turn (§5.3, §17.10).
#[derive(Default)]
pub struct WaitClock(AtomicU64);

impl WaitClock {
    /// Adds waited milliseconds.
    pub fn add(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }

    /// Total waited milliseconds of the current turn.
    #[must_use]
    pub fn total_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }

    /// Resets the clock at turn start.
    pub fn reset(&self) {
        self.0.store(0, Ordering::SeqCst);
    }
}

/// Everything a run needs from the layers below it.
pub struct RunDeps {
    pub session_id: SessionId,
    pub project_id: ProjectId,
    pub run_id: RunId,
    pub project_root: PathBuf,
    pub store: Store,
    pub events: Arc<dyn EventSink>,
    pub model: Arc<dyn ModelCaller>,
    pub registry: Arc<ToolRegistry>,
    pub permissions: PermissionEngine,
    pub guard: Arc<Guard>,
    pub shells: Arc<ShellManager>,
    pub policy: Arc<PathPolicy>,
    pub redactor: Arc<RwLock<Redactor>>,
    pub tool_settings: ToolSettings,
    pub settings: AgentSettings,
    pub shell_flavor: ShellFlavor,
    pub project_trusted: bool,
    /// Frozen system prompt snapshot (§6.4).
    pub system_prompt: String,
    pub is_main: bool,
    pub permission_timeout: Option<Duration>,
    pub max_payload_bytes: usize,
}

impl RunDeps {
    /// Publishes an event for this run.
    pub fn emit(&self, turn: Option<&TurnId>, kind: EventKind) {
        self.events
            .emit(&self.session_id, Some(&self.run_id), turn, kind);
    }

    /// Applies the secret redactor (§19.3).
    #[must_use]
    pub fn redact(&self, s: &str) -> String {
        self.redactor
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .redact(s)
    }
}

/// One run's live state.
pub struct RunRuntime {
    pub deps: RunDeps,
    pub state: Mutex<RunState>,
    pub history: Mutex<History>,
    pub selection: RwLock<Selection>,
    pub tokens: StdMutex<TokenState>,
    pub pending_reminders: StdMutex<Vec<String>>,
    pub turn_cancel: StdMutex<Option<CancellationToken>>,
    pub current_turn: StdMutex<Option<TurnId>>,
    pub session_cancel: CancellationToken,
    pub wait: WaitClock,
    pub total_steps: AtomicU32,
    pub closing: AtomicBool,
    idle: Notify,
}

impl RunRuntime {
    /// Creates the runtime of one run.
    #[must_use]
    pub fn new(
        deps: RunDeps,
        selection: Selection,
        history: History,
        total_steps: u32,
        session_cancel: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            deps,
            state: Mutex::default(),
            history: Mutex::new(history),
            selection: RwLock::new(selection),
            tokens: StdMutex::default(),
            pending_reminders: StdMutex::default(),
            turn_cancel: StdMutex::default(),
            current_turn: StdMutex::default(),
            session_cancel,
            wait: WaitClock::default(),
            total_steps: AtomicU32::new(total_steps),
            closing: AtomicBool::new(false),
            idle: Notify::new(),
        })
    }

    /// The model row selected for this session (§7.8).
    pub async fn selected_model(&self) -> Result<ModelRow> {
        let id = crate::lock_sel(self).model_id.ok_or_else(|| {
            DgError::InvalidArgument(
                "no model selected for this session; choose one first".to_owned(),
            )
        })?;
        self.deps.store.get_model(&id).await?.ok_or_else(|| {
            DgError::NotFound(format!("model {id} no longer exists; choose another"))
        })
    }

    /// A message arriving mid-turn is queued; on an idle run it starts a turn (§6.6).
    pub async fn submit(self: &Arc<Self>, item: InboxItem) -> Result<SubmitOutcome> {
        let mut st = self.state.lock().await;
        if self.closing.load(Ordering::SeqCst) {
            return Err(DgError::Cancelled);
        }
        if st.busy {
            let (text, attachments, origin) = item.parts();
            self.deps.emit(
                None,
                EventKind::InboundMessage {
                    origin,
                    text_preview: text.chars().take(200).collect(),
                    attachments: vec![serde_json::json!({ "blocks": attachments.len() })],
                },
            );
            st.inbox.push_back(item);
            return Ok(SubmitOutcome::Queued);
        }
        st.busy = true;
        self.deps
            .store
            .update_run_status(&self.deps.run_id, "running")
            .await?;
        drop(st);
        let rt = Arc::clone(self);
        tokio::spawn(async move { rt.drive(item).await });
        Ok(SubmitOutcome::Started)
    }

    /// Runs the first turn and every queued one, then transitions to idle (§6.1).
    async fn drive(self: Arc<Self>, first: InboxItem) {
        let mut next = Some(first);
        while let Some(item) = next.take() {
            let outcome = std::panic::AssertUnwindSafe(crate::turn::run_turn(&self, item))
                .catch_unwind()
                .await;
            if outcome.is_err() {
                // Read the turn id out of the lock first: the guard must not live across an await.
                let current = crate::lock(&self.current_turn).take();
                if let Some(t) = current {
                    let _ = self
                        .deps
                        .store
                        .finish_turn(&t, "failed", 0, self.wait.total_ms())
                        .await;
                }
                self.deps.emit(
                    None,
                    EventKind::Error {
                        scope: "agent".to_owned(),
                        message: "internal error: the agent loop panicked; the turn was aborted"
                            .to_owned(),
                        retryable: false,
                    },
                );
            }
            // finish_turn + transition to idle + inbox check are ONE critical section (§6.1).
            let mut st = self.state.lock().await;
            if self.closing.load(Ordering::SeqCst) {
                st.inbox.clear();
            }
            match st.inbox.pop_front() {
                Some(n) => next = Some(n),
                None => {
                    st.busy = false;
                    let _ = self
                        .deps
                        .store
                        .update_run_status(&self.deps.run_id, "idle")
                        .await;
                    drop(st);
                    self.idle.notify_waiters();
                }
            }
        }
    }

    /// Cancels the running turn (§6.6).
    pub fn cancel_turn_token(&self) {
        if let Some(t) = crate::lock(&self.turn_cancel).as_ref() {
            t.cancel();
        }
    }

    /// Waits until the run is idle (no turn running).
    pub async fn wait_idle(&self) {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.state.lock().await.busy {
                return;
            }
            notified.await;
        }
    }

    /// Manual `/compact` — only on an idle run; holds `busy` so no turn starts meanwhile.
    pub async fn compact_now(self: &Arc<Self>) -> Result<()> {
        {
            let mut st = self.state.lock().await;
            if st.busy {
                return Err(DgError::InvalidArgument(
                    "the session is busy; compact when it is idle".to_owned(),
                ));
            }
            st.busy = true;
        }
        let r = crate::compaction::run(self, None, crate::compaction::Reason::Manual).await;
        let mut st = self.state.lock().await;
        st.busy = false;
        drop(st);
        self.idle.notify_waiters();
        r.map(|_| ())
    }

    /// Phase-3 hook: a sub-agent report taints this run only when the child run was tainted (§19.2).
    pub async fn taint_from_report(&self, child_tainted: bool) -> Result<()> {
        if child_tainted {
            crate::turn::mark_tainted(self, "agent_report").await
        } else {
            Ok(())
        }
    }
}
