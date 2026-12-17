//! The turn loop: one user message to a finished agent response (§6.1, §6.3, §6.6).

use std::sync::Arc;
use std::time::Instant;

use dg_tools::{ToolCtx, ToolOutput};
use dg_types::event::DeltaSink;
use dg_types::*;
use futures_util::future::join_all;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::runtime::{InboxItem, RunRuntime};
use crate::{compaction, reminders, request, taint, tokens};

/// Per-turn state.
pub struct TurnCtx {
    pub id: TurnId,
    pub idx: u32,
    pub cancel: CancellationToken,
    pub started: Instant,
}

/// How the step loop ended.
pub enum LoopEnd {
    Done(u32),
    Cancelled(u32),
    Failed(u32, String, bool),
}

/// Result of a finished turn.
pub struct TurnEnd {
    pub status: &'static str,
}

/// Accumulates streamed text (needed for the `interrupted` message) and forwards
/// deltas as ephemeral events.
struct StreamSink {
    rt: Arc<RunRuntime>,
    turn: TurnId,
    text: std::sync::Mutex<String>,
}

impl DeltaSink for StreamSink {
    fn on_delta(&self, _call_id: &str, ev: &StreamEvent) {
        let d = &self.rt.deps;
        match ev {
            StreamEvent::TextDelta(t) => {
                crate::lock(&self.text).push_str(t);
                d.emit(
                    Some(&self.turn),
                    EventKind::AssistantTextDelta { delta: d.redact(t) },
                );
            }
            StreamEvent::ReasoningDelta(t) => d.emit(
                Some(&self.turn),
                EventKind::ReasoningDelta { delta: d.redact(t) },
            ),
            _ => {}
        }
    }
}

/// Runs one turn: persists the user message, loops over model calls and tool
/// executions, and finalizes the turn row.
pub async fn run_turn(rt: &Arc<RunRuntime>, item: InboxItem) -> TurnEnd {
    let d = &rt.deps;
    let id = TurnId::new(dg_types::new_ulid());
    let cancel = rt.session_cancel.child_token();
    *crate::lock(&rt.turn_cancel) = Some(cancel.clone());
    *crate::lock(&rt.current_turn) = Some(id.clone());
    rt.wait.reset();
    let idx = d.store.next_turn_idx(&d.run_id).await.unwrap_or(0);
    let turn = TurnCtx {
        id,
        idx,
        cancel,
        started: Instant::now(),
    };
    let (text, attachments, origin) = item.parts();

    let result: Result<LoopEnd> = async {
        d.store
            .create_turn(&turn.id, &d.session_id, &d.run_id, idx)
            .await?;
        d.emit(
            Some(&turn.id),
            EventKind::TurnStarted {
                turn_id: turn.id.clone(),
                idx,
                origin: origin.clone(),
                text_preview: text.chars().take(200).collect(),
            },
        );
        let mut blocks = vec![Block::text(text.clone())];
        blocks.extend(attachments.clone());
        let mid = rt
            .history
            .lock()
            .await
            .push(
                &d.store,
                &d.session_id,
                &d.run_id,
                &turn.id,
                Role::User,
                blocks,
                MsgState::Complete,
                None,
            )
            .await?;
        d.emit(
            Some(&turn.id),
            EventKind::UserMessage {
                message_id: mid,
                text: d.redact(&text),
                attachments: vec![],
                origin,
            },
        );
        step_loop(rt, &turn).await
    }
    .await;

    let (status, steps, failure) = match result {
        Ok(LoopEnd::Done(s)) => ("done", s, None),
        Ok(LoopEnd::Cancelled(s)) => ("cancelled", s, None),
        Ok(LoopEnd::Failed(s, m, r)) => ("failed", s, Some((m, r))),
        Err(e) => ("failed", 0, Some((e.to_string(), false))),
    };
    if let Some((m, retryable)) = failure {
        d.emit(
            Some(&turn.id),
            EventKind::Error {
                scope: "turn".to_owned(),
                message: d.redact(&m),
                retryable,
            },
        );
    }
    let wait_ms = rt.wait.total_ms();
    let _ = d.store.finish_turn(&turn.id, status, steps, wait_ms).await;
    d.emit(
        Some(&turn.id),
        EventKind::TurnFinished {
            status: status.to_owned(),
            steps,
            duration_ms: u64::try_from(turn.started.elapsed().as_millis()).unwrap_or(0),
            wait_ms,
        },
    );
    *crate::lock(&rt.current_turn) = None;
    maybe_title(rt, &text).await;
    TurnEnd { status }
}

