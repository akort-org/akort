use akort_proto::v1;
use akort_proto::v1::IssueCode;
use prost::Message;
use rusqlite::{OptionalExtension, params};

use super::intents::{AgentOutboxPayload, ClaimedAgentIntent, SteerDraft, cancel_intent_key};
use super::outbox_decode::decode_outbox_payload;
use crate::error::{invalid, issue};
use crate::harness::session_store::turn_fence;
use crate::outbox::{AGENT_OUTBOX_KINDS, OUTBOX_KIND_CANCEL_TURN};
use crate::storage::{Tx, blob_payload};

/// An outbox payload SQLite stores as anything but a BLOB is unreadable on its own row, never a query error.
#[doc(hidden)]
pub fn load_claimed_agent_outbox(
    tx: &mut Tx,
) -> Result<Vec<ClaimedAgentIntent>, crate::error::Rejection> {
    let rows: Vec<(String, Option<Vec<u8>>, i64)> = {
        let mut stmt = tx
            .sql
            .prepare(
                "SELECT intent_key, payload, claim_generation FROM outbox
                 WHERE kind IN (?1, ?2, ?3, ?4) AND state = 'claimed'
                 ORDER BY created_cursor ASC, intent_key ASC",
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
        let mapped = stmt
            .query_map(rusqlite::params_from_iter(AGENT_OUTBOX_KINDS), |row| {
                Ok((row.get(0)?, blob_payload(row, 1)?, row.get(2)?))
            })
            .map_err(|_| issue(IssueCode::Unsupported))?;
        mapped
            .collect::<Result<_, _>>()
            .map_err(|_| issue(IssueCode::Unsupported))?
    };
    let mut claimed = Vec::new();
    for (intent_key, payload_bytes, current_gen) in rows {
        if held_for_owner(tx, &intent_key) {
            continue;
        }
        match payload_bytes.map(|bytes| {
            decode_claimed_intent(intent_key.clone(), current_gen.max(0) as u64, &bytes)
        }) {
            Some(Ok(intent)) => claimed.push(intent),
            _ => hold_undecodable(tx, intent_key),
        }
    }
    Ok(claimed)
}

pub(super) fn held_for_owner(tx: &Tx, intent_key: &str) -> bool {
    tx.internal_ref()
        .uncertain_outbox_intents
        .contains_key(intent_key)
}

/// Holds one row whose payload no longer decodes for the Owner, so it never blocks any other row.
pub(super) fn hold_undecodable(tx: &mut Tx, intent_key: String) {
    tracing::warn!(%intent_key, "outbox payload does not decode; held for the Owner");
    tx.internal()
        .uncertain_outbox_intents
        .insert(intent_key, UNDECODABLE_PAYLOAD.to_owned());
}

const UNDECODABLE_PAYLOAD: &str = "undecodable outbox payload";

pub(super) fn decode_claimed_intent(
    intent_key: String,
    claim_generation: u64,
    payload_bytes: &[u8],
) -> Result<ClaimedAgentIntent, crate::error::Rejection> {
    let mut intent = decode_outbox_payload(intent_key, claim_generation, payload_bytes)?;
    intent.draft = decode_steer_draft(&intent.dispatch.intent_key, payload_bytes)?;
    intent.promoted_send_item_id = envelope::<String>(payload_bytes, ENVELOPE_PROMOTED_ITEM);
    Ok(intent)
}

/// The draft fields are written together: all absent is no draft, and any one missing or unreadable refuses the row.
fn decode_steer_draft(
    intent_key: &str,
    payload_bytes: &[u8],
) -> Result<Option<SteerDraft>, crate::error::Rejection> {
    let payload: serde_json::Value =
        serde_json::from_slice(payload_bytes).map_err(|_| invalid())?;
    if [ENVELOPE_DRAFT, ENVELOPE_DRAFT_META, ENVELOPE_DRAFT_PREVIEW]
        .iter()
        .all(|field| payload.get(field).is_none())
    {
        return Ok(None);
    }
    let refused = |field: &str| {
        tracing::error!(%intent_key, field, "outbox draft field is missing or unreadable; the intent is never dispatched");
        invalid()
    };
    Ok(Some(SteerDraft {
        message: envelope::<Vec<u8>>(payload_bytes, ENVELOPE_DRAFT)
            .and_then(|bytes| v1::Ref::decode(bytes.as_slice()).ok())
            .ok_or_else(|| refused(ENVELOPE_DRAFT))?,
        meta: envelope(payload_bytes, ENVELOPE_DRAFT_META)
            .ok_or_else(|| refused(ENVELOPE_DRAFT_META))?,
        preview: envelope(payload_bytes, ENVELOPE_DRAFT_PREVIEW)
            .ok_or_else(|| refused(ENVELOPE_DRAFT_PREVIEW))?,
    }))
}

pub(super) const ENVELOPE_ORIGIN: &str = "origin";
pub(super) const ENVELOPE_CLAIM: &str = "claim";
pub(super) const ENVELOPE_ROTATION: &str = "rotation";
pub(super) const ENVELOPE_RETRY: &str = "retry";
/// A SendNow's own message ref (encoded `v1::Ref`), restored to the queue when it never executes.
pub(super) const ENVELOPE_DRAFT: &str = "draft";
pub(super) const ENVELOPE_DRAFT_META: &str = "draft_meta";
pub(super) const ENVELOPE_DRAFT_PREVIEW: &str = "draft_preview";
pub(super) const ENVELOPE_PROMOTED_ITEM: &str = "promoted_item_id";
pub const ENVELOPE_FRESH_CONTEXT: &str = "fresh_context";
/// The turn generation a SafeRestart Steer began; it owns that generation from then on.
pub(crate) const ENVELOPE_SAFE_RESTART: &str = "safe_restart_gen";
/// The claim generation whose delivery was reserved; nothing reaches a runtime before it is stamped.
pub(super) const ENVELOPE_RESERVED: &str = "reserved_claim";
/// The claim generation minted with explicit pre-reservation evidence; claims without it are never replayed.
pub(super) const ENVELOPE_PRE_RESERVATION: &str = "pre_reservation_claim";
/// A Stop cancel's resolution phase, on its own `cancel:` row.
const ENVELOPE_CANCEL: &str = "cancel_progress";

/// How a Stop's cancel ended; only these close its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CancelResolution {
    Cancelled,
    AlreadyTerminal,
    /// The provider proved it never ran the reserved attempt.
    NotExecuted,
    /// The exact session process (pid and start identity) or binding is proven gone.
    ProvenExit,
    /// The attempt settled through its own terminal.
    Terminal,
}

