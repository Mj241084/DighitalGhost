//! Keep-awake state machine and Windows backend (§9.5).
//!
//! The core is a pure state machine that takes time from the outside, so it can be
//! unit tested with fake instants. `SetThreadExecutionState` is per-thread, so the
//! Win32 backend owns one dedicated thread.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use dg_types::EventKind;

/// What the service should do after a tick.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Effect {
    /// Hold the system awake.
    Hold,
    /// Let the system sleep again.
    Release,
    /// Tell the user the hold is about to expire.
    WarnRelease {
        /// Whole minutes left before the release.
        minutes_left: u64,
    },
}

/// Platform hook that actually holds or releases the sleep state.
pub trait KeepAwakeBackend: Send + Sync {
    /// Applies the hold state.
    fn set(&self, hold: bool);
}

/// Tunables from the registry (§28.1).
#[derive(Debug, Clone, Copy)]
pub struct KeepAwakeConfig {
    /// `keep_awake_while_running`.
    pub enabled: bool,
    /// `keep_awake.release_s`.
    pub release_s: u64,
    /// `keep_awake.max_wait_s`.
    pub max_wait_s: u64,
    /// `keep_awake.warn_lead_s`.
    pub warn_lead_s: u64,
}

impl Default for KeepAwakeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            release_s: 60,
            max_wait_s: 28_800,
            warn_lead_s: 600,
        }
    }
}

/// A backend that does nothing (non-Windows, and tests that only inspect effects).
#[derive(Debug, Default)]
pub struct NoopBackend;

impl KeepAwakeBackend for NoopBackend {
    fn set(&self, _hold: bool) {}
}

/// True for events that are bookkeeping rather than fresh activity (§9.5).
///
/// `Notice` in particular is how the service announces its own ceiling; counting it
/// as activity would re-arm the cap and the warning would loop forever.
fn is_bookkeeping(kind: &EventKind) -> bool {
    kind.is_ephemeral()
        || matches!(
            kind,
            EventKind::Notice { .. }
                | EventKind::UsageRecorded { .. }
                | EventKind::ContextWarning { .. }
                | EventKind::NetworkState { .. }
                | EventKind::McpStatus { .. }
                | EventKind::SettingsChanged { .. }
                | EventKind::ContextCompacted { .. }
                | EventKind::RunTainted { .. }
                | EventKind::FallbackSwitched { .. }
                | EventKind::ModelCallStarted { .. }
                | EventKind::ModelCallFinished { .. }
        )
}

/// Pure keep-awake state machine.
pub struct KeepAwake {
    cfg: KeepAwakeConfig,
    active_turns: i64,
    live_shells: i64,
    waiting: HashSet<String>,
    last_activity: Instant,
    idle_since: Option<Instant>,
    held: bool,
    warned: bool,
}

impl KeepAwake {
    /// Creates the machine; `now` seeds the idle clock.
    #[must_use]
    pub fn new(cfg: KeepAwakeConfig, now: Instant) -> Self {
        Self {
            cfg,
            active_turns: 0,
            live_shells: 0,
            waiting: HashSet::new(),
            last_activity: now,
            idle_since: Some(now),
            held: false,
            warned: false,
        }
    }

    /// Applies live settings changes on the next tick (§27.2).
    pub fn set_config(&mut self, cfg: KeepAwakeConfig) {
        self.cfg = cfg;
    }

    /// Current configuration.
    #[must_use]
    pub fn config(&self) -> KeepAwakeConfig {
        self.cfg
    }

    /// Feeds one bus event. Anything that is not bookkeeping counts as fresh activity
    /// and re-arms the waiting cap.
    pub fn on_event(&mut self, kind: &EventKind, now: Instant) {
        if is_bookkeeping(kind) {
            return;
        }
        self.last_activity = now;
        self.warned = false;
        match kind {
            EventKind::TurnStarted { .. } => self.active_turns += 1,
            EventKind::TurnFinished { .. } => self.active_turns = (self.active_turns - 1).max(0),
            EventKind::ShellStarted { .. } => self.live_shells += 1,
            EventKind::ShellExited { .. } => self.live_shells = (self.live_shells - 1).max(0),
            EventKind::PermissionRequested { req_id, .. }
            | EventKind::QuestionAsked { req_id, .. } => {
                self.waiting.insert(req_id.to_string());
            }
            EventKind::PermissionResolved { req_id, .. }
            | EventKind::QuestionAnswered { req_id, .. } => {
                self.waiting.remove(req_id.as_str());
            }
            _ => {}
        }
    }

