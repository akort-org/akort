use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};
use rusqlite::params;

use super::intents::AgentOutboxPayload;
use super::threads::{MAX_QUEUE_PREVIEW, non_empty, truncate_utf8};
use super::{delivery, owner_words, person_work, queueing};
use crate::error::{invalid, issue, not_found};
use crate::ledger::{bump, expect_revision, mission_of_agent, revision, target};
use crate::outbox::{OUTBOX_KIND_SEND, OUTBOX_KIND_STEER};
use crate::state::{agent_state, ref_id};
use crate::storage::{Accepted, Decision, Tx, blob_payload};

/// A Send whose turn the runtime has not yet acknowledged; a second Send would start a competing turn.
pub(super) fn unsettled_send(tx: &Tx, agent_id: &str) -> Result<bool, crate::error::Rejection> {
    if tx.has_staged_outbox_for(("agents", agent_id), &[OUTBOX_KIND_SEND]) {
        return Ok(true);
    }
    tx.sql
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM outbox WHERE kind = ?1 AND target_kind = 'agents' AND target_id = ?2 AND state != 'done')",
            params![OUTBOX_KIND_SEND, agent_id],
            |row| row.get::<_, i64>(0).map(|v| v != 0),
        )
        .map_err(|_| issue(IssueCode::Unsupported))
}

