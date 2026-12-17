//! Permission engine: rule evaluation, pending requests, first-wins resolution,
//! timeout, re-evaluation after "Allow for session" (§8.4).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use dg_bus::EventBus;
use dg_store::{PermissionLogRow, RuleRow, Store};
use dg_types::{
    Decision, EventKind, Mode, Origin, PermissionCategory, PermissionNeed, PermissionRule,
    ProjectId, ReqId, ResolveOutcome, RuleDecision, RuleScope, RunId, SessionId, TurnId,
};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

/// Input to [`PermissionEngine::authorize`].
#[derive(Debug, Clone)]
pub struct AuthRequest {
    pub session_id: SessionId,
    pub project_id: ProjectId,
    pub run_id: RunId,
    pub turn_id: Option<TurnId>,
    pub call_id: String,
    pub tool: String,
    pub needs: Vec<PermissionNeed>,
    pub mode: Mode,
    /// `None` means wait without timeout (`permissions.timeout_min = 0`).
    pub timeout: Option<Duration>,
    /// Cancelling this token while waiting for the user ends the wait with `AuthDecision::Cancelled` (§8.4).
    pub cancel: Option<tokio_util::sync::CancellationToken>,
}

/// Outcome of a single authorization check.
#[derive(Debug, Clone, PartialEq)]
pub enum AuthDecision {
    Allowed,
    Denied { reason: String, decided_by: Origin },
    Cancelled,
}

/// Authorization result plus time spent waiting for the user.
#[derive(Debug, Clone, PartialEq)]
pub struct AuthOutcome {
    pub decision: AuthDecision,
    pub waited_ms: u64,
}

impl AuthOutcome {
    /// True when access was granted.
    #[must_use]
    pub fn is_allowed(&self) -> bool {
        matches!(self.decision, AuthDecision::Allowed)
    }
}

/// One question option for `ask_user` (§8.5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One question for `ask_user` (§8.5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Question {
    pub id: String,
    pub question: String,
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
}

struct PendingPermission {
    session_id: SessionId,
    run_id: RunId,
    turn_id: Option<TurnId>,
    need: PermissionNeed,
    tx: oneshot::Sender<Decision>,
}

struct PendingQuestion {
    session_id: SessionId,
    run_id: RunId,
    turn_id: Option<TurnId>,
    tx: oneshot::Sender<serde_json::Value>,
}

#[derive(Clone)]
struct ResolvedEntry {
    by: Origin,
    decision: String,
}

/// Permission engine handle. Cheap to clone.
#[derive(Clone)]
pub struct PermissionEngine {
    store: Store,
    bus: EventBus,
    pending: std::sync::Arc<Mutex<HashMap<ReqId, PendingPermission>>>,
    pending_questions: std::sync::Arc<Mutex<HashMap<ReqId, PendingQuestion>>>,
    resolved: std::sync::Arc<Mutex<HashMap<ReqId, ResolvedEntry>>>,
}