    /// Advances the clock and returns the effects to apply.
    pub fn tick(&mut self, now: Instant) -> Vec<Effect> {
        let mut fx = vec![];
        if !self.cfg.enabled {
            if self.held {
                self.held = false;
                fx.push(Effect::Release);
            }
            return fx;
        }
        let waiting_all = self.active_turns > 0
            && i64::try_from(self.waiting.len()).unwrap_or(0) >= self.active_turns;
        let strong = self.live_shells > 0 || (self.active_turns > 0 && !waiting_all);
        let want = if strong {
            true
        } else if waiting_all {
            let age = now.duration_since(self.last_activity);
            let cap = Duration::from_secs(self.cfg.max_wait_s);
            let lead = Duration::from_secs(self.cfg.warn_lead_s);
            if age + lead >= cap && !self.warned && age < cap {
                self.warned = true;
                fx.push(Effect::WarnRelease {
                    minutes_left: (cap - age).as_secs().div_ceil(60),
                });
            }
            age < cap
        } else {
            let since = *self.idle_since.get_or_insert(now);
            now.duration_since(since) < Duration::from_secs(self.cfg.release_s)
        };
        if strong || waiting_all {
            self.idle_since = None;
        } else if self.idle_since.is_none() {
            self.idle_since = Some(now);
        }
        if want != self.held {
            self.held = want;
            fx.push(if want { Effect::Hold } else { Effect::Release });
        }
        fx
    }

    /// True while the system is being held awake.
    #[must_use]
    pub fn is_held(&self) -> bool {
        self.held
    }
}

/// Records every hold/release call (tests).
#[derive(Debug, Default)]
pub struct RecordingBackend {
    /// One entry per `set` call.
    pub calls: std::sync::Mutex<Vec<bool>>,
}