pub(crate) fn unsettled_send_or_restart(
    tx: &Tx,
    agent_id: &str,
) -> Result<bool, crate::error::Rejection> {
    if unsettled_send(tx, agent_id)? {
        return Ok(true);
    }
    let payloads: Vec<Option<Vec<u8>>> = {
        let mut stmt = tx
            .sql
            .prepare(
                "SELECT payload FROM outbox
                 WHERE kind = ?1 AND target_kind = 'agents' AND target_id = ?2 AND state != 'done'",
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
        let mapped = stmt
            .query_map(params![OUTBOX_KIND_STEER, agent_id], |row| {
                blob_payload(row, 0)
            })
            .map_err(|_| issue(IssueCode::Unsupported))?;
        mapped
            .collect::<Result<_, _>>()
            .map_err(|_| issue(IssueCode::Unsupported))?
    };
    Ok(payloads.into_iter().flatten().any(|bytes| {
        matches!(
            serde_json::from_slice::<AgentOutboxPayload>(&bytes),
            Ok(AgentOutboxPayload::Steer { method, .. })
                if method == v1::SteerMethod::SafeRestart as i32
        )
    }))
}

#[doc(hidden)]
pub fn edit_queue(tx: &mut Tx, request: &v1::EditQueueRequest) -> Decision {
    use v1::edit_queue_request::Edit;
    let mut item = tx
        .get::<v1::QueueItem>(&request.item_id)
        .cloned()
        .ok_or_else(not_found)?;
    expect_revision(&request.meta, revision(&item.r#ref))?;
    let mission_id = tx
        .rows::<v1::Agent>()
        .iter()
        .find(|(_, agent)| agent.thread_id == item.thread_id)
        .and_then(|(agent_id, _)| mission_of_agent(tx.state(), agent_id))
        .filter(|m| !m.is_empty());
    let stored_target = v1::Target {
        environment_id: tx.env.to_owned(),
        mission_id,
        thread_id: Some(item.thread_id.clone()),
        entity_id: Some(request.item_id.clone()),
        ..Default::default()
    };
    let consumer = target(&request.meta)?;
    let entity_ok = non_empty(&consumer.entity_id).is_none_or(|id| id == request.item_id);
    let thread_ok = non_empty(&consumer.thread_id).is_none_or(|thread| thread == item.thread_id);
    let mission_ok = non_empty(&consumer.mission_id)
        .is_none_or(|mission| stored_target.mission_id.as_deref() == Some(mission));
    if !entity_ok || !thread_ok || !mission_ok {
        return Err(invalid());
    }
    if item.claim_id.is_some() {
        return Err(issue(IssueCode::StaleTurn));
    }
    let was_held = item.held;
    match request.edit.as_ref().ok_or_else(invalid)? {
        Edit::ReplaceMessageRef(message) => {
            queueing::send_meta(tx, &request.item_id)?;
            let agent = tx
                .rows::<v1::Agent>()
                .values()
                .find(|agent| agent.thread_id == item.thread_id)
                .ok_or_else(not_found)?;
            let text = queueing::read_replacement(tx, agent, &request.item_id, message)?;
            item.text_preview = truncate_utf8(&text, MAX_QUEUE_PREVIEW).to_owned();
            let replaced = item.message_ref.replace(message.clone());
            if let (Some(from), Some(mission_id)) = (replaced, &stored_target.mission_id) {
                owner_words::follow_edit(tx, mission_id, &from.id, &message.id, &text)?;
            }
        }
        Edit::SetHeld(held) => item.held = *held,
        Edit::Remove(_) => {
            if let (Some(message), Some(mission_id)) =
                (&item.message_ref, &stored_target.mission_id)
            {
                owner_words::withdraw(tx, mission_id, &message.id)?;
            }
            tx.internal().queued_send_meta.remove(&request.item_id);
            tx.remove::<v1::QueueItem>(&request.item_id);
            return Ok(Accepted::completed(revision(&item.r#ref) + 1, None));
        }
        Edit::Move(_) => {
            let mut ordered: Vec<v1::QueueItem> = tx
                .rows::<v1::QueueItem>()
                .values()
                .filter(|other| other.thread_id == item.thread_id)
                .cloned()
                .collect();
            ordered.sort_by(|a, b| a.order_key.cmp(&b.order_key));
            ordered.retain(|other| ref_id(&other.r#ref) != request.item_id);
            let position = match request.before_id.as_deref() {
                Some(before) => ordered
                    .iter()
                    .position(|other| ref_id(&other.r#ref) == before)
                    .ok_or_else(not_found)?,
                None => ordered.len(),
            };
            ordered.insert(position, item.clone());
            let mut moved_rev = revision(&item.r#ref);
            let mut moved_ref = item.r#ref.clone();
            for (index, mut other) in ordered.into_iter().enumerate() {
                let key = format!("k{index:012}");
                if other.order_key != key {
                    other.order_key = key;
                    let rev = bump(&mut other.r#ref);
                    if ref_id(&other.r#ref) == request.item_id {
                        moved_rev = rev;
                        moved_ref = other.r#ref.clone();
                    }
                    tx.put(other);
                }
            }
            return Ok(Accepted::completed(moved_rev, moved_ref));
        }
    }
    let mut rev = bump(&mut item.r#ref);
    let mut result = item.r#ref.clone();
    let thread_id = item.thread_id.clone();
    let unheld = matches!(request.edit, Some(Edit::SetHeld(false)));
    tx.put(item);
    if unheld
        && let Some(agent_id) = tx
            .rows::<v1::Agent>()
            .iter()
            .find(|(_, a)| a.thread_id == thread_id)
            .map(|(id, _)| id.clone())
    {
        delivery::start_queued_work(tx, &agent_id)?;
        delivery::hold_unroutable(tx, &agent_id)?;
        if let Some(updated) = tx.get::<v1::QueueItem>(&request.item_id) {
            rev = revision(&updated.r#ref);
            result = updated.r#ref.clone();
        }
    }
    if unheld
        && was_held
        && let Some(mission_id) = stored_target.mission_id.as_deref()
    {
        person_work::stamp(tx, mission_id)?;
    }
    Ok(Accepted::completed(rev, result))
}

/// The agent's current turn, refused as stale unless it is `expected` and the agent has not finished.
pub(super) fn require_current_turn(
    tx: &Tx,
    agent: &v1::Agent,
    expected: &str,
) -> Result<String, crate::error::Rejection> {
    let is_unfinished = matches!(
        agent_state(agent),
        Some(AgentState::Running | AgentState::Waiting | AgentState::NeedsYou)
    );
    tx.internal_ref()
        .agents
        .get(&ref_id(&agent.r#ref))
        .map(|meta| meta.turn_id.clone())
        .filter(|turn| is_unfinished && !turn.is_empty() && turn == expected)
        .ok_or_else(|| issue(IssueCode::StaleTurn))
}
