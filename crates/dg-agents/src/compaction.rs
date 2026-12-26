//! Context management and compaction (§6.5).

use std::collections::HashSet;
use std::sync::Arc;

use dg_permissions::resolve_path;
use dg_store::CompactionCommit;
use dg_types::{
    Block, CallCtx, CallTarget, ChatRequest, CompactionId, DgError, EventKind, Message, Result,
    Role, TurnId,
};

use crate::history::{HistMsg, History};
use crate::request::{repair_tool_pairs, strip_all_opaque};
use crate::runtime::RunRuntime;

/// Marker the summarizer request starts with (matched by the mock provider in tests).
pub const SUMMARY_TRIGGER: &str = "COMPACTION REQUEST";
/// Stub that replaces a pruned tool result.
const PRUNED_STUB: &str = "[output pruned; re-run the tool to see it]";
const SUMMARIZER_SYSTEM: &str = "You compress an agent conversation into a structured summary that lets the agent continue seamlessly. Be factual; keep exact paths, commands, ids and error messages.";
const SUMMARY_PROMPT: &str = "Produce the summary now with these sections: \
1. Goal and user instructions; 2. Decisions and constraints; 3. Files touched (path + what changed + why); \
4. Current state and unfinished work; 5. Errors and their fixes; 6. Important commands and facts; \
7. Open questions; 8. Pinned image ids. Reply with the summary only.";

/// Why a compaction ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Threshold,
    Forced,
    Manual,
}

/// What a compaction will summarize and what it will keep.
pub struct Plan {
    pub prev_summary: Option<HistMsg>,
    pub old: Vec<HistMsg>,
    pub keep: Vec<HistMsg>,
}

/// Old = every message outside the last `keep_turns` turns and the current turn
/// (§6.5 step 1). Cutting on turn boundaries never splits a ToolUse/ToolResult
/// pair (pairs live inside one turn).
#[must_use]
pub fn plan(h: &History, current: Option<&TurnId>, keep_turns: u32) -> Option<Plan> {
    let mut order: Vec<&TurnId> = vec![];
    for m in h.msgs.iter().filter(|m| !m.is_summary()) {
        if !order.contains(&&m.turn_id) {
            order.push(&m.turn_id);
        }
    }
    let mut keep_set: HashSet<&TurnId> = order
        .iter()
        .rev()
        .filter(|t| Some(**t) != current)
        .take(keep_turns as usize)
        .copied()
        .collect();
    if let Some(c) = current {
        keep_set.insert(c);
    }
    let prev_summary = h.msgs.first().filter(|m| m.is_summary()).cloned();
    let (mut old, mut keep) = (vec![], vec![]);
    for m in h.msgs.iter().filter(|m| !m.is_summary()) {
        if keep_set.contains(&m.turn_id) {
            keep.push(m.clone());
        } else {
            old.push(m.clone());
        }
    }
    if old.is_empty() {
        None
    } else {
        Some(Plan {
            prev_summary,
            old,
            keep,
        })
    }
}

fn prune(mut m: Message, limit: usize) -> Message {
    for b in &mut m.blocks {
        if let Block::ToolResult { content, .. } = b {
            let len: usize = content
                .iter()
                .map(|c| c.as_text().map_or(0, |t| t.chars().count()))
                .sum();
            if len > limit {
                *content = vec![Block::text(PRUNED_STUB)];
            }
        }
    }
    m
}

fn tool_paths(msgs: &[HistMsg], tools: &[&str]) -> Vec<String> {
    let mut out = vec![];
    for h in msgs {
        for (_, name, input) in h.msg.tool_uses() {
            if tools.contains(&name) {
                for k in ["path", "from", "to"] {
                    if let Some(p) = input.get(k).and_then(|v| v.as_str()) {
                        out.push(p.to_owned());
                    }
                }
            }
        }
    }
    out
}

/// Token counts before and after the compaction.
pub struct Outcome {
    pub tokens_before: u64,
    pub tokens_after: u64,
}