/// Where a Stop's cancel is; the row stays open until `Resolved`.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CancelPhase {
    #[default]
    Pending,
    /// An interrupt was written to the session's own process; its terminal or a proven exit resolves it.
    Sent {
        at_ms: i64,
    },
    /// Unprovable: the session is in `recovery_hold` with the attempt kept.
    Held {
        reason: String,
    },
    Resolved(CancelResolution),
}

/// The phase recorded on the `cancel:` row for `attempt_intent_key`; `None` when Stop enqueued no row.
#[doc(hidden)]
pub fn cancel_phase(
    tx: &Tx,
    attempt_intent_key: &str,
) -> Result<Option<CancelPhase>, crate::error::Rejection> {
    let payload: Option<Vec<u8>> = tx
        .sql
        .query_row(
            "SELECT payload FROM outbox WHERE intent_key = ?1",
            params![cancel_intent_key(attempt_intent_key)],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    Ok(payload.map(|payload| envelope(&payload, ENVELOPE_CANCEL).unwrap_or_default()))
}

/// Records an unresolved phase on the still-open `cancel:` row.
#[doc(hidden)]
pub fn stamp_cancel_in_tx(
    tx: &mut Tx,
    attempt_intent_key: &str,
    phase: &CancelPhase,
) -> Result<(), crate::error::Rejection> {
    let key = cancel_intent_key(attempt_intent_key);
    let payload: Option<Vec<u8>> = tx
        .sql
        .query_row(
            "SELECT payload FROM outbox WHERE intent_key = ?1 AND state != 'done'",
            params![key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if let Some(payload) = payload {
        let stamped = with_envelope(&payload, ENVELOPE_CANCEL, phase)?;
        tx.sql
            .execute(
                "UPDATE outbox SET payload = ?2 WHERE intent_key = ?1 AND state != 'done'",
                params![key, stamped],
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
    }
    Ok(())
}

/// The one commit that resolves a Stop's cancel: closes its row and lets the attempt go. It never releases a
/// session hold; a proven exit goes through the hibernator's own recovery transition afterwards.
#[doc(hidden)]
pub fn resolve_cancel_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    attempt_intent_key: &str,
    resolution: CancelResolution,
) -> Result<(), crate::error::Rejection> {
    stamp_cancel_in_tx(tx, attempt_intent_key, &CancelPhase::Resolved(resolution))?;
    tx.sql
        .execute(
            "UPDATE outbox SET state = 'done' WHERE intent_key = ?1 AND state != 'done'",
            params![cancel_intent_key(attempt_intent_key)],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    crate::restart_keys::release_attempt_in_tx(tx, agent_id, attempt_intent_key);
    Ok(())
}

/// Every unresolved Stop cancel row of `agent_id` by durable identity, never its payload: `(intent key, held for the Owner)`.
pub(crate) fn unresolved_cancels(
    tx: &Tx,
    agent_id: &str,
) -> Result<Vec<(String, bool)>, crate::error::Rejection> {
    let keys: Vec<String> = {
        let mut stmt = tx
            .sql
            .prepare(
                "SELECT intent_key FROM outbox
                 WHERE kind = ?1 AND target_kind = 'agents' AND target_id = ?2 AND state != 'done'",
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
        let mapped = stmt
            .query_map(params![OUTBOX_KIND_CANCEL_TURN, agent_id], |row| row.get(0))
            .map_err(|_| issue(IssueCode::Unsupported))?;
        mapped
            .collect::<Result<_, _>>()
            .map_err(|_| issue(IssueCode::Unsupported))?
    };
    Ok(keys
        .into_iter()
        .map(|key| {
            let held = held_for_owner(tx, &key);
            (key, held)
        })
        .collect())
}

/// Closes one Owner-held cancel row and its hold without reading its payload; the caller proved the runtime exited.
#[doc(hidden)]
pub fn close_held_cancel_in_tx(
    tx: &mut Tx,
    cancel_key: &str,
) -> Result<(), crate::error::Rejection> {
    tx.sql
        .execute(
            "UPDATE outbox SET state = 'done' WHERE intent_key = ?1 AND kind = ?2 AND state != 'done'",
            params![cancel_key, OUTBOX_KIND_CANCEL_TURN],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    tx.internal().uncertain_outbox_intents.remove(cancel_key);
    Ok(())
}
pub(crate) const ENVELOPE_PROGRESS: &str = "progress";

/// The claim's authorization persisted beside the payload, so quiescence can see which session it holds.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct ClaimRecord {
    /// `(harness_key, provider_key, account_key)` of the authorized session; `None` when the agent had none.
    pub(super) session: Option<(String, String, String)>,
    pub(super) session_gen: i64,
}

/// Reads an envelope field stored beside the tagged payload; serde ignores it when decoding the payload.
pub(crate) fn envelope<T: serde::de::DeserializeOwned>(payload: &[u8], field: &str) -> Option<T> {
    let value: serde_json::Value = serde_json::from_slice(payload).ok()?;
    serde_json::from_value(value.get(field)?.clone()).ok()
}

pub(crate) fn with_envelope<T: serde::Serialize>(
    payload: &[u8],
    field: &str,
    entry: &T,
) -> Result<Vec<u8>, crate::error::Rejection> {
    let mut value: serde_json::Value =
        serde_json::from_slice(payload).map_err(|_| issue(IssueCode::Unsupported))?;
    let entry = serde_json::to_value(entry).map_err(|_| issue(IssueCode::Unsupported))?;
    value
        .as_object_mut()
        .ok_or_else(|| issue(IssueCode::Unsupported))?
        .insert(field.to_owned(), entry);
    serde_json::to_vec(&value).map_err(|_| issue(IssueCode::Unsupported))
}

/// Serializes a new intent stamped with the agent's live turn and pin generations as its origin.
pub(super) fn encode_intent(
    tx: &Tx,
    agent_id: &str,
    payload: &AgentOutboxPayload,
) -> Result<Vec<u8>, crate::error::Rejection> {
    let bytes = serde_json::to_vec(payload).map_err(|_| issue(IssueCode::Unsupported))?;
    with_envelope(&bytes, ENVELOPE_ORIGIN, &turn_fence(tx, agent_id))
}
