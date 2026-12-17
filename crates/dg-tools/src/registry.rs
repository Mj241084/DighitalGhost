//! Tool registry: the fixed-order tool catalog and the single execution path.
//!
//! `execute` is the only way tools run (§6.3, §8.2): it validates the arguments
//! against the tool's JSON schema, publishes `ToolCallRequested` with redacted
//! arguments, goes through the permission engine (§8.4), runs the tool under its
//! timeout in its own task (so a panic becomes an error result, not a dead
//! turn), redacts and truncates the result, and finally publishes
//! `ToolCallFinished` plus one `FileChanged` event per changed file.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dg_permissions::AuthRequest;
use dg_types::{Block, EventKind, ToolSpec};
use serde_json::Value;

use crate::outputs::{split_diff, truncate_result};
use crate::{Tool, ToolCtx, ToolOutput};

/// Registered tools, in registration order (§6.4: a stable tool list keeps the
/// prompt prefix stable for caching).
#[derive(Default)]
pub struct ToolRegistry {
    tools: Vec<Arc<dyn Tool>>,
    index: HashMap<String, usize>,
}

impl ToolRegistry {
    /// Empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a tool. Re-registering the same name replaces the definition
    /// while keeping its position in the list.
    pub fn register(&mut self, tool: Box<dyn Tool>) {
        let name = tool.spec().name;
        let arc: Arc<dyn Tool> = Arc::from(tool);
        if let Some(existing) = self.index.get(&name).copied() {
            self.tools[existing] = arc;
            return;
        }
        self.index.insert(name, self.tools.len());
        self.tools.push(arc);
    }