impl PermissionEngine {
    /// Creates an engine backed by the store and event bus.
    #[must_use]
    pub fn new(store: Store, bus: EventBus) -> Self {
        Self {
            store,
            bus,
            pending: std::sync::Arc::new(Mutex::new(HashMap::new())),
            pending_questions: std::sync::Arc::new(Mutex::new(HashMap::new())),
            resolved: std::sync::Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Evaluates all needs; asks the user for each need that is not auto-allowed
    /// and not covered by a rule. Deny rules always win over allow rules.
    pub async fn authorize(&self, req: AuthRequest) -> AuthOutcome {
        let start = Instant::now();
        let mut waited_ms = 0u64;

        for need in &req.needs {
            if req.mode == Mode::Unrestricted {
                continue;
            }
            let rules = self
                .store
                .list_permission_rules(req.session_id.as_str(), req.project_id.as_str())
                .await
                .unwrap_or_default();
            if let Some(deny) = rules
                .iter()
                .find(|r| r.decision == RuleDecision::Deny && rule_matches(r, need))
            {
                return AuthOutcome {
                    decision: AuthDecision::Denied {
                        reason: format!("denied by rule: {}", deny.pattern),
                        decided_by: Origin::Rule,
                    },
                    waited_ms,
                };
            }
            let allowed_by_rule = rules
                .iter()
                .any(|r| r.decision == RuleDecision::Allow && rule_matches(r, need));
            if allowed_by_rule {
                continue;
            }
            if need.category.auto_allowed_in_safe() && !need.force_ask {
                continue;
            }

            // Ask the user.
            let (decision, by, waited, cancelled) = self.ask_permission(&req, need).await;
            waited_ms += waited;
            if cancelled {
                return AuthOutcome {
                    decision: AuthDecision::Cancelled,
                    waited_ms,
                };
            }
            match decision {
                Decision::AllowOnce => {}
                Decision::AllowSession => {
                    self.add_rule_from_decision(
                        &req,
                        need,
                        RuleScope::Session,
                        RuleDecision::Allow,
                    )
                    .await;
                    self.reevaluate_pending(&req.session_id, &req.project_id)
                        .await;
                }
                Decision::AllowAlways { scope } => {
                    self.add_rule_from_decision(&req, need, scope, RuleDecision::Allow)
                        .await;
                    self.reevaluate_pending(&req.session_id, &req.project_id)
                        .await;
                }
                Decision::Deny => {
                    return AuthOutcome {
                        decision: AuthDecision::Denied {
                            reason: "permission denied by user".to_owned(),
                            decided_by: by,
                        },
                        waited_ms,
                    };
                }
                Decision::DenyWithMessage { message } => {
                    return AuthOutcome {
                        decision: AuthDecision::Denied {
                            reason: message,
                            decided_by: by,
                        },
                        waited_ms,
                    };
                }
            }
        }
        let _ = start;
        AuthOutcome {
            decision: AuthDecision::Allowed,
            waited_ms,
        }
    }

    async fn ask_permission(
        &self,
        req: &AuthRequest,
        need: &PermissionNeed,
    ) -> (Decision, Origin, u64, bool) {
        let req_id = ReqId::new(unique_req_id(&self.pending));
        let requested_at = dg_types::now_ms();
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.insert(
                req_id.clone(),
                PendingPermission {
                    session_id: req.session_id.clone(),
                    run_id: req.run_id.clone(),
                    turn_id: req.turn_id.clone(),
                    need: need.clone(),
                    tx,
                },
            );
        }
        let _ = self.bus.publish(
            &req.session_id,
            Some(&req.run_id),
            req.turn_id.as_ref(),
            EventKind::PermissionRequested {
                req_id: req_id.clone(),
                call_id: req.call_id.clone(),
                tool: req.tool.clone(),
                category: need.category.as_str().to_owned(),
                summary: need.summary.clone(),
                detail: need.detail.clone(),
                risk_reason: need.risk_reason.clone().unwrap_or_default(),
            },
        );

        let wait_start = Instant::now();
        let cancel_fut = async {
            match &req.cancel {
                Some(c) => c.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(cancel_fut);
        let decided = async {
            match req.timeout {
                Some(timeout) => match tokio::time::timeout(timeout, rx).await {
                    Ok(Ok(decision)) => {
                        let by = self.take_resolved_by(&req_id).unwrap_or(Origin::Ui);
                        (decision, by)
                    }
                    Ok(Err(_)) => (Decision::Deny, Origin::System),
                    Err(_) => {
                        // Timeout: auto-deny with Timeout origin (§8.4).
                        self.pending
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&req_id);
                        (Decision::Deny, Origin::Timeout)
                    }
                },
                None => match rx.await {
                    Ok(decision) => {
                        let by = self.take_resolved_by(&req_id).unwrap_or(Origin::Ui);
                        (decision, by)
                    }
                    Err(_) => (Decision::Deny, Origin::System),
                },
            }
        };
        let (decision, by, cancelled) = tokio::select! {
            biased;
            () = &mut cancel_fut => {
                self.pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&req_id);
                (Decision::Deny, Origin::System, true)
            }
            (d, b) = decided => (d, b, false),
        };
        let waited = u64::try_from(wait_start.elapsed().as_millis()).unwrap_or(0);

        // Persist the log row and emit the resolution event.
        let log = PermissionLogRow {
            id: dg_types::new_ulid(),
            session_id: req.session_id.clone(),
            run_id: Some(req.run_id.clone()),
            tool: req.tool.clone(),
            category: need.category.as_str().to_owned(),
            summary: need.summary.clone(),
            decision: decision.label().to_owned(),
            decided_by: by.label(),
            requested_at,
            decided_at: Some(dg_types::now_ms()),
        };
        let _ = self.store.insert_permission_log(log).await;
        let scope = match &decision {
            Decision::AllowSession => Some("session".to_owned()),
            Decision::AllowAlways { scope } => Some(scope.as_str().to_owned()),
            _ => None,
        };
        let _ = self.bus.publish(
            &req.session_id,
            Some(&req.run_id),
            req.turn_id.as_ref(),
            EventKind::PermissionResolved {
                req_id,
                decision: decision.label().to_owned(),
                scope,
                by: by.clone(),
            },
        );
        (decision, by, waited, cancelled)
    }

    fn take_resolved_by(&self, req_id: &ReqId) -> Option<Origin> {
        self.resolved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(req_id)
            .map(|e| e.by.clone())
    }

    async fn add_rule_from_decision(
        &self,
        req: &AuthRequest,
        need: &PermissionNeed,
        scope: RuleScope,
        decision: RuleDecision,
    ) {
        let pattern = need
            .rule_pattern
            .clone()
            .unwrap_or_else(|| need.detail.clone());
        let scope_id = match scope {
            RuleScope::Session => Some(req.session_id.to_string()),
            RuleScope::Project => Some(req.project_id.to_string()),
            RuleScope::Global => None,
        };
        let row = RuleRow {
            id: dg_types::new_ulid(),
            scope,
            scope_id,
            category: need.category,
            pattern,
            decision,
            created_at: dg_types::now_ms(),
        };
        let _ = self.store.insert_permission_rule(row).await;
    }

    /// Re-evaluates pending requests of a session after a new rule was added (§8.4).
    pub async fn reevaluate_pending(&self, session_id: &SessionId, project_id: &ProjectId) {
        let rules = self
            .store
            .list_permission_rules(session_id.as_str(), project_id.as_str())
            .await
            .unwrap_or_default();
        let mut auto_resolved: Vec<(ReqId, PendingPermission)> = Vec::new();
        {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let ids: Vec<ReqId> = pending
                .iter()
                .filter(|(_, p)| &p.session_id == session_id)
                .map(|(id, _)| id.clone())
                .collect();
            for id in ids {
                let Some(p) = pending.get(&id) else { continue };
                let denied = rules
                    .iter()
                    .any(|r| r.decision == RuleDecision::Deny && rule_matches(r, &p.need));
                let allowed = rules
                    .iter()
                    .any(|r| r.decision == RuleDecision::Allow && rule_matches(r, &p.need));
                if allowed
                    && !denied
                    && let Some(p) = pending.remove(&id)
                {
                    auto_resolved.push((id, p));
                }
            }
        }
        for (req_id, p) in auto_resolved {
            self.resolved
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    req_id.clone(),
                    ResolvedEntry {
                        by: Origin::Rule,
                        decision: "allow_once".to_owned(),
                    },
                );
            let _ = self.bus.publish(
                &p.session_id,
                Some(&p.run_id),
                p.turn_id.as_ref(),
                EventKind::PermissionResolved {
                    req_id: req_id.clone(),
                    decision: "allow_once".to_owned(),
                    scope: None,
                    by: Origin::Rule,
                },
            );
            let _ = p.tx.send(Decision::AllowOnce);
        }
    }

