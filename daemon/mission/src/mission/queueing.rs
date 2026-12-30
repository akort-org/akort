//! Queue items: the one way they are written, and how their bodies and send options are read back.

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{OptionalExtension, params};

use super::citations::remove_owner_item;
use super::delivery::undo_fresh_context;
use super::start_gate::{Start, StartWait, start_waits};
use super::{
    ClaimSettlement, ENVELOPE_RETURNED, MAX_QUEUE_PREVIEW, SteerDraft, bump, decode_claimed_intent,
    fail_claim, mission_of_agent, stamp_intent, thread_agent, truncate_utf8,
};
use crate::error::{Rejection, invalid, issue, not_found};
use crate::state::{QueuedSendMeta, ref_id};
use crate::storage::Tx;

const NO_SEND_META_REASON: &str = "The queued message has no send record.";

/// The body of a sealed `MessageBody` batch this principal staged for `consumer`.
pub(super) fn read_sealed_text(
    tx: &Tx,
    message: &v1::Ref,
    consumer: &v1::Target,
) -> Result<String, Rejection> {
    let purpose = v1::StagePurpose::MessageBody;
    let bytes = crate::staging::read_sealed(tx, message, purpose, consumer)?;
    String::from_utf8(bytes).map_err(|_| invalid())
}

/// Writes a queue item together with its send options; no other code creates one for a new message.
pub(super) fn put_item(
    tx: &mut Tx,
    agent: &v1::Agent,
    message: v1::Ref,
    full_text: &str,
    send_meta: QueuedSendMeta,
) -> Option<v1::Ref> {
    let id = tx.next_id("queue");
    let item = v1::QueueItem {
        r#ref: Some(tx.make_ref("queue", &id, 1)),
        thread_id: agent.thread_id.clone(),
        order_key: format!("q{:012}", tx.internal_ref().sequence),
        message_ref: Some(message),
        origin_device: tx.device.to_owned(),
        held: false,
        claim_id: None,
        text_preview: truncate_utf8(full_text, MAX_QUEUE_PREVIEW).to_owned(),
    };
    let result = item.r#ref.clone();
    tx.internal().queued_send_meta.insert(id, send_meta);
    tx.put(item);
    result
}

/// Claims a queue item for the intent that will deliver it. No other code sets a `claim_id`, and this asks the start
/// gate itself, so no caller can start work that has to wait.
pub(super) fn claim_item(
    tx: &mut Tx,
    agent_id: &str,
    item_id: &str,
    claim: String,
    start: Start,
) -> Result<(), Rejection> {
    if let Some(wait) = start_waits(tx, agent_id, start)? {
        return Err(wait.refusal());
    }
    let mut item = tx
        .get::<v1::QueueItem>(item_id)
        .cloned()
        .ok_or_else(not_found)?;
    bump(&mut item.r#ref);
    item.claim_id = Some(claim);
    tx.put(item);
    Ok(())
}

/// Why the queue item that outbox intent `intent_key` carries may not start any more; `None` for the owner's own text.
pub(crate) fn claimed_item_waits(
    tx: &Tx,
    agent_id: &str,
    intent_key: &str,
) -> Result<Option<StartWait>, Rejection> {
    let Some(wait) = start_waits(tx, agent_id, Start::Claimed)? else {
        return Ok(None);
    };
    let payload: Option<Vec<u8>> = tx
        .sql
        .query_row(
            "SELECT payload FROM outbox WHERE intent_key = ?1",
            params![intent_key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| {
            tracing::error!(%intent_key, %error, "outbox payload cannot be read");
            issue(IssueCode::Unsupported)
        })?;
    let Some(payload) = payload else {
        return Ok(None);
    };
    let settlement = decode_claimed_intent(intent_key.to_owned(), 0, &payload)?.settlement();
    match (settlement.promoted_item_id, settlement.started_turn) {
        (None, _) => Ok(None),
        (Some(_), Some(_)) => Ok(Some(wait)),
        (Some(_), None) => start_waits(tx, agent_id, Start::JoinTurn),
    }
}

/// Ends a claimed, undelivered intent whose item has to wait: the item is queued again, unheld.
pub(super) fn withdraw(
    tx: &mut Tx,
    settlement: ClaimSettlement,
    wait: &StartWait,
) -> Result<bool, Rejection> {
    tracing::info!(agent_id = %settlement.agent_id, intent_key = %settlement.intent_key, ?wait, "queued work withdrawn");
    let outcome = before_dispatch(&settlement);
    fail_claim(tx, settlement, outcome, wait.refusal().into_issue(), None)
}

/// A claim that ends before this dispatch proves nothing about an earlier one: a SendNow may be retried after its
/// injection got no answer, while every other intent only goes back to pending on proof.
pub(super) fn before_dispatch(settlement: &ClaimSettlement) -> Returned {
    match settlement.hold_promoted && settlement.claim_generation > 1 {
        true => Returned::Unknown,
        false => Returned::NeverTaken(NotTaken::NotDispatched),
    }
}

/// How it is known that no provider took a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum NotTaken {
    /// Its claim ended before it was handed to a runner.
    NotDispatched,
    /// The runner failed before it reserved the delivery, the last step before a provider sees anything.
    NotReserved,
    /// The reservation was released because the delivery was proven never to have run.
    ReservationReleased,
}

/// What became of a message that comes back. Every caller has to say; there is no default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Returned {
    /// Everything its promotion wrote is undone: the queue is then the only place the message is.
    NeverTaken(NotTaken),
    /// The provider may have it, so the thread keeps the message and the context stays as it was cleared.
    Unknown,
}