async fn step_loop(rt: &Arc<RunRuntime>, turn: &TurnCtx) -> Result<LoopEnd> {
    let d = &rt.deps;
    let max_steps = if d.is_main {
        d.settings.max_steps_main
    } else {
        d.settings.max_steps_sub
    };
    let mut steps = 0u32;
    let mut empty_left = d.settings.empty_response_retries;
    reminders::at_turn_start(rt, turn).await?;
    loop {
        if turn.cancel.is_cancelled() {
            return Ok(LoopEnd::Cancelled(steps));
        }
        drain_inbox(rt, turn).await?;
        reminders::flush_pending(rt).await?;
        ensure_budget(rt, turn).await?;

        let resp = match call_model(rt, turn).await {
            Ok(r) => r,
            Err(CallFail::Cancelled(partial)) => {
                save_interrupted(rt, turn, partial).await?;
                crate::lock(&rt.pending_reminders)
                    .push("Your previous turn was interrupted by the user.".to_owned());
                return Ok(LoopEnd::Cancelled(steps));
            }
            Err(CallFail::Model(e)) => {
                let retryable = !matches!(
                    e.class,
                    ErrorClass::BadRequest | ErrorClass::ContentFilter | ErrorClass::Auth
                );
                return Ok(LoopEnd::Failed(
                    steps,
                    format!("{} ({})", e.message, e.class.as_str()),
                    retryable,
                ));
            }
        };
        steps += 1;
        d.store.increment_turn_steps(&turn.id).await?;
        let total = rt
            .total_steps
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        d.store.update_run_steps(&d.run_id, total).await?;

        let mut blocks = resp.to_blocks();
        for b in &mut blocks {
            // Invalid streamed args are stored as `{}` (Anthropic rejects `null` input);
            // the model gets a `tool_args_invalid` result instead.
            if let Block::ToolUse { input, .. } = b
                && input.is_null()
            {
                *input = json!({});
            }
        }
        if blocks.is_empty() {
            if empty_left > 0 {
                empty_left -= 1;
                continue;
            }
            d.emit(
                Some(&turn.id),
                EventKind::Notice {
                    level: "warn".to_owned(),
                    text: "The model returned an empty response twice; the turn was ended."
                        .to_owned(),
                },
            );
            return Ok(LoopEnd::Done(steps));
        }
        let mid = rt
            .history
            .lock()
            .await
            .push(
                &d.store,
                &d.session_id,
                &d.run_id,
                &turn.id,
                Role::Assistant,
                blocks,
                MsgState::Complete,
                resp.model_id.as_ref().map(ToString::to_string),
            )
            .await?;
        d.emit(
            Some(&turn.id),
            EventKind::AssistantMessage {
                message_id: mid,
                text: d.redact(&resp.text),
                tool_call_count: u32::try_from(resp.tool_calls.len()).unwrap_or(0),
                model_id: resp.model_id.as_ref().map(ToString::to_string),
            },
        );
        if resp.tool_calls.is_empty() {
            return Ok(LoopEnd::Done(steps));
        }

        let outputs = execute_tools(rt, turn, &resp.tool_calls).await;
        let result_blocks: Vec<Block> = resp
            .tool_calls
            .iter()
            .zip(&outputs)
            .map(|(c, o)| Block::ToolResult {
                call_id: c.call_id.clone(),
                content: o.content.clone(),
                is_error: o.is_error,
            })
            .collect();
        rt.history
            .lock()
            .await
            .push(
                &d.store,
                &d.session_id,
                &d.run_id,
                &turn.id,
                Role::User,
                result_blocks,
                MsgState::Complete,
                None,
            )
            .await?;
        for c in &resp.tool_calls {
            if let Some(src) = taint::source_for_tool(&c.name) {
                mark_tainted(rt, src).await?;
            }
        }
        if turn.cancel.is_cancelled() {
            return Ok(LoopEnd::Cancelled(steps));
        }
        if steps >= max_steps {
            d.emit(
                Some(&turn.id),
                EventKind::Notice {
                    level: "warn".to_owned(),
                    text: format!(
                        "Reached the step limit ({max_steps}). Send a message to continue."
                    ),
                },
            );
            return Ok(LoopEnd::Done(steps));
        }
    }
}