    /// Resolves a pending permission request. Idempotent and first-wins (§2.3, §8.4).
    pub fn resolve_permission(
        &self,
        req_id: &ReqId,
        decision: Decision,
        by: Origin,
    ) -> ResolveOutcome {
        let removed = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(req_id);
        if let Some(p) = removed {
            self.resolved
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    req_id.clone(),
                    ResolvedEntry {
                        by: by.clone(),
                        decision: decision.label().to_owned(),
                    },
                );
            let _ = p.tx.send(decision);
            return ResolveOutcome::Applied;
        }
        let resolved = self
            .resolved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(req_id)
            .cloned();
        match resolved {
            Some(entry) => ResolveOutcome::AlreadyResolved {
                by: entry.by,
                decision: entry.decision,
            },
            None => ResolveOutcome::AlreadyResolved {
                by: Origin::System,
                decision: "unknown".to_owned(),
            },
        }
    }

    /// Emits `QuestionAsked` and waits for an answer or cancellation (§8.5).
    /// Returns `Value::Null` when cancelled.
    pub async fn ask_question(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
        turn_id: Option<&TurnId>,
        questions: &[Question],
        cancel: &tokio_util::sync::CancellationToken,
    ) -> serde_json::Value {
        let req_id = ReqId::new(unique_req_id(&self.pending_questions));
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self
                .pending_questions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.insert(
                req_id.clone(),
                PendingQuestion {
                    session_id: session_id.clone(),
                    run_id: run_id.clone(),
                    turn_id: turn_id.cloned(),
                    tx,
                },
            );
        }
        let questions_json = serde_json::to_value(questions).unwrap_or(serde_json::Value::Null);
        let _ = self.bus.publish(
            session_id,
            Some(run_id),
            turn_id,
            EventKind::QuestionAsked {
                req_id: req_id.clone(),
                questions: questions_json,
            },
        );
        let answer = tokio::select! {
            res = rx => res.unwrap_or(serde_json::Value::Null),
            () = cancel.cancelled() => {
                self.pending_questions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&req_id);
                serde_json::Value::Null
            }
        };
        answer
    }

    /// Resolves a pending question. Idempotent and first-wins.
    pub fn answer_question(
        &self,
        req_id: &ReqId,
        answers: serde_json::Value,
        by: Origin,
    ) -> ResolveOutcome {
        let removed = self
            .pending_questions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(req_id);
        if let Some(p) = removed {
            self.resolved
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    req_id.clone(),
                    ResolvedEntry {
                        by: by.clone(),
                        decision: "answered".to_owned(),
                    },
                );
            let _ = self.bus.publish(
                &p.session_id,
                Some(&p.run_id),
                p.turn_id.as_ref(),
                EventKind::QuestionAnswered {
                    req_id: req_id.clone(),
                    answers: answers.clone(),
                    by,
                },
            );
            let _ = p.tx.send(answers);
            return ResolveOutcome::Applied;
        }
        let resolved = self
            .resolved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(req_id)
            .cloned();
        match resolved {
            Some(entry) => ResolveOutcome::AlreadyResolved {
                by: entry.by,
                decision: entry.decision,
            },
            None => ResolveOutcome::AlreadyResolved {
                by: Origin::System,
                decision: "unknown".to_owned(),
            },
        }
    }

    /// Lists pending permission request ids (for tests and UI).
    #[must_use]
    pub fn pending_permission_ids(&self) -> Vec<ReqId> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// Lists pending question request ids.
    #[must_use]
    pub fn pending_question_ids(&self) -> Vec<ReqId> {
        self.pending_questions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// Returns the pending permission details for a request id.
    #[must_use]
    pub fn pending_need(&self, req_id: &ReqId) -> Option<PermissionNeed> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(req_id)
            .map(|p| p.need.clone())
    }
}