/// Ends a claim: the item, or a Steer's own draft, is queued again, held if `hold` or if its outcome is unknown.
pub(super) fn return_to_queue(
    tx: &mut Tx,
    settlement: &ClaimSettlement,
    outcome: Returned,
    hold: bool,
) -> Result<(), Rejection> {
    let hold = hold || outcome == Returned::Unknown;
    let mut returned = false;
    if let Some(item_id) = &settlement.promoted_item_id
        && let Some(mut item) = tx.get::<v1::QueueItem>(item_id).cloned()
        && [&settlement.command_id, &settlement.intent_key]
            .iter()
            .any(|claim| item.claim_id.as_ref() == Some(claim))
    {
        bump(&mut item.r#ref);
        item.claim_id = None;
        item.held |= hold;
        tx.put(item);
        returned = true;
    }
    if let Some((thread_id, draft)) = settlement.draft.clone() {
        restore_draft(tx, thread_id, draft);
        returned = true;
    }
    if !returned {
        return Ok(());
    }
    stamp_intent(tx, &settlement.intent_key, ENVELOPE_RETURNED, &outcome)?;
    if outcome == Returned::Unknown {
        tracing::warn!(agent_id = %settlement.agent_id, intent_key = %settlement.intent_key, "a message of unknown outcome is held; the thread keeps it");
        return Ok(());
    }
    if let Some(message) = settlement
        .result_ref
        .as_ref()
        .filter(|result| result.kind == "transcript")
    {
        remove_owner_item(tx, &message.id)?;
    }
    match &settlement.cleared_context {
        Some(cleared) => undo_fresh_context(tx, &settlement.agent_id, cleared),
        None => Ok(()),
    }
}

/// OD1: a Steer that never ran comes back as the thread's first queued item, held so it is not sent unasked.
fn restore_draft(tx: &mut Tx, thread_id: String, draft: SteerDraft) {
    let id = tx.next_id("queue");
    let order_key = format!("a{:012}", tx.internal_ref().sequence);
    tx.put(v1::QueueItem {
        r#ref: Some(tx.make_ref("queue", &id, 1)),
        thread_id,
        order_key,
        message_ref: Some(draft.message),
        origin_device: tx.device.to_owned(),
        held: true,
        claim_id: None,
        text_preview: draft.preview,
    });
    tx.internal().queued_send_meta.insert(id, draft.meta);
}

/// Queues a spawn's task on `child` without starting it: the scheduler, or the child's next turn end, does that.
pub(crate) fn park_spawn_task(
    tx: &mut Tx,
    child: &v1::Target,
    message: v1::Ref,
) -> Result<(), Rejection> {
    let (agent, stored_target) = thread_agent(tx, child)?;
    let full_text = read_sealed_text(tx, &message, &stored_target)?;
    put_item(tx, &agent, message, &full_text, QueuedSendMeta::default());
    Ok(())
}

/// The send options of a queue item; an item without them is corrupt, never one to skip.
pub(super) fn send_meta(tx: &Tx, item_id: &str) -> Result<QueuedSendMeta, Rejection> {
    let found = tx.internal_ref().queued_send_meta.get(item_id).cloned();
    found.ok_or_else(|| {
        tracing::error!(%item_id, "queue item has no queued_send_meta");
        issue(IssueCode::Unsupported).with_reason(NO_SEND_META_REASON)
    })
}

/// A replacement body from a request: this principal must have staged it, for the item's thread or the item itself.
pub(super) fn read_replacement(
    tx: &Tx,
    agent: &v1::Agent,
    item_id: &str,
    message: &v1::Ref,
) -> Result<String, Rejection> {
    let purpose = v1::StagePurpose::MessageBody;
    read_for_item(tx, agent, item_id, |consumer| {
        crate::staging::read_sealed(tx, message, purpose, consumer)
    })
}

/// The body an existing queue item carries, whoever starts it now.
pub(super) fn read_queued(tx: &Tx, agent: &v1::Agent, item_id: &str) -> Result<String, Rejection> {
    read_for_item(tx, agent, item_id, |consumer| {
        crate::staging::read_committed(tx, item_id, consumer)
    })
}

fn read_for_item(
    tx: &Tx,
    agent: &v1::Agent,
    item_id: &str,
    read: impl Fn(&v1::Target) -> Result<Vec<u8>, Rejection>,
) -> Result<String, Rejection> {
    let agent_id = ref_id(&agent.r#ref);
    let thread_target = v1::Target {
        environment_id: tx.env.to_owned(),
        mission_id: mission_of_agent(tx.state(), &agent_id).filter(|m| !m.is_empty()),
        thread_id: Some(agent.thread_id.clone()),
        entity_id: Some(agent_id),
        ..Default::default()
    };
    let item_target = v1::Target {
        entity_id: Some(item_id.to_owned()),
        ..thread_target.clone()
    };
    let bytes = match read(&thread_target) {
        Err(rejection) if rejection.code() == Some(IssueCode::PermissionDenied) => {
            read(&item_target)?
        }
        outcome => outcome?,
    };
    String::from_utf8(bytes).map_err(|_| invalid())
}