impl RecordingBackend {
    /// The recorded hold states, in order.
    #[must_use]
    pub fn calls(&self) -> Vec<bool> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl KeepAwakeBackend for RecordingBackend {
    fn set(&self, hold: bool) {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(hold);
    }
}

/// Win32 backend: applies the execution state on its own thread (§9.5).
#[cfg(windows)]
pub struct Win32Backend {
    tx: std::sync::mpsc::Sender<bool>,
}

#[cfg(windows)]
impl Win32Backend {
    /// Spawns the dedicated thread that owns `SetThreadExecutionState`.
    #[must_use]
    pub fn new() -> Self {
        use windows::Win32::System::Power::{
            ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
        };
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        std::thread::Builder::new()
            .name("dg-keepawake".to_owned())
            .spawn(move || {
                while let Ok(hold) = rx.recv() {
                    // SAFETY: plain Win32 call without pointers.
                    unsafe {
                        SetThreadExecutionState(if hold {
                            ES_CONTINUOUS | ES_SYSTEM_REQUIRED
                        } else {
                            ES_CONTINUOUS
                        });
                    }
                }
                // SAFETY: plain Win32 call without pointers.
                unsafe {
                    SetThreadExecutionState(ES_CONTINUOUS);
                }
            })
            .ok();
        Self { tx }
    }
}

#[cfg(windows)]
impl Default for Win32Backend {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
impl KeepAwakeBackend for Win32Backend {
    fn set(&self, hold: bool) {
        let _ = self.tx.send(hold);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dg_types::ReqId;

    fn cfg() -> KeepAwakeConfig {
        KeepAwakeConfig {
            enabled: true,
            release_s: 1,
            max_wait_s: 4,
            warn_lead_s: 1,
        }
    }

    fn turn_started() -> EventKind {
        EventKind::TurnStarted {
            turn_id: dg_types::TurnId::new("t1"),
            idx: 0,
            origin: dg_types::Origin::Ui,
            text_preview: "hi".to_owned(),
        }
    }

    fn question(req: &str) -> EventKind {
        EventKind::QuestionAsked {
            req_id: ReqId::new(req),
            questions: serde_json::json!([]),
        }
    }

    fn notice() -> EventKind {
        EventKind::Notice {
            level: "warn".to_owned(),
            text: "x".to_owned(),
        }
    }

    /// No activity: the hold is released after `release_s`.
    #[test]
    fn idle_run_releases_after_the_delay() {
        let t0 = Instant::now();
        let mut ka = KeepAwake::new(cfg(), t0);
        assert_eq!(ka.tick(t0), vec![Effect::Hold]);
        let fx = ka.tick(t0 + Duration::from_secs(2));
        assert_eq!(fx, vec![Effect::Release]);
    }

    /// A turn waiting on the user holds, warns before the cap, then releases at it.
    #[test]
    fn waiting_turn_holds_warns_and_then_releases_at_the_cap() {
        let t0 = Instant::now();
        let mut ka = KeepAwake::new(cfg(), t0);
        ka.on_event(&turn_started(), t0);
        ka.on_event(&question("q1"), t0);
        assert_eq!(ka.tick(t0), vec![Effect::Hold]);

        // 3s in: cap is 4s and the lead is 1s, so the warning fires.
        let fx = ka.tick(t0 + Duration::from_secs(3));
        assert_eq!(
            fx,
            vec![Effect::WarnRelease { minutes_left: 1 }],
            "the warning must fire once"
        );
        // The warning Notice itself must not re-arm the cap.
        ka.on_event(&notice(), t0 + Duration::from_secs(3));
        assert!(
            ka.tick(t0 + Duration::from_secs(3)).is_empty(),
            "no second warning"
        );

        let fx = ka.tick(t0 + Duration::from_secs(5));
        assert_eq!(fx, vec![Effect::Release]);
    }

    /// Fresh user activity after a release holds the system again.
    #[test]
    fn activity_after_a_release_holds_again() {
        let t0 = Instant::now();
        let mut ka = KeepAwake::new(cfg(), t0);
        assert_eq!(ka.tick(t0), vec![Effect::Hold]);
        assert_eq!(ka.tick(t0 + Duration::from_secs(2)), vec![Effect::Release]);
        ka.on_event(&turn_started(), t0 + Duration::from_secs(3));
        assert_eq!(ka.tick(t0 + Duration::from_secs(3)), vec![Effect::Hold]);
    }

    /// A live shell keeps the system awake far beyond the waiting cap.
    #[test]
    fn a_live_shell_outlives_the_wait_cap() {
        let t0 = Instant::now();
        let mut ka = KeepAwake::new(cfg(), t0);
        ka.on_event(
            &EventKind::ShellStarted {
                shell_id: dg_types::ShellId::new("sh_1"),
                shell_kind: "background".to_owned(),
                command: "sleep".to_owned(),
                cwd: ".".to_owned(),
            },
            t0,
        );
        assert_eq!(ka.tick(t0), vec![Effect::Hold]);
        assert!(ka.tick(t0 + Duration::from_secs(600)).is_empty());
        assert!(ka.is_held());
    }

    /// Disabling the feature releases an existing hold.
    #[test]
    fn disabling_releases() {
        let t0 = Instant::now();
        let mut ka = KeepAwake::new(cfg(), t0);
        ka.on_event(&turn_started(), t0);
        assert_eq!(ka.tick(t0), vec![Effect::Hold]);
        ka.set_config(KeepAwakeConfig {
            enabled: false,
            ..cfg()
        });
        assert_eq!(ka.tick(t0), vec![Effect::Release]);
    }

    /// The recording backend sees exactly the applied effects.
    #[test]
    fn recording_backend_sees_the_effects() {
        let t0 = Instant::now();
        let backend = RecordingBackend::default();
        let mut ka = KeepAwake::new(cfg(), t0);
        ka.on_event(&turn_started(), t0);
        for fx in ka.tick(t0) {
            backend.set(fx == Effect::Hold);
        }
        assert_eq!(backend.calls(), vec![true]);
    }
}