enum CallFail {
    Cancelled(String),
    Model(ModelError),
}

async fn call_model(
    rt: &Arc<RunRuntime>,
    turn: &TurnCtx,
) -> std::result::Result<ModelResponse, CallFail> {
    let d = &rt.deps;
    let mut forced = false;
    loop {
        let model = rt
            .selected_model()
            .await
            .map_err(|e| CallFail::Model(ModelError::new(ErrorClass::BadRequest, e.to_string())))?;
        let effort = crate::lock_sel(rt).effort;
        let req = {
            let h = rt.history.lock().await;
            request::build_request(
                &d.system_prompt,
                &d.registry,
                &h,
                &model,
                effort,
                d.settings.cache_hints,
            )
            .map_err(|e| CallFail::Model(ModelError::new(ErrorClass::BadRequest, e.to_string())))?
        };
        let chars = tokens::request_chars(&req, d.settings.image_chars());
        let sink = Arc::new(StreamSink {
            rt: Arc::clone(rt),
            turn: turn.id.clone(),
            text: Default::default(),
        });
        let ctx = CallCtx {
            session_id: d.session_id.clone(),
            run_id: d.run_id.clone(),
            turn_id: Some(turn.id.clone()),
            profile: "main".to_owned(),
            call_id: format!("mc_{}", dg_types::new_ulid()),
            cancel: turn.cancel.child_token(),
            timeout_s: None,
            events: Arc::clone(&d.events),
            deltas: Some(sink.clone() as Arc<dyn DeltaSink>),
            is_main: true,
        };
        let target = CallTarget::Model {
            model: model.id.clone(),
            effort,
        };
        match d.model.call(target, req, ctx).await {
            Ok(resp) => {
                if let Some(u) = &resp.usage {
                    crate::lock(&rt.tokens).observe(chars, u.input_total());
                }
                return Ok(resp);
            }
            Err(e) if e.class == ErrorClass::Cancelled || turn.cancel.is_cancelled() => {
                return Err(CallFail::Cancelled(crate::lock(&sink.text).clone()));
            }
            Err(e) if e.class == ErrorClass::ContextLength && !forced => {
                forced = true;
                match compaction::run(rt, Some(&turn.id), compaction::Reason::Forced).await {
                    Ok(Some(_)) => continue,
                    _ => return Err(CallFail::Model(e)),
                }
            }
            Err(e) => return Err(CallFail::Model(e)),
        }
    }
}

/// Partial text of a cancelled stream is saved as `interrupted`; an empty partial saves nothing (§6.6).
async fn save_interrupted(rt: &Arc<RunRuntime>, turn: &TurnCtx, partial: String) -> Result<()> {
    if partial.trim().is_empty() {
        return Ok(());
    }
    let d = &rt.deps;
    rt.history
        .lock()
        .await
        .push(
            &d.store,
            &d.session_id,
            &d.run_id,
            &turn.id,
            Role::Assistant,
            vec![Block::text(partial)],
            MsgState::Interrupted,
            None,
        )
        .await?;
    Ok(())
}

