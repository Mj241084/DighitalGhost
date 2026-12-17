//! Request construction and history repair (§6.2, §6.4).

use std::collections::HashSet;

use dg_store::ModelRow;
use dg_tools::ToolRegistry;
use dg_types::{Block, CacheHints, ChatRequest, DgError, Effort, Message, Result, Role};

use crate::history::History;

/// Tool result stored for a `ToolUse` that never produced one.
pub const CANCELLED_RESULT: &str = "cancelled before completion";

/// Every `ToolUse` gets a `ToolResult` in the next user message (results first, in
/// call order); orphan results are dropped; emptied messages are removed (§6.2).
#[must_use]
pub fn repair_tool_pairs(msgs: Vec<Message>) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::with_capacity(msgs.len());
    let mut i = 0;
    while i < msgs.len() {
        let m = &msgs[i];
        out.push(m.clone());
        if m.role == Role::Assistant {
            let uses: Vec<String> = m.tool_uses().map(|(id, _, _)| id.to_owned()).collect();
            if !uses.is_empty() {
                let next_is_user = msgs.get(i + 1).is_some_and(|n| n.role == Role::User);
                let (mut results, others): (Vec<Block>, Vec<Block>) = if next_is_user {
                    msgs[i + 1]
                        .blocks
                        .iter()
                        .cloned()
                        .partition(|b| matches!(b, Block::ToolResult { .. }))
                } else {
                    (vec![], vec![])
                };
                results.retain(
                    |b| matches!(b, Block::ToolResult { call_id, .. } if uses.contains(call_id)),
                );
                let have: HashSet<String> = results
                    .iter()
                    .filter_map(|b| match b {
                        Block::ToolResult { call_id, .. } => Some(call_id.clone()),
                        _ => None,
                    })
                    .collect();
                for id in uses.iter().filter(|id| !have.contains(*id)) {
                    results.push(Block::ToolResult {
                        call_id: id.clone(),
                        content: vec![Block::text(CANCELLED_RESULT)],
                        is_error: true,
                    });
                }
                results.sort_by_key(|b| match b {
                    Block::ToolResult { call_id, .. } => {
                        uses.iter().position(|u| u == call_id).unwrap_or(usize::MAX)
                    }
                    _ => usize::MAX,
                });
                let mut blocks = results;
                blocks.extend(others);
                if next_is_user {
                    let mut n = msgs[i + 1].clone();
                    n.blocks = blocks;
                    out.push(n);
                    i += 2;
                    continue;
                }
                out.push(Message::new(Role::User, blocks));
            }
        }
        i += 1;
    }
    // Final pass: results without a matching ToolUse in the previous assistant
    // message are dropped, and empty messages disappear.
    let mut cleaned: Vec<Message> = Vec::with_capacity(out.len());
    for m in out {
        let mut m = m;
        if m.role == Role::User {
            let prev_uses: Vec<String> = cleaned
                .last()
                .filter(|p| p.role == Role::Assistant)
                .map(|p| p.tool_uses().map(|(id, _, _)| id.to_owned()).collect())
                .unwrap_or_default();
            m.blocks.retain(
                |b| !matches!(b, Block::ToolResult { call_id, .. } if !prev_uses.contains(call_id)),
            );
        }
        if !m.blocks.is_empty() {
            cleaned.push(m);
        }
    }
    cleaned
}

/// Opaque reasoning tokens are replayed only to the exact endpoint+model that
/// produced them (§6.2).
pub fn filter_opaque(msgs: &mut [Message], model: &ModelRow) {
    for m in msgs.iter_mut().filter(|m| m.role == Role::Assistant) {
        for b in &mut m.blocks {
            if let Block::Reasoning { opaque, .. } = b
                && opaque
                    .as_ref()
                    .is_some_and(|o| o.endpoint_id != model.endpoint_id || o.model_id != model.id)
            {
                *opaque = None;
            }
        }
        m.blocks.retain(|b| {
            !matches!(
                b,
                Block::Reasoning {
                    text: None,
                    opaque: None
                }
            )
        });
    }
}

/// Drops every opaque token (used when summarizing history).
pub fn strip_all_opaque(msgs: &mut [Message]) {
    for m in msgs {
        for b in &mut m.blocks {
            if let Block::Reasoning { opaque, .. } = b {
                *opaque = None;
            }
        }
    }
}

