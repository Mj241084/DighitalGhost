//! Derived run status and wait accounting (§5.3, §17.10).
//!
//! The watcher derives the main run's status from bus events and accumulates the
//! union of wait intervals (not the sum of overlapping ones).

use std::collections::HashSet;
use std::sync::Weak;
use std::time::Instant;

use dg_types::{Event, EventKind};
use tokio::sync::broadcast::{Receiver, error::RecvError};

use crate::runtime::RunRuntime;

/// Spawns the status watcher for `rt`, consuming a bus subscription.
pub fn spawn_status_watcher(rt: Weak<RunRuntime>, mut rx: Receiver<Event>) {
    tokio::spawn(async move {
        let (mut perms, mut questions): (HashSet<String>, HashSet<String>) = Default::default();
        let mut net_open = false;
        let mut wait_since: Option<Instant> = None;
        let mut last = "running";
        loop {
            let ev = match rx.recv().await {
                Ok(e) => e,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return,
            };
            let Some(rt) = rt.upgrade() else { return };
            if ev.run_id.as_ref() != Some(&rt.deps.run_id) {
                continue;
            }
            match &ev.kind {
                EventKind::PermissionRequested { req_id, .. } => {
                    perms.insert(req_id.to_string());
                }
                EventKind::PermissionResolved { req_id, .. } => {
                    perms.remove(req_id.as_str());
                }
                EventKind::QuestionAsked { req_id, .. } => {
                    questions.insert(req_id.to_string());
                }
                EventKind::QuestionAnswered { req_id, .. } => {
                    questions.remove(req_id.as_str());
                }
                EventKind::NetworkState { scope, state, .. } if scope.as_str() == "endpoint" => {
                    net_open = state == "open";
                }
                EventKind::ShellExited { .. } => {
                    crate::turn::on_shell_exited(&rt, &ev).await;
                    continue;
                }
                _ => continue,
            }
            let waiting = !perms.is_empty() || !questions.is_empty();
            match (waiting, wait_since) {
                (true, None) => wait_since = Some(Instant::now()),
                (false, Some(t)) => {
                    rt.wait
                        .add(u64::try_from(t.elapsed().as_millis()).unwrap_or(0));
                    wait_since = None;
                }
                _ => {}
            }
            let status = if net_open {
                "waiting_network"
            } else if !questions.is_empty() {
                "waiting_user"
            } else if !perms.is_empty() {
                "waiting_permission"
            } else {
                "running"
            };
            if status != last && rt.state.lock().await.busy {
                last = status;
                let _ = rt
                    .deps
                    .store
                    .update_run_status(&rt.deps.run_id, status)
                    .await;
            }
        }
    });
}
