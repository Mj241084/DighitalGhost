//! `ask_user` tool (§8.5).
//!
//! The tool validates 1–4 questions, publishes `QuestionAsked` through the
//! permission engine and waits (no timeout: the user may answer hours later).
//! The UI/Telegram renderer always adds its own `Other…` option, so a
//! model-supplied `Other…` option is dropped instead of duplicated.

use async_trait::async_trait;
use dg_permissions::{Question, QuestionOption};
use dg_types::{Concurrency, PermissionNeed, ToolSpec};
use serde_json::{Value, json};

use crate::{Tool, ToolCtx, ToolOutput, object_schema, spec};

/// `ask_user` (§8.5).
pub struct AskUserTool;

#[async_trait]
impl Tool for AskUserTool {
    fn spec(&self) -> ToolSpec {
        spec(
            "ask_user",
            "Ask the user 1-4 multiple-choice questions and wait for the answers. Use it only for decisions you cannot infer from the repository. Each question needs 2-6 options; the UI adds its own `Other…` free-text option, so never add one yourself.",
            object_schema(
                json!({
                    "questions": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 4,
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": {"type": "string", "description": "Short stable id echoed back with the answer"},
                                "question": {"type": "string"},
                                "options": {
                                    "type": "array",
                                    "minItems": 2,
                                    "maxItems": 6,
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "label": {"type": "string"},
                                            "description": {"type": "string"}
                                        },
                                        "required": ["label"]
                                    }
                                },
                                "multi_select": {"type": "boolean", "description": "Allow several answers (default false)"}
                            },
                            "required": ["id", "question", "options"]
                        }
                    }
                }),
                &["questions"],
            ),
            Concurrency::Exclusive,
            // No timeout: the run waits in `waiting_user` (§8.5).
            0,
        )
    }

    fn classify(&self, _input: &Value, _ctx: &ToolCtx) -> Vec<PermissionNeed> {
        // Asking the user is always allowed; it is itself the escape hatch.
        vec![]
    }

    async fn run(&self, input: Value, ctx: ToolCtx) -> ToolOutput {
        let (questions, notes) = match parse_questions(&input) {
            Ok(parsed) => parsed,
            Err(e) => return e,
        };
        let answers = ctx
            .permissions
            .ask_question(
                &ctx.session_id,
                &ctx.run_id,
                Some(&ctx.turn_id),
                &questions,
                &ctx.cancel,
            )
            .await;
        if ctx.cancel.is_cancelled() {
            return ToolOutput::error(
                "cancelled",
                "the question was cancelled before it was answered.",
            );
        }
        let mut body = format_answers(&questions, &answers);
        if !notes.is_empty() {
            body.push_str(&format!("\n[{}]", notes.join("; ")));
        }
        let dismissed = questions
            .iter()
            .all(|q| answer_for(&answers, &q.id).is_none());
        let summary = if dismissed {
            format!("ask_user {} questions dismissed", questions.len())
        } else {
            format!("ask_user {} questions answered", questions.len())
        };
        ToolOutput::text(body, summary)
    }
}

fn parse_questions(input: &Value) -> Result<(Vec<Question>, Vec<String>), ToolOutput> {
    let raw = input
        .get("questions")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ToolOutput::error(
                "invalid_args",
                "`questions` must be an array of 1-4 questions.",
            )
        })?;
    if raw.is_empty() || raw.len() > 4 {
        return Err(ToolOutput::error(
            "invalid_args",
            format!("{} questions given; ask between 1 and 4.", raw.len()),
        ));
    }
    let mut questions = Vec::with_capacity(raw.len());
    let mut notes = Vec::new();
    for (index, item) in raw.iter().enumerate() {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if id.is_empty() {
            return Err(ToolOutput::error(
                "invalid_args",
                format!("question {} has no `id`.", index + 1),
            ));
        }
        let question_text = item
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if question_text.is_empty() {
            return Err(ToolOutput::error(
                "invalid_args",
                format!("question `{id}` has no `question` text."),
            ));
        }
        let raw_options = item
            .get("options")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                ToolOutput::error(
                    "invalid_args",
                    format!("question `{id}` needs an `options` array."),
                )
            })?;
        let mut options: Vec<QuestionOption> = Vec::with_capacity(raw_options.len());
        for option in raw_options {
            let label = option
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if label.is_empty() {
                return Err(ToolOutput::error(
                    "invalid_args",
                    format!("question `{id}` has an option without a `label`."),
                ));
            }
            if is_other_option(&label) {
                notes.push(format!(
                    "dropped `{label}` from `{id}`: the UI adds its own Other… option"
                ));
                continue;
            }
            options.push(QuestionOption {
                label,
                description: option
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            });
        }
        if options.len() < 2 {
            return Err(ToolOutput::error(
                "invalid_args",
                format!(
                    "question `{id}` needs 2-6 real options (got {}).",
                    options.len()
                ),
            ));
        }
        if options.len() > 6 {
            options.truncate(6);
            notes.push(format!("`{id}` had more than 6 options; kept the first 6"));
        }
        questions.push(Question {
            id,
            question: question_text,
            options,
            multi_select: item
                .get("multi_select")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
    }
    Ok((questions, notes))
}

fn is_other_option(label: &str) -> bool {
    let normalized = label
        .trim()
        .trim_end_matches('.')
        .trim_end_matches('…')
        .trim();
    normalized.eq_ignore_ascii_case("other")
}

/// Extracts the answers for `id` in the shapes the UI/Telegram layer can send.
fn answer_for(answers: &Value, id: &str) -> Option<Value> {
    match answers {
        Value::Null => None,
        Value::Object(map) => map.get(id).cloned().filter(|v| !v.is_null()),
        _ => None,
    }
}

fn render_answer(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Value::Array(items) => {
            let labels: Vec<String> = items
                .iter()
                .filter_map(|item| match item {
                    Value::String(s) => Some(s.clone()),
                    Value::Object(map) => map
                        .get("label")
                        .or_else(|| map.get("text"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    _ => None,
                })
                .filter(|s| !s.trim().is_empty())
                .collect();
            if labels.is_empty() {
                None
            } else {
                Some(labels.join(", "))
            }
        }
        Value::Object(map) => {
            if let Some(text) = map.get("text").and_then(Value::as_str)
                && !text.trim().is_empty()
            {
                return Some(text.trim().to_owned());
            }
            for key in ["labels", "selected", "answers", "value"] {
                if let Some(inner) = map.get(key)
                    && let Some(rendered) = render_answer(inner)
                {
                    return Some(rendered);
                }
            }
            None
        }
        other => Some(other.to_string()),
    }
}

/// Formats answers as `id: answer` lines, with `dismissed` for skipped
/// questions (§8.5).
fn format_answers(questions: &[Question], answers: &Value) -> String {
    let mut out = String::new();
    let mut all_dismissed = true;
    for question in questions {
        match answer_for(answers, &question.id).and_then(|v| render_answer(&v)) {
            Some(rendered) => {
                all_dismissed = false;
                out.push_str(&format!("{}: {rendered}\n", question.id));
            }
            None => out.push_str(&format!("{}: dismissed\n", question.id)),
        }
    }
    if all_dismissed {
        out.push_str("[the user dismissed the questions; do not ask again, continue with a sensible default or stop and say why]\n");
    }
    out.trim_end().to_owned()
}

/// Registers `ask_user`.
pub fn register_ask_user_tool(registry: &mut crate::ToolRegistry) {
    registry.register(Box::new(AskUserTool));
}