async fn ensure_budget(rt: &Arc<RunRuntime>, turn: &TurnCtx) -> Result<()> {
    let d = &rt.deps;
    if !d.settings.auto_compact {
        return Ok(());
    }
    let model = rt.selected_model().await?;
    let window = u64::from(
        model
            .context_window
            .unwrap_or(d.settings.fallback_window_tokens),
    );
    let est = {
        let h = rt.history.lock().await;
        let req = request::build_request(&d.system_prompt, &d.registry, &h, &model, None, false)?;
        crate::lock(&rt.tokens).estimate(tokens::request_chars(&req, d.settings.image_chars()))
    };
    let used = est as f64 / window.max(1) as f64;
    if used >= d.settings.ctx_warn_yellow {
        d.emit(
            Some(&turn.id),
            EventKind::ContextWarning {
                percent_used: (used * 100.0) as f32,
            },
        );
    }
    if used >= d.settings.compact_threshold
        && let Err(e) = compaction::run(rt, Some(&turn.id), compaction::Reason::Threshold).await
    {
        d.emit(
            Some(&turn.id),
            EventKind::Notice {
                level: "warn".to_owned(),
                text: format!("Automatic compaction failed: {e}"),
            },
        );
    }
    Ok(())
}

/// Queued messages join the user message that carries the ToolResults (not a
/// separate message), §6.6.
async fn drain_inbox(rt: &Arc<RunRuntime>, turn: &TurnCtx) -> Result<()> {
    let items: Vec<InboxItem> = rt.state.lock().await.inbox.drain(..).collect();
    if items.is_empty() {
        return Ok(());
    }
    let d = &rt.deps;
    let mut h = rt.history.lock().await;
    for it in items {
        let (text, attachments, origin) = it.parts();
        let mut blocks = vec![Block::text(text.clone())];
        blocks.extend(attachments);
        let id = if h.last_is_user() {
            h.append_to_last(&d.store, blocks).await?
        } else {
            h.push(
                &d.store,
                &d.session_id,
                &d.run_id,
                &turn.id,
                Role::User,
                blocks,
                MsgState::Complete,
                None,
            )
            .await?
        };
        d.emit(
            Some(&turn.id),
            EventKind::UserMessage {
                message_id: id,
                text: d.redact(&text),
                attachments: vec![],
                origin,
            },
        );
    }
    Ok(())
}

fn concurrency_of(rt: &RunRuntime, name: &str) -> Concurrency {
    rt.deps
        .registry
        .get(name)
        .map_or(Concurrency::Serial, |t| t.spec().concurrency)
}

/// Parallel runs are grouped (≤ `tools.parallel_max`); Serial/Exclusive run alone;
/// results keep call order (§6.3).
async fn execute_tools(
    rt: &Arc<RunRuntime>,
    turn: &TurnCtx,
    calls: &[ToolCall],
) -> Vec<ToolOutput> {
    let mut out: Vec<Option<ToolOutput>> = vec![None; calls.len()];
    let max = rt.deps.settings.tools_parallel_max.max(1);
    let mut i = 0;
    while i < calls.len() {
        if concurrency_of(rt, &calls[i].name) == Concurrency::Parallel {
            let mut j = i;
            while j < calls.len()
                && j - i < max
                && concurrency_of(rt, &calls[j].name) == Concurrency::Parallel
            {
                j += 1;
            }
            let res = join_all((i..j).map(|k| run_one(rt, turn, &calls[k]))).await;
            for (k, o) in (i..j).zip(res) {
                out[k] = Some(o);
            }
            i = j;
        } else {
            out[i] = Some(run_one(rt, turn, &calls[i]).await);
            i += 1;
        }
    }
    out.into_iter()
        .map(|o| o.unwrap_or_else(|| ToolOutput::error("internal", "tool produced no result.")))
        .collect()
}