/// Summarizes the old part of the history and replaces it with one Summary
/// message (§6.5). Returns `None` when there is nothing to compact.
pub async fn run(
    rt: &Arc<RunRuntime>,
    turn: Option<&TurnId>,
    reason: Reason,
) -> Result<Option<Outcome>> {
    let d = &rt.deps;
    let cfg = &d.settings;
    let model = rt.selected_model().await?;
    let mut hist = rt.history.lock().await;
    let Some(plan) = plan(&hist, turn, cfg.keep_turns) else {
        return Ok(None);
    };

    let mut input: Vec<Message> = vec![];
    if let Some(ps) = &plan.prev_summary {
        input.push(ps.msg.clone());
    }
    input.extend(
        plan.old
            .iter()
            .map(|h| prune(h.msg.clone(), cfg.prune_result_chars)),
    );
    strip_all_opaque(&mut input);
    let mut input = repair_tool_pairs(input);
    input.push(Message::user_text(format!(
        "{SUMMARY_TRIGGER}\n{SUMMARY_PROMPT}"
    )));

    let mut req = ChatRequest::new(model.remote_id.clone());
    req.system = vec![SUMMARIZER_SYSTEM.to_owned()];
    req.messages = input;
    req.max_output = Some(cfg.summary_max_tokens);
    // §7.7: an empty `compaction` chain falls back to the agent's current model.
    let target = if d.store.get_chain("compaction").await?.is_empty() {
        CallTarget::Model {
            model: model.id.clone(),
            effort: None,
        }
    } else {
        CallTarget::Profile("compaction".to_owned())
    };

    let tokens_before = crate::lock(&rt.tokens).estimate(crate::tokens::request_chars(
        &crate::request::build_request("", &d.registry, &hist, &model, None, false)?,
        cfg.image_chars(),
    ));
    let ctx = CallCtx {
        session_id: d.session_id.clone(),
        run_id: d.run_id.clone(),
        turn_id: turn.cloned(),
        profile: "compaction".to_owned(),
        call_id: format!("cp_{}", dg_types::new_ulid()),
        cancel: rt.session_cancel.child_token(),
        timeout_s: None,
        events: Arc::clone(&d.events),
        deltas: None,
        is_main: false,
    };
    let resp = d
        .model
        .call(target, req, ctx)
        .await
        .map_err(|e| DgError::Provider(format!("compaction failed ({reason:?}): {e}")))?;
    let text = resp.text.trim().to_owned();
    if text.is_empty() {
        return Err(DgError::Provider(
            "compaction returned an empty summary".to_owned(),
        ));
    }

    // §6.5 step 5: reads that were only in the old part lose `complete`.
    let kept_reads: HashSet<String> = tool_paths(&plan.keep, &["read_file"])
        .iter()
        .map(|p| resolve_path(p, &d.project_root, &d.policy).key)
        .collect();
    let mark: Vec<String> = tool_paths(
        &plan.old,
        &["read_file", "write_file", "edit_file", "multi_edit"],
    )
    .iter()
    .map(|p| resolve_path(p, &d.project_root, &d.policy).key)
    .filter(|k| !kept_reads.contains(k))
    .collect::<HashSet<_>>()
    .into_iter()
    .collect();

    let summary_seq = hist.next_seq;
    let tail_turn = plan
        .keep
        .last()
        .map(|m| m.turn_id.clone())
        .or_else(|| turn.cloned())
        .unwrap_or_else(|| TurnId::new(dg_types::new_ulid()));
    let blocks = vec![Block::summary(text)];
    let comp_id = CompactionId::new(dg_types::new_ulid());

    // Estimated size after compaction, recorded in the `compactions` row (§6.5 step 4).
    let mut after_history = History {
        msgs: vec![],
        next_seq: 0,
    };
    after_history.msgs.push(HistMsg {
        id: 0,
        seq: 0,
        turn_id: tail_turn.clone(),
        msg: Message {
            id: 0,
            role: Role::User,
            blocks: blocks.clone(),
            state: dg_types::MsgState::Complete,
        },
    });
    after_history.msgs.extend(plan.keep.iter().cloned());
    let after_chars = crate::tokens::request_chars(
        &crate::request::build_request("", &d.registry, &after_history, &model, None, false)?,
        cfg.image_chars(),
    );
    // Compute directly from the learned ratio: the pre-compaction `last_input` anchor is invalid
    // once history shrinks (`saturating_sub` would otherwise report `tokens_after == tokens_before`).
    let tokens_after = (after_chars as f64 * crate::lock(&rt.tokens).ratio).ceil() as u64;

    let summary_id = d
        .store
        .commit_compaction(CompactionCommit {
            id: comp_id.to_string(),
            session_id: d.session_id.clone(),
            run_id: d.run_id.clone(),
            turn_id: tail_turn.clone(),
            ts: dg_types::now_ms(),
            from_msg_seq: plan.old.first().map_or(0, |m| m.seq),
            to_msg_seq: plan.old.last().map_or(0, |m| m.seq),
            summary_seq,
            summary_blocks_json: serde_json::to_string(&blocks).map_err(crate::jerr)?,
            tokens_before: i64::try_from(tokens_before).unwrap_or(i64::MAX),
            tokens_after: i64::try_from(tokens_after).unwrap_or(i64::MAX),
            model_id: resp.model_id.as_ref().map(ToString::to_string),
            mark_incomplete_paths: mark,
        })
        .await?;

    // Rebuild the in-memory history: [Summary] + kept tail. The Summary has the
    // highest seq but is placed first (§6.5 rule 1).
    let mut msgs = vec![HistMsg {
        id: summary_id,
        seq: summary_seq,
        turn_id: tail_turn,
        msg: Message {
            id: summary_id,
            role: Role::User,
            blocks,
            state: dg_types::MsgState::Complete,
        },
    }];
    msgs.extend(plan.keep);
    *hist = History {
        msgs,
        next_seq: summary_seq + 1,
    };
    crate::lock(&rt.tokens).reset();
    d.emit(
        turn,
        EventKind::ContextCompacted {
            compaction_id: comp_id,
            tokens_before,
            tokens_after,
        },
    );
    Ok(Some(Outcome {
        tokens_before,
        tokens_after,
    }))
}
