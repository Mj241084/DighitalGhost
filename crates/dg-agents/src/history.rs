//! In-memory active history of a run (§6.2, §6.5).
//!
//! The history is only mutated by the turn task. `next_seq` is kept in memory
//! because `Store::next_message_seq` reads from the file: it would not see
//! batched (not yet committed) writes.

use dg_store::{MessageRow, NewMessage, Store};
use dg_types::{
    Block, DgError, Message, MsgState, Result, Role, RunId, SessionId, TextKind, TurnId,
};

/// One active-history entry.
#[derive(Debug, Clone)]
pub struct HistMsg {
    pub id: i64,
    pub seq: i64,
    pub turn_id: TurnId,
    pub msg: Message,
}

impl HistMsg {
    /// True when this message is the Summary produced by compaction.
    #[must_use]
    pub fn is_summary(&self) -> bool {
        matches!(
            self.msg.blocks.first(),
            Some(Block::Text {
                kind: TextKind::Summary,
                ..
            })
        )
    }
}

/// Active history: `[latest Summary] + messages after `to_msg_seq` (§6.5).
#[derive(Debug, Default)]
pub struct History {
    pub msgs: Vec<HistMsg>,
    pub next_seq: i64,
}

fn role_str(r: Role) -> &'static str {
    if r == Role::Assistant {
        "assistant"
    } else {
        "user"
    }
}

/// Converts a stored message row into a history entry.
pub fn row_to_msg(r: &MessageRow) -> Result<HistMsg> {
    let blocks: Vec<Block> = serde_json::from_str(&r.blocks_json)
        .map_err(|e| DgError::Storage(format!("bad blocks_json in message {}: {e}", r.id)))?;
    let role = if r.role == "assistant" {
        Role::Assistant
    } else {
        Role::User
    };
    let state = MsgState::from_name(&r.state).unwrap_or_default();
    Ok(HistMsg {
        id: r.id,
        seq: r.seq,
        turn_id: r.turn_id.clone(),
        msg: Message {
            id: r.id,
            role,
            blocks,
            state,
        },
    })
}

impl History {
    /// Loads the active history of `run` from the store (§6.5 rule 1).
    pub async fn load(store: &Store, run: &RunId) -> Result<Self> {
        store.barrier().await?;
        let rows = store.load_active_history(run).await?;
        let next_seq = store.next_message_seq(run).await?;
        let msgs = rows.iter().map(row_to_msg).collect::<Result<Vec<_>>>()?;
        Ok(Self { msgs, next_seq })
    }

    /// Appends a message and persists it.
    #[allow(clippy::too_many_arguments)]
    pub async fn push(
        &mut self,
        store: &Store,
        session: &SessionId,
        run: &RunId,
        turn: &TurnId,
        role: Role,
        blocks: Vec<Block>,
        state: MsgState,
        model_id: Option<String>,
    ) -> Result<i64> {
        let seq = self.next_seq;
        let blocks_json = serde_json::to_string(&blocks).map_err(crate::jerr)?;
        let id = store
            .append_message(NewMessage {
                session_id: session.clone(),
                run_id: run.clone(),
                turn_id: turn.clone(),
                seq,
                role: role_str(role).to_owned(),
                blocks_json,
                state: state.as_str().to_owned(),
                model_id,
            })
            .await?;
        self.next_seq += 1;
        self.msgs.push(HistMsg {
            id,
            seq,
            turn_id: turn.clone(),
            msg: Message {
                id,
                role,
                blocks,
                state,
            },
        });
        Ok(id)
    }

    /// Appends blocks to the last message (queued user text / reminders, §6.4, §6.6)
    /// and persists them; the request prefix stays reproducible.
    pub async fn append_to_last(&mut self, store: &Store, extra: Vec<Block>) -> Result<i64> {
        let last = self
            .msgs
            .last_mut()
            .ok_or_else(|| DgError::InvalidArgument("empty history".to_owned()))?;
        last.msg.blocks.extend(extra);
        let json = serde_json::to_string(&last.msg.blocks).map_err(crate::jerr)?;
        store.update_message_blocks(last.id, &json).await?;
        Ok(last.id)
    }

    /// True when the last message is from the user (tool results / queued input).
    #[must_use]
    pub fn last_is_user(&self) -> bool {
        self.msgs.last().is_some_and(|m| m.msg.role == Role::User)
    }

    /// Number of active Summary messages; must never exceed 1 (§6.5).
    #[must_use]
    pub fn summary_count(&self) -> usize {
        self.msgs.iter().filter(|m| m.is_summary()).count()
    }
}
