//! Queue items: the one way they are written, and how their bodies and send options are read back.

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{OptionalExtension, params};

use super::{
    ClaimSettlement, MAX_QUEUE_PREVIEW, bump, decode_claimed_intent, fail_claim, mission_of_agent,
    thread_agent, truncate_utf8,
};
use crate::error::{Rejection, invalid, issue, not_found};
use crate::scheduler;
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

/// Claims a queue item for the intent that will deliver it; no other code sets a `claim_id`, so no path starts parked work.
pub(super) fn claim_item(
    tx: &mut Tx,
    agent_id: &str,
    item_id: &str,
    claim: String,
) -> Result<(), Rejection> {
    scheduler::refuse_while_parked(tx, agent_id)?;
    let mut item = tx
        .get::<v1::QueueItem>(item_id)
        .cloned()
        .ok_or_else(not_found)?;
    bump(&mut item.r#ref);
    item.claim_id = Some(claim);
    tx.put(item);
    Ok(())
}

/// Whether outbox intent `intent_key` carries a queue item its agent may not start yet: the card may be raised after the claim.
pub(crate) fn intent_parked(tx: &Tx, agent_id: &str, intent_key: &str) -> Result<bool, Rejection> {
    if !scheduler::agent_parked(tx, agent_id) {
        return Ok(false);
    }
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
        return Ok(false);
    };
    let intent = decode_claimed_intent(intent_key.to_owned(), 0, &payload)?;
    Ok(intent.settlement().promoted_item_id.is_some())
}

/// Ends a claimed, undelivered intent of a parked agent: its item is queued again, unheld, and the owner's decision starts it.
pub(super) fn withdraw_parked(tx: &mut Tx, settlement: ClaimSettlement) -> Result<bool, Rejection> {
    let Err(refusal) = scheduler::refuse_while_parked(tx, &settlement.agent_id) else {
        return Ok(false);
    };
    tracing::info!(agent_id = %settlement.agent_id, intent_key = %settlement.intent_key, "queued work withdrawn: its agent waits on an owner card");
    fail_claim(tx, settlement, refusal.into_issue(), None)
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