    /// Tool specs in registration order.
    #[must_use]
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|t| t.spec()).collect()
    }

    /// Looks up a tool by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.index.get(name).map(|i| Arc::clone(&self.tools[*i]))
    }

    /// Registered tool names.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.tools.iter().map(|t| t.spec().name).collect()
    }

    /// Number of registered tools.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// True when no tool is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Runs one tool call through the full §6.3/§8.2 pipeline.
    ///
    /// `ctx.cancel` must be the per-call child token (§2.2): it is cancelled
    /// when the tool exceeds its timeout so the tool stops doing work.
    pub async fn execute(
        &self,
        tool_name: &str,
        call_id: &str,
        input: Value,
        ctx: &ToolCtx,
    ) -> ToolOutput {
        let started = Instant::now();
        let session = ctx.session_id.clone();
        let run = Some(ctx.run_id.clone());
        let turn = Some(ctx.turn_id.clone());
        let emit = |kind: EventKind| {
            ctx.events.emit(&session, run.as_ref(), turn.as_ref(), kind);
        };

        let Some(tool) = self.get(tool_name) else {
            let available = self.names().join(", ");
            emit(EventKind::ToolCallRequested {
                call_id: call_id.to_owned(),
                tool: tool_name.to_owned(),
                args: ctx.redactor.redact_json(&input),
            });
            let output = ToolOutput::error(
                "unknown_tool",
                format!("`{tool_name}` is not a registered tool. Available tools: {available}."),
            );
            emit(EventKind::ToolCallFinished {
                call_id: call_id.to_owned(),
                status: "error".to_owned(),
                summary: output.meta.summary.clone(),
                result_ref: None,
                truncated: false,
                duration_ms: elapsed_ms(started),
            });
            return output;
        };

        let spec = tool.spec();
        emit(EventKind::ToolCallRequested {
            call_id: call_id.to_owned(),
            tool: tool_name.to_owned(),
            args: ctx.redactor.redact_json(&input),
        });

        if let Err(message) = validate_input(&input, &spec.json_schema) {
            let output = ToolOutput::error("invalid_args", format!("{message}."));
            emit(EventKind::ToolCallFinished {
                call_id: call_id.to_owned(),
                status: "error".to_owned(),
                summary: output.meta.summary.clone(),
                result_ref: None,
                truncated: false,
                duration_ms: elapsed_ms(started),
            });
            return output;
        }

        // Permission check before any work happens (§8.4).
        let needs = tool.classify(&input, ctx);
        if !needs.is_empty() {
            let outcome = ctx
                .permissions
                .authorize(AuthRequest {
                    session_id: ctx.session_id.clone(),
                    project_id: project_id_for(ctx).await,
                    run_id: ctx.run_id.clone(),
                    turn_id: Some(ctx.turn_id.clone()),
                    call_id: call_id.to_owned(),
                    tool: tool_name.to_owned(),
                    needs,
                    mode: ctx.mode,
                    timeout: ctx.permission_timeout,
                    cancel: Some(ctx.cancel.clone()),
                })
                .await;
            match outcome.decision {
                dg_permissions::AuthDecision::Allowed => {}
                dg_permissions::AuthDecision::Denied { reason, decided_by } => {
                    let output = ToolOutput::error(
                        "permission_denied",
                        format!(
                            "{reason} ({}). Ask the user for permission or pick a smaller change.",
                            decided_by.label()
                        ),
                    );
                    emit(EventKind::ToolCallFinished {
                        call_id: call_id.to_owned(),
                        status: "denied".to_owned(),
                        summary: output.meta.summary.clone(),
                        result_ref: None,
                        truncated: false,
                        duration_ms: elapsed_ms(started),
                    });
                    return output;
                }
                dg_permissions::AuthDecision::Cancelled => {
                    let output = ToolOutput::error(
                        "cancelled",
                        "the permission request was cancelled before it was answered.",
                    );
                    emit(EventKind::ToolCallFinished {
                        call_id: call_id.to_owned(),
                        status: "cancelled".to_owned(),
                        summary: output.meta.summary.clone(),
                        result_ref: None,
                        truncated: false,
                        duration_ms: elapsed_ms(started),
                    });
                    return output;
                }
            }
        }

        emit(EventKind::ToolCallStarted {
            call_id: call_id.to_owned(),
        });

        let timeout_s = ctx
            .settings
            .tool_timeouts_s
            .get(tool_name)
            .copied()
            .unwrap_or(spec.default_timeout_s);
        let call_ctx = ctx.clone();
        let call_input = input.clone();
        let handle = tokio::spawn(async move { tool.run(call_input, call_ctx).await });

        let mut output = if timeout_s == 0 {
            match handle.await {
                Ok(output) => output,
                Err(join_error) => panic_output(tool_name, &join_error),
            }
        } else {
            match tokio::time::timeout(Duration::from_secs(timeout_s), handle).await {
                Ok(Ok(output)) => output,
                Ok(Err(join_error)) => panic_output(tool_name, &join_error),
                Err(_) => {
                    // Stop the tool's own work; the run itself keeps going (§6.1).
                    ctx.cancel.cancel();
                    ToolOutput::error(
                        "timeout",
                        format!(
                            "`{tool_name}` did not finish within {timeout_s}s and was cancelled. \
                             Narrow the request or raise tools.timeout.{tool_name}_s."
                        ),
                    )
                }
            }
        };

        if ctx.cancel.is_cancelled() && !output.is_error {
            output = ToolOutput::error(
                "cancelled",
                format!("`{tool_name}` was cancelled before it finished."),
            );
        }

        // Redact secrets and cap the size (§19.3, §6.3).
        for block in &mut output.content {
            if let Block::Text { text, .. } = block {
                *text = ctx.redactor.redact(text);
            }
        }
        let call = CallRef {
            session: &session,
            run: run.as_ref(),
            turn: turn.as_ref(),
            call_id,
        };
        let plain = output.plain_text();
        if plain.chars().count() > ctx.settings.max_result_chars {
            let truncated = truncate_result(
                &plain,
                ctx.settings.max_result_chars,
                &ctx.project_root,
                &ctx.session_id,
                &ctx.call_uid,
            );
            output.content = vec![Block::text(truncated.text)];
            output.meta.truncated = truncated.truncated;
            if let Some(result_ref) = truncated.result_ref {
                output.meta.artifacts.push(result_ref.clone());
                output.meta.artifacts.dedup();
                finish(ctx, &call, &output, Some(result_ref), started);
                publish_file_changes(ctx, &call, &output);
                return output;
            }
        }

        finish(ctx, &call, &output, None, started);
        publish_file_changes(ctx, &call, &output);
        output
    }
}

