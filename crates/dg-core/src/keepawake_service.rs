//! The keep-awake service: one task on the bus plus a ticker (§9.5).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dg_bus::EventBus;
use dg_types::{EventKind, SessionId};

use crate::keepawake::{Effect, KeepAwake, KeepAwakeBackend, KeepAwakeConfig};
use crate::settings::ConfigService;

fn read_config(cfg: &ConfigService) -> KeepAwakeConfig {
    let e = cfg.effective();
    KeepAwakeConfig {
        enabled: e.b("keep_awake_while_running"),
        release_s: e.u("keep_awake.release_s"),
        max_wait_s: e.u("keep_awake.max_wait_s"),
        warn_lead_s: e.u("keep_awake.warn_lead_s"),
    }
}

/// Spawns the keep-awake task. It never blocks anything else and stops with the bus.
pub fn spawn(
    bus: EventBus,
    cfg: Arc<ConfigService>,
    backend: Arc<dyn KeepAwakeBackend>,
    tick_ms: u64,
) {
    let mut rx = bus.subscribe();
    tokio::spawn(async move {
        let mut ka = KeepAwake::new(read_config(&cfg), Instant::now());
        // req_id -> session, so the warning Notice reaches the waiting session (§22).
        let mut waiting: HashMap<String, SessionId> = HashMap::new();
        let mut tick = tokio::time::interval(Duration::from_millis(tick_ms.max(10)));
        loop {
            tokio::select! {
                ev = rx.recv() => match ev {
                    Ok(e) => {
                        match &e.kind {
                            EventKind::PermissionRequested { req_id, .. }
                            | EventKind::QuestionAsked { req_id, .. } => {
                                waiting.insert(req_id.to_string(), e.session_id.clone());
                            }
                            EventKind::PermissionResolved { req_id, .. }
                            | EventKind::QuestionAnswered { req_id, .. } => {
                                waiting.remove(req_id.as_str());
                            }
                            _ => {}
                        }
                        ka.on_event(&e.kind, Instant::now());
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
                _ = tick.tick() => {
                    ka.set_config(read_config(&cfg));
                    for fx in ka.tick(Instant::now()) {
                        match fx {
                            Effect::Hold => backend.set(true),
                            Effect::Release => backend.set(false),
                            Effect::WarnRelease { minutes_left } => {
                                let sessions: HashSet<SessionId> =
                                    waiting.values().cloned().collect();
                                for sid in sessions {
                                    let _ = bus.publish(
                                        &sid,
                                        None,
                                        None,
                                        EventKind::Notice {
                                            level: "warn".to_owned(),
                                            text: format!(
                                                "Keep-awake will be released in {minutes_left} min; the system may sleep."
                                            ),
                                        },
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        backend.set(false);
    });
}