/// Builds the request in the fixed §6.4 order. Nothing here may rewrite earlier
/// history (the cache prefix must stay stable).
pub fn build_request(
    system: &str,
    registry: &ToolRegistry,
    history: &History,
    model: &ModelRow,
    effort: Option<Effort>,
    cache_hints: bool,
) -> Result<ChatRequest> {
    if history.summary_count() > 1 {
        return Err(DgError::InvalidArgument(
            "more than one active Summary in history".to_owned(),
        ));
    }
    let mut msgs: Vec<Message> = history.msgs.iter().map(|h| h.msg.clone()).collect();
    filter_opaque(&mut msgs, model);
    let mut req = ChatRequest::new(model.remote_id.clone());
    req.system = vec![system.to_owned()];
    req.tools = registry.specs();
    req.messages = repair_tool_pairs(msgs);
    req.effort = effort;
    req.cache = CacheHints {
        breakpoints: cache_hints,
    };
    Ok(req)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dg_store::ModelRow;
    use dg_types::{EndpointId, ModelId};

    fn model() -> ModelRow {
        ModelRow {
            id: ModelId::new("m1"),
            endpoint_id: EndpointId::new("e1"),
            remote_id: "remote".into(),
            display_name: None,
            context_window: None,
            max_output: None,
            supports_tools: true,
            supports_vision: false,
            supports_reasoning: false,
            effort_levels_json: None,
            effort_map_json: None,
            price_in: None,
            price_out: None,
            price_cache_read: None,
            price_cache_write: None,
            hidden: false,
            overrides_json: "{}".into(),
            fetched_at: None,
        }
    }

    fn assistant_use(id: &str) -> Message {
        Message::new(
            Role::Assistant,
            vec![Block::ToolUse {
                call_id: id.into(),
                name: "read_file".into(),
                input: serde_json::json!({"path": "a.txt"}),
            }],
        )
    }

    #[test]
    fn missing_tool_result_becomes_an_error_result() {
        let msgs = vec![assistant_use("c1")];
        let repaired = repair_tool_pairs(msgs);
        assert_eq!(repaired.len(), 2);
        assert!(matches!(
            &repaired[1].blocks[0],
            Block::ToolResult { call_id, is_error, content }
                if call_id == "c1" && *is_error && content[0].as_text() == Some(CANCELLED_RESULT)
        ));
    }

    #[test]
    fn orphan_tool_result_is_dropped() {
        let msgs = vec![
            Message::new(Role::Assistant, vec![Block::text("hi")]),
            Message::new(
                Role::User,
                vec![Block::ToolResult {
                    call_id: "ghost".into(),
                    content: vec![Block::text("x")],
                    is_error: false,
                }],
            ),
        ];
        let repaired = repair_tool_pairs(msgs);
        assert_eq!(repaired.len(), 1, "{repaired:?}");
    }

    #[test]
    fn results_keep_call_order() {
        let msgs = vec![
            Message::new(
                Role::Assistant,
                vec![
                    Block::ToolUse {
                        call_id: "c1".into(),
                        name: "a".into(),
                        input: serde_json::json!({}),
                    },
                    Block::ToolUse {
                        call_id: "c2".into(),
                        name: "b".into(),
                        input: serde_json::json!({}),
                    },
                ],
            ),
            Message::new(
                Role::User,
                vec![
                    Block::ToolResult {
                        call_id: "c2".into(),
                        content: vec![Block::text("second")],
                        is_error: false,
                    },
                    Block::ToolResult {
                        call_id: "c1".into(),
                        content: vec![Block::text("first")],
                        is_error: false,
                    },
                ],
            ),
        ];
        let repaired = repair_tool_pairs(msgs);
        let ids: Vec<String> = repaired[1]
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::ToolResult { call_id, .. } => Some(call_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec!["c1".to_owned(), "c2".to_owned()]);
    }

    #[test]
    fn opaque_of_another_model_is_dropped() {
        let mut msgs = vec![Message::new(
            Role::Assistant,
            vec![
                Block::Reasoning {
                    text: Some("thinking".into()),
                    opaque: Some(dg_types::Opaque {
                        endpoint_id: EndpointId::new("other"),
                        model_id: ModelId::new("other"),
                        protocol: dg_types::Protocol::Anthropic,
                        data: serde_json::json!({"sig": "x"}),
                    }),
                },
                Block::text("hello"),
            ],
        )];
        filter_opaque(&mut msgs, &model());
        assert!(matches!(
            &msgs[0].blocks[0],
            Block::Reasoning {
                text: Some(_),
                opaque: None
            }
        ));
    }

    #[test]
    fn two_active_summaries_are_rejected() {
        let mut history = History::default();
        for i in 0..2 {
            history.msgs.push(crate::history::HistMsg {
                id: i,
                seq: i,
                turn_id: dg_types::TurnId::new("t"),
                msg: Message::new(Role::User, vec![Block::summary(format!("s{i}"))]),
            });
        }
        let registry = ToolRegistry::new();
        let err = build_request("sys", &registry, &history, &model(), None, false).unwrap_err();
        assert!(matches!(err, DgError::InvalidArgument(_)));
    }
}