async fn project_id_for(ctx: &ToolCtx) -> dg_types::ProjectId {
    ctx.store
        .get_session(&ctx.session_id)
        .await
        .ok()
        .flatten()
        .map_or_else(|| dg_types::ProjectId::new("unknown"), |s| s.project_id)
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn panic_output(tool_name: &str, join_error: &tokio::task::JoinError) -> ToolOutput {
    let detail = if join_error.is_panic() {
        "panicked".to_owned()
    } else {
        "was cancelled".to_owned()
    };
    ToolOutput::error(
        "tool_panic",
        format!("`{tool_name}` {detail}. Retry with different arguments or report this."),
    )
}

/// Identifies the call whose events are published around one tool execution.
struct CallRef<'a> {
    session: &'a dg_types::SessionId,
    run: Option<&'a dg_types::RunId>,
    turn: Option<&'a dg_types::TurnId>,
    call_id: &'a str,
}

fn finish(
    ctx: &ToolCtx,
    call: &CallRef<'_>,
    output: &ToolOutput,
    result_ref: Option<String>,
    started: Instant,
) {
    let status = if output.is_error { "error" } else { "ok" };
    ctx.events.emit(
        call.session,
        call.run,
        call.turn,
        EventKind::ToolCallFinished {
            call_id: call.call_id.to_owned(),
            status: status.to_owned(),
            summary: output.meta.summary.clone(),
            result_ref,
            truncated: output.meta.truncated,
            duration_ms: elapsed_ms(started),
        },
    );
}

fn publish_file_changes(ctx: &ToolCtx, call: &CallRef<'_>, output: &ToolOutput) {
    for change in &output.meta.file_changes {
        let (diff, diff_ref) = match (&change.diff, &change.diff_ref) {
            (Some(diff), None) => {
                let (diff, diff_ref) = split_diff(ctx, diff);
                (diff, diff_ref)
            }
            (diff, diff_ref) => (diff.clone(), diff_ref.clone()),
        };
        ctx.events.emit(
            call.session,
            call.run,
            call.turn,
            EventKind::FileChanged {
                call_id: call.call_id.to_owned(),
                path: change.path.clone(),
                op: change.op.clone(),
                added: change.added,
                removed: change.removed,
                diff,
                diff_ref,
            },
        );
    }
}

/// Minimal JSON-schema check: object shape, required fields, property types and
/// `additionalProperties: false` (§6.3: "ورودی با JSON Schema ابزار اعتبارسنجی
/// میشود").
pub fn validate_input(input: &Value, schema: &Value) -> Result<(), String> {
    let Some(object) = input.as_object() else {
        return Err("arguments must be a JSON object".to_owned());
    };
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            if !object.contains_key(key) {
                return Err(format!("missing required field `{key}`"));
            }
        }
    }
    let properties = schema.get("properties").and_then(Value::as_object);
    if schema.get("additionalProperties").and_then(Value::as_bool) == Some(false)
        && let Some(properties) = properties
    {
        for key in object.keys() {
            if !properties.contains_key(key) {
                return Err(format!(
                    "unknown field `{key}`; allowed: {}",
                    properties.keys().cloned().collect::<Vec<_>>().join(", ")
                ));
            }
        }
    }
    if let Some(properties) = properties {
        for (key, value) in object {
            if let Some(spec) = properties.get(key)
                && !type_matches(value, spec)
            {
                return Err(format!(
                    "field `{key}` must be of type `{}`",
                    spec.get("type").and_then(Value::as_str).unwrap_or("value")
                ));
            }
        }
    }
    Ok(())
}

fn type_matches(value: &Value, spec: &Value) -> bool {
    let Some(kind) = spec.get("type").and_then(Value::as_str) else {
        return true;
    };
    match kind {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validation_requires_fields_and_types() {
        let schema = json!({
            "type": "object",
            "properties": {"path": {"type": "string"}, "limit": {"type": "integer"}},
            "required": ["path"],
            "additionalProperties": false
        });
        assert!(validate_input(&json!({"path": "a.txt"}), &schema).is_ok());
        assert!(validate_input(&json!({"limit": 3}), &schema).is_err());
        assert!(validate_input(&json!({"path": 3}), &schema).is_err());
        assert!(validate_input(&json!({"path": "a", "bogus": 1}), &schema).is_err());
        assert!(validate_input(&json!(["nope"]), &schema).is_err());
    }
}