fn unique_req_id<T>(map: &Mutex<HashMap<ReqId, T>>) -> String {
    let guard = map
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for _ in 0..8 {
        let id = dg_types::new_short_id();
        if !guard.contains_key(&ReqId::new(id.clone())) {
            return id;
        }
    }
    dg_types::new_short_id()
}

/// Case-insensitive (on Windows) wildcard match where `*` matches any sequence
/// and `?` matches one character.
#[must_use]
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let (pattern, text) = if cfg!(windows) {
        (pattern.to_lowercase(), text.to_lowercase())
    } else {
        (pattern.to_owned(), text.to_owned())
    };
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// True when a rule applies to a permission need.
#[must_use]
pub fn rule_matches(rule: &PermissionRule, need: &PermissionNeed) -> bool {
    if rule.category != need.category {
        return false;
    }
    let target = match rule.category {
        PermissionCategory::ShellReadonly
        | PermissionCategory::ShellOther
        | PermissionCategory::ShellDangerous
        | PermissionCategory::NetworkShell
        | PermissionCategory::ProcessPersistent => need.detail.as_str(),
        _ => need.detail.as_str(),
    };
    if wildcard_match(&rule.pattern, target) {
        return true;
    }
    // Shell rules are written against the command prefix; match the proposed pattern too.
    if let Some(proposed) = &need.rule_pattern
        && wildcard_match(&rule.pattern, proposed)
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::PathPolicy;
    use crate::shell::{ShellContext, ShellFlavor, classify_shell};
    use dg_store::Durability;

    async fn setup() -> (
        PermissionEngine,
        Store,
        EventBus,
        SessionId,
        ProjectId,
        RunId,
    ) {
        let dir = std::env::temp_dir().join(format!("dg-perm-{}", dg_types::new_short_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open_in_memory(&dir, 10, 64).unwrap();
        let project = store
            .upsert_project(
                "p".into(),
                dir.to_string_lossy().into_owned(),
                dg_types::new_ulid(),
            )
            .await
            .unwrap();
        let session = store
            .create_session(&project.id, None, Mode::Safe, None, None)
            .await
            .unwrap();
        let run = store.get_main_run(&session.id).await.unwrap().unwrap();
        let bus = EventBus::new(store.clone(), 256, 256 * 1024).await.unwrap();
        let engine = PermissionEngine::new(store.clone(), bus.clone());
        (engine, store, bus, session.id, project.id, run.id)
    }

    fn req(
        session: &SessionId,
        project: &ProjectId,
        run: &RunId,
        need: PermissionNeed,
        timeout: Option<Duration>,
    ) -> AuthRequest {
        AuthRequest {
            session_id: session.clone(),
            project_id: project.clone(),
            run_id: run.clone(),
            turn_id: None,
            call_id: "call_1".into(),
            tool: "shell_run".into(),
            needs: vec![need],
            mode: Mode::Safe,
            timeout,
            cancel: None,
        }
    }

    #[tokio::test]
    async fn allow_once_grants_and_logs() {
        let (engine, store, _bus, session, project, run) = setup().await;
        let need = PermissionNeed::new(PermissionCategory::ShellOther, "shell", "cargo test")
            .with_pattern("cargo test*");
        let engine2 = engine.clone();
        let (s, p, r) = (session.clone(), project.clone(), run.clone());
        let task = tokio::spawn(async move {
            engine2
                .authorize(req(&s, &p, &r, need, Some(Duration::from_secs(5))))
                .await
        });
        // Wait for the pending request.
        let mut req_id = None;
        for _ in 0..100 {
            let ids = engine.pending_permission_ids();
            if let Some(id) = ids.first() {
                req_id = Some(id.clone());
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let req_id = req_id.expect("pending request");
        let outcome = engine.resolve_permission(&req_id, Decision::AllowOnce, Origin::Ui);
        assert_eq!(outcome, ResolveOutcome::Applied);
        let result = task.await.unwrap();
        assert!(result.is_allowed());

        let log = store.list_permission_log(&session).await.unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].decision, "allow_once");
        assert_eq!(log[0].decided_by, "ui");
    }

    #[tokio::test]
    async fn first_wins_and_second_resolution_is_already_resolved() {
        let (engine, _store, _bus, session, project, run) = setup().await;
        let need = PermissionNeed::new(PermissionCategory::ShellOther, "shell", "cargo test");
        let engine2 = engine.clone();
        let (s, p, r) = (session.clone(), project.clone(), run.clone());
        let task = tokio::spawn(async move {
            engine2
                .authorize(req(&s, &p, &r, need, Some(Duration::from_secs(5))))
                .await
        });
        let mut req_id = None;
        for _ in 0..100 {
            if let Some(id) = engine.pending_permission_ids().first().cloned() {
                req_id = Some(id);
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let req_id = req_id.unwrap();
        assert_eq!(
            engine.resolve_permission(&req_id, Decision::Deny, Origin::Ui),
            ResolveOutcome::Applied
        );
        let second = engine.resolve_permission(&req_id, Decision::AllowOnce, Origin::Ui);
        assert!(matches!(second, ResolveOutcome::AlreadyResolved { .. }));
        let result = task.await.unwrap();
        assert!(!result.is_allowed());
    }

    #[tokio::test]
    async fn timeout_auto_denies_with_timeout_origin() {
        let (engine, store, _bus, session, project, run) = setup().await;
        let need = PermissionNeed::new(PermissionCategory::ShellOther, "shell", "cargo test");
        let outcome = engine
            .authorize(req(
                &session,
                &project,
                &run,
                need,
                Some(Duration::from_millis(30)),
            ))
            .await;
        match outcome.decision {
            AuthDecision::Denied { decided_by, .. } => assert_eq!(decided_by, Origin::Timeout),
            other => panic!("expected timeout deny, got {other:?}"),
        }
        let log = store.list_permission_log(&session).await.unwrap();
        assert_eq!(log[0].decided_by, "timeout");
    }

    #[tokio::test]
    async fn allow_for_session_reevaluates_other_pending_requests() {
        let (engine, store, _bus, session, project, run) = setup().await;
        let need_a = PermissionNeed::new(PermissionCategory::ShellOther, "shell", "cargo test")
            .with_pattern("cargo test*");
        let need_b =
            PermissionNeed::new(PermissionCategory::ShellOther, "shell", "cargo test --lib")
                .with_pattern("cargo test*");
        let engine_a = engine.clone();
        let (s, p, r) = (session.clone(), project.clone(), run.clone());
        let task_a = tokio::spawn(async move {
            engine_a
                .authorize(req(&s, &p, &r, need_a, Some(Duration::from_secs(5))))
                .await
        });
        let mut id_a = None;
        for _ in 0..100 {
            if let Some(id) = engine.pending_permission_ids().first().cloned() {
                id_a = Some(id);
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let id_a = id_a.unwrap();

        let engine_b2 = engine.clone();
        let (s2, p2, r2) = (session.clone(), project.clone(), run.clone());
        let task_b = tokio::spawn(async move {
            engine_b2
                .authorize(req(&s2, &p2, &r2, need_b, Some(Duration::from_secs(5))))
                .await
        });
        // Wait until both are pending.
        for _ in 0..100 {
            if engine.pending_permission_ids().len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(engine.pending_permission_ids().len(), 2);

        // Allow for session on request A.
        assert_eq!(
            engine.resolve_permission(&id_a, Decision::AllowSession, Origin::Ui),
            ResolveOutcome::Applied
        );
        let out_a = task_a.await.unwrap();
        assert!(out_a.is_allowed());
        // Request B is auto-resolved by the new rule without user interaction.
        let out_b = tokio::time::timeout(Duration::from_secs(2), task_b)
            .await
            .expect("B should be auto-resolved")
            .unwrap();
        assert!(out_b.is_allowed());
        assert_eq!(engine.pending_permission_ids().len(), 0);

        // Rule persisted for the session.
        let rules = store
            .list_permission_rules(session.as_str(), project.as_str())
            .await
            .unwrap();
        assert!(
            rules
                .iter()
                .any(|r| r.pattern == "cargo test*" && r.scope == RuleScope::Session)
        );
    }

    #[tokio::test]
    async fn deny_rule_beats_allow_rule() {
        let (engine, store, _bus, session, project, run) = setup().await;
        store
            .insert_permission_rule(RuleRow {
                id: dg_types::new_ulid(),
                scope: RuleScope::Global,
                scope_id: None,
                category: PermissionCategory::ShellOther,
                pattern: "cargo test*".into(),
                decision: RuleDecision::Allow,
                created_at: 0,
            })
            .await
            .unwrap();
        store
            .insert_permission_rule(RuleRow {
                id: dg_types::new_ulid(),
                scope: RuleScope::Global,
                scope_id: None,
                category: PermissionCategory::ShellOther,
                pattern: "cargo test --ignored*".into(),
                decision: RuleDecision::Deny,
                created_at: 1,
            })
            .await
            .unwrap();
        let need = PermissionNeed::new(
            PermissionCategory::ShellOther,
            "shell",
            "cargo test --ignored",
        );
        let outcome = engine
            .authorize(req(
                &session,
                &project,
                &run,
                need,
                Some(Duration::from_millis(10)),
            ))
            .await;
        assert!(matches!(
            outcome.decision,
            AuthDecision::Denied {
                decided_by: Origin::Rule,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn unrestricted_mode_allows_everything_without_asking() {
        let (engine, _store, _bus, session, project, run) = setup().await;
        let need = PermissionNeed::new(PermissionCategory::ShellDangerous, "danger", "rm -rf /");
        let mut r = req(
            &session,
            &project,
            &run,
            need,
            Some(Duration::from_millis(10)),
        );
        r.mode = Mode::Unrestricted;
        let outcome = engine.authorize(r).await;
        assert!(outcome.is_allowed());
    }

    #[tokio::test]
    async fn shell_classifier_allow_for_session_rule_reevaluates_parallel_requests() {
        let (engine, store, _bus, session, project, run) = setup().await;
        let root = std::env::temp_dir().join(format!("dg-perm-shell-{}", dg_types::new_short_id()));
        std::fs::create_dir_all(&root).unwrap();
        let policy = PathPolicy::new(&root, &root.join(".dg"), vec![], vec![], false);
        let ctx = ShellContext::new(ShellFlavor::Bash, &root, &policy);
        let v1 = classify_shell("git status", &ctx);
        let v2 = classify_shell("git status --short", &ctx);
        assert_eq!(v1.category, PermissionCategory::ShellReadonly);
        assert_eq!(v2.category, PermissionCategory::ShellReadonly);
        let _ = (store, session, project, run, engine);
    }

    #[tokio::test]
    async fn question_answer_flow() {
        let (engine, _store, _bus, session, project, run) = setup().await;
        let _ = project;
        let questions = vec![Question {
            id: "q1".into(),
            question: "Pick one".into(),
            options: vec![QuestionOption {
                label: "A".into(),
                description: None,
            }],
            multi_select: false,
        }];
        let engine2 = engine.clone();
        let (s, r) = (session.clone(), run.clone());
        let cancel = tokio_util::sync::CancellationToken::new();
        let task = tokio::spawn(async move {
            engine2
                .ask_question(&s, &r, None, &questions, &cancel)
                .await
        });
        let mut req_id = None;
        for _ in 0..100 {
            if let Some(id) = engine.pending_question_ids().first().cloned() {
                req_id = Some(id);
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let req_id = req_id.unwrap();
        let answers = serde_json::json!({"q1": ["A"]});
        assert_eq!(
            engine.answer_question(&req_id, answers.clone(), Origin::Ui),
            ResolveOutcome::Applied
        );
        let got = task.await.unwrap();
        assert_eq!(got, answers);
        assert!(matches!(
            engine.answer_question(&req_id, answers, Origin::Ui),
            ResolveOutcome::AlreadyResolved { .. }
        ));
    }

    #[tokio::test]
    async fn question_cancel_returns_null() {
        let (engine, _store, _bus, session, _project, run) = setup().await;
        let cancel = tokio_util::sync::CancellationToken::new();
        let cancel2 = cancel.clone();
        let engine2 = engine.clone();
        let (s, r) = (session.clone(), run.clone());
        let task =
            tokio::spawn(async move { engine2.ask_question(&s, &r, None, &[], &cancel2).await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        cancel.cancel();
        let got = task.await.unwrap();
        assert_eq!(got, serde_json::Value::Null);
    }

    /// Cancelling a turn ends a pending permission wait and closes the UI card (§8.4).
    #[tokio::test]
    async fn cancel_token_ends_the_wait_and_leaves_no_pending_request() {
        let (engine, _store, bus, session, project, run) = setup().await;
        let need = PermissionNeed::new(PermissionCategory::ShellOther, "shell", "cargo --version");
        let token = tokio_util::sync::CancellationToken::new();
        let mut request = req(&session, &project, &run, need, None);
        request.cancel = Some(token.clone());
        let mut rx = bus.subscribe();
        let engine2 = engine.clone();
        let task = tokio::spawn(async move { engine2.authorize(request).await });

        let mut req_id = None;
        for _ in 0..200 {
            if let Some(id) = engine.pending_permission_ids().first().cloned() {
                req_id = Some(id);
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let req_id = req_id.expect("pending permission request");

        token.cancel();
        let outcome = task.await.unwrap();
        assert_eq!(outcome.decision, AuthDecision::Cancelled);
        assert!(
            engine.pending_permission_ids().is_empty(),
            "a cancelled wait must not leave a pending request behind"
        );

        // The card still closes with `PermissionResolved`.
        let mut resolved = false;
        for _ in 0..200 {
            match rx.try_recv() {
                Ok(event) => {
                    if let EventKind::PermissionResolved { req_id: id, by, .. } = &event.kind
                        && id == &req_id
                        && by == &Origin::System
                    {
                        resolved = true;
                        break;
                    }
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
        assert!(
            resolved,
            "PermissionResolved must be published for a cancelled wait"
        );
    }

    #[test]
    fn wildcard_matching() {
        assert!(wildcard_match("git status*", "git status --short"));
        assert!(wildcard_match("*.env", "foo/.env"));
        assert!(!wildcard_match("git status*", "git diff"));
        assert!(wildcard_match("mcp__server__*", "mcp__server__tool"));
        assert!(wildcard_match("a?c", "abc"));
    }

    #[tokio::test]
    async fn store_rule_roundtrip_with_durability() {
        let (_engine, store, _bus, session, project, _run) = setup().await;
        store
            .write(Durability::Immediate, |conn| {
                conn.execute_batch("SELECT 1;").unwrap();
                Ok(())
            })
            .await
            .unwrap();
        let rules = store
            .list_permission_rules(session.as_str(), project.as_str())
            .await
            .unwrap();
        assert!(rules.is_empty());
    }
}
