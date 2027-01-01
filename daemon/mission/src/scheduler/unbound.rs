//! The one rule every automatic rollover passes: nothing of the agent may still belong to the pin it leaves.

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::params;

use crate::error::{Rejection, issue};
use crate::mission::{
    AgentOutboxPayload, OUTBOX_KIND_CANCEL_TURN, OUTBOX_KIND_SEND, OUTBOX_KIND_STEER,
};
use crate::storage::{Tx, blob_payload};

/// Proof that an agent may leave its pin; only [`unbound_from_pin`] makes one, and the account search asks for it.
#[derive(Debug)]
pub struct Unbound(());

/// What would be lost on another pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bound {
    /// A claimed Send, a reserved or open attempt, or a cancel that has not ended its turn, on any session.
    Delivery,
    /// An open restart, or a Steer that restarts the turn.
    Restart,
}

impl Bound {
    pub fn refusal(self) -> Rejection {
        let reason = match self {
            Self::Delivery => {
                "The agent is taking a message on its current account. Try again after that turn."
            }
            Self::Restart => {
                "The agent is restarting on its current account. Try again after that."
            }
        };
        issue(IssueCode::OwnershipUncertain).with_reason(reason)
    }
}

/// Whether the agent may move to another pin now. Pending Sends bind nothing: they are restamped to the next pin.
#[doc(hidden)]
pub fn unbound_from_pin(tx: &Tx, agent_id: &str) -> Result<Result<Unbound, Bound>, Rejection> {
    let meta = tx.internal_ref().agents.get(agent_id);
    let attempt = meta.is_some_and(|meta| meta.active_attempt.is_some());
    if attempt || delivery_claimed(tx, agent_id)? {
        return Ok(Err(Bound::Delivery));
    }
    Ok(match restart_pending(tx, agent_id)? {
        true => Err(Bound::Restart),
        false => Ok(Unbound(())),
    })
}

fn delivery_claimed(tx: &Tx, agent_id: &str) -> Result<bool, Rejection> {
    tx.sql
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM outbox WHERE target_kind = 'agents' AND target_id = ?1
             AND (kind = ?2 AND state = 'claimed' OR kind = ?3 AND state != 'done'))",
            params![agent_id, OUTBOX_KIND_SEND, OUTBOX_KIND_CANCEL_TURN],
            |row| row.get(0),
        )
        .map_err(|error| {
            tracing::error!(%agent_id, %error, "the agent's open deliveries cannot be read");
            issue(IssueCode::Unsupported)
        })
}

/// An open restart, or a Steer that restarts the turn: each is bound to its pin and would be lost on another one.
pub(super) fn restart_pending(tx: &Tx, agent_id: &str) -> Result<bool, Rejection> {
    if crate::handoff::restart_open(tx, agent_id)? {
        return Ok(true);
    }
    let unreadable = |error: rusqlite::Error| {
        tracing::error!(%agent_id, %error, "the agent's open steers cannot be read");
        issue(IssueCode::Unsupported)
    };
    let mut open = tx
        .sql
        .prepare_cached(
            "SELECT payload FROM outbox
             WHERE kind = ?1 AND target_kind = 'agents' AND target_id = ?2 AND state != 'done'",
        )
        .map_err(unreadable)?;
    let payloads: Vec<Option<Vec<u8>>> = open
        .query_map(params![OUTBOX_KIND_STEER, agent_id], |row| {
            blob_payload(row, 0)
        })
        .and_then(Iterator::collect)
        .map_err(unreadable)?;
    Ok(payloads.into_iter().flatten().any(|payload| {
        matches!(
            serde_json::from_slice::<AgentOutboxPayload>(&payload),
            Ok(AgentOutboxPayload::Steer { method, .. })
                if method == v1::SteerMethod::SafeRestart as i32
        )
    }))
}