async fn run_one(rt: &Arc<RunRuntime>, turn: &TurnCtx, call: &ToolCall) -> ToolOutput {
    let d = &rt.deps;
    if turn.cancel.is_cancelled() {
        return ToolOutput::error("cancelled", "the turn was cancelled before this tool ran.");
    }
    if call.invalid_args {
        d.emit(
            Some(&turn.id),
            EventKind::ToolCallRequested {
                call_id: call.call_id.clone(),
                tool: call.name.clone(),
                args: json!({ "raw": call.raw_arguments.chars().take(500).collect::<String>() }),
            },
        );
        let out = ToolOutput::error(
            "tool_args_invalid",
            format!(
                "the arguments of `{}` were not valid JSON. Resend the call with one valid JSON object matching the tool schema.",
                call.name
            ),
        );
        d.emit(
            Some(&turn.id),
            EventKind::ToolCallFinished {
                call_id: call.call_id.clone(),
                status: "error".to_owned(),
                summary: out.meta.summary.clone(),
                result_ref: None,
                truncated: false,
                duration_ms: 0,
            },
        );
        return out;
    }
    let sel = crate::lock_sel(rt);
    let ctx = ToolCtx {
        session_id: d.session_id.clone(),
        run_id: d.run_id.clone(),
        turn_id: turn.id.clone(),
        project_root: d.project_root.clone(),
        policy: Arc::clone(&d.policy),
        mode: sel.mode,
        cancel: turn.cancel.child_token(),
        call_id: call.call_id.clone(),
        // Internal ULID: provider ids never reach file paths (§19.4).
        call_uid: CallUid::new(dg_types::new_ulid()),
        events: Arc::clone(&d.events),
        store: d.store.clone(),
        permissions: d.permissions.clone(),
        guard: Arc::clone(&d.guard),
        shell_manager: Arc::clone(&d.shells),
        redactor: d
            .redactor
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
        settings: d.tool_settings.clone(),
        project_trusted: d.project_trusted,
        shell_flavor: d.shell_flavor,
        max_payload_bytes: d.max_payload_bytes,
        permission_timeout: d.permission_timeout,
    };
    d.registry
        .execute(&call.name, &call.call_id, call.arguments.clone(), &ctx)
        .await
}

/// Marks the run as tainted; emits the event only on the first transition (§19.2).
pub async fn mark_tainted(rt: &RunRuntime, source: &str) -> Result<()> {
    let d = &rt.deps;
    if d.store.set_run_tainted(&d.run_id, source).await? {
        d.emit(
            None,
            EventKind::RunTainted {
                run_id: d.run_id.clone(),
                source: source.to_owned(),
            },
        );
    }
    Ok(())
}

/// Buffers a reminder when a background shell of this run exits (§9.4, §6.6).
pub async fn on_shell_exited(rt: &Arc<RunRuntime>, ev: &Event) {
    let EventKind::ShellExited {
        shell_id,
        exit_code,
        ..
    } = &ev.kind
    else {
        return;
    };
    let Ok(Some(row)) = rt.deps.store.get_shell(shell_id).await else {
        return;
    };
    if row.kind != "background" {
        return;
    }
    let tail = rt
        .deps
        .shells
        .tail(shell_id, 20, rt.deps.tool_settings.shell_line_max_chars)
        .await
        .unwrap_or_default();
    crate::lock(&rt.pending_reminders).push(format!(
        "[shell {shell_id} exited with code {}; last 20 lines: {tail}]",
        exit_code.map_or("?".to_owned(), |c| c.to_string())
    ));
}

/// §6.7: first-message fallback title. The `title` profile chain (phase 2) is
/// attempted in the background by `dg-core`.
async fn maybe_title(rt: &Arc<RunRuntime>, first_text: &str) {
    let d = &rt.deps;
    if let Ok(Some(s)) = d.store.get_session(&d.session_id).await
        && s.title.is_none()
    {
        let t: String = first_text
            .split_whitespace()
            .take(6)
            .collect::<Vec<_>>()
            .join(" ");
        if !t.is_empty() {
            let _ = d.store.update_session_title(&d.session_id, &t).await;
        }
    }
}
