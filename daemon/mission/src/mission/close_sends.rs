use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{OptionalExtension, params};

use super::envelope::{decode_claimed_intent, held_for_owner};
use super::outbox_decode::decode_outbox_payload;
use super::{blockers, citations};
use crate::clock::ts;
use crate::error::issue;
use crate::ledger::revision;
use crate::outbox::{OUTBOX_KIND_RESTART_AGENT, OUTBOX_KIND_SEND};
use crate::storage::{Tx, blob_payload};

/// Closes every unsettled Send of `agent_id` in the caller's tx: unclaimed ones are voided, claimed ones end `unknown`.
pub(super) fn close_unsettled_sends(
    tx: &mut Tx,
    agent_id: &str,
    cause: &str,
) -> Result<(), crate::error::Rejection> {
    for (intent_key, state) in unsettled_sends(tx, agent_id)? {
        close_send(tx, &intent_key, state == "claimed", cause)?;
    }
    Ok(())
}

/// The Owner's explicit close of `agent_id`'s Sends held for an unknowable outcome or an undecodable payload.
pub(super) fn close_held_sends(tx: &mut Tx, agent_id: &str) -> Result<(), crate::error::Rejection> {
    let held: Vec<(String, String)> = unsettled_sends(tx, agent_id)?
        .into_iter()
        .filter(|(intent_key, _)| held_for_owner(tx, intent_key))
        .collect();
    for (intent_key, state) in held {
        close_send(tx, &intent_key, state == "claimed", "owner")?;
    }
    Ok(())
}

pub(super) fn has_held_sends(tx: &Tx, agent_id: &str) -> Result<bool, crate::error::Rejection> {
    Ok(unsettled_sends(tx, agent_id)?
        .iter()
        .any(|(intent_key, _)| held_for_owner(tx, intent_key)))
}

/// Provably unstarted (`pending`, `claim_generation == 0`) unreadable restart rows of `agent_id`.
/// Claimed or previously claimed (`claim_generation > 0`) rows are excluded and still require exit proof.
fn unstarted_unreadable_restarts(
    tx: &Tx,
    agent_id: &str,
) -> Result<Vec<String>, crate::error::Rejection> {
    let rows: Vec<(String, Option<Vec<u8>>, i64)> = {
        let mut stmt = tx
            .sql
            .prepare(
                "SELECT intent_key, payload, claim_generation FROM outbox
                 WHERE kind = ?1 AND target_kind = 'agents' AND target_id = ?2 AND state = 'pending'
                 ORDER BY created_cursor ASC, intent_key ASC",
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
        let mapped = stmt
            .query_map(params![OUTBOX_KIND_RESTART_AGENT, agent_id], |row| {
                Ok((row.get(0)?, blob_payload(row, 1)?, row.get(2)?))
            })
            .map_err(|_| issue(IssueCode::Unsupported))?;
        mapped
            .collect::<Result<_, _>>()
            .map_err(|_| issue(IssueCode::Unsupported))?
    };
    Ok(rows
        .into_iter()
        .filter_map(|(intent_key, payload, claim_generation)| {
            if claim_generation != 0 {
                return None;
            }
            let readable = payload
                .as_deref()
                .is_some_and(|bytes| decode_outbox_payload(intent_key.clone(), 0, bytes).is_ok());
            (!readable).then_some(intent_key)
        })
        .collect())
}

pub(super) fn has_unstarted_unreadable_restarts(
    tx: &Tx,
    agent_id: &str,
) -> Result<bool, crate::error::Rejection> {
    Ok(!unstarted_unreadable_restarts(tx, agent_id)?.is_empty())
}

pub(super) fn close_unstarted_unreadable_restarts(
    tx: &mut Tx,
    agent_id: &str,
) -> Result<(), crate::error::Rejection> {
    for intent_key in unstarted_unreadable_restarts(tx, agent_id)? {
        tx.sql
            .execute(
                "UPDATE outbox SET state = 'done'
                 WHERE intent_key = ?1 AND kind = ?2 AND target_kind = 'agents' AND target_id = ?3
                   AND state = 'pending' AND claim_generation = 0",
                params![intent_key, OUTBOX_KIND_RESTART_AGENT, agent_id],
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
        tx.internal().uncertain_outbox_intents.remove(&intent_key);
        tracing::warn!(%intent_key, %agent_id, "owner closed an unstarted unreadable restart row");
    }
    blockers::capacity_freed(tx, agent_id);
    Ok(())
}

fn unsettled_sends(
    tx: &Tx,
    agent_id: &str,
) -> Result<Vec<(String, String)>, crate::error::Rejection> {
    let rows: Vec<(String, String)> = {
        let mut stmt = tx
            .sql
            .prepare(
                "SELECT intent_key, state FROM outbox
                 WHERE kind = ?1 AND target_kind = 'agents' AND target_id = ?2 AND state != 'done'
                 ORDER BY created_cursor ASC, intent_key ASC",
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
        let mapped = stmt
            .query_map(params![OUTBOX_KIND_SEND, agent_id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .map_err(|_| issue(IssueCode::Unsupported))?;
        mapped
            .collect::<Result<_, _>>()
            .map_err(|_| issue(IssueCode::Unsupported))?
    };
    Ok(rows)
}

/// Marks one Send done without starting its turn, fails its receipt and leaves a transcript notice.
pub(super) fn close_send(
    tx: &mut Tx,
    intent_key: &str,
    claimed: bool,
    cause: &str,
) -> Result<bool, crate::error::Rejection> {
    let payload: Option<Option<Vec<u8>>> = tx
        .sql
        .query_row(
            "SELECT payload FROM outbox WHERE intent_key = ?1 AND state != 'done'",
            params![intent_key],
            |row| blob_payload(row, 0),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let Some(payload) = payload else {
        return Ok(false);
    };
    tx.sql
        .execute(
            "UPDATE outbox SET state = 'done' WHERE intent_key = ?1 AND state != 'done'",
            params![intent_key],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    tx.internal().uncertain_outbox_intents.remove(intent_key);
    let Some(Ok(intent)) =
        payload.map(|bytes| decode_claimed_intent(intent_key.to_owned(), 0, &bytes))
    else {
        tracing::warn!(%intent_key, cause, "closed an undecodable Send; its receipt cannot be settled");
        return Ok(true);
    };
    let s = intent.settlement();
    let sender = s.agent_id.clone();
    if let Some(qid) = &s.promoted_item_id
        && let Some(mut q) = tx.get::<v1::QueueItem>(qid).cloned()
        && (q.claim_id.as_deref() == Some(s.command_id.as_str())
            || q.claim_id.as_deref() == Some(s.intent_key.as_str()))
    {
        let next_rev = revision(&q.r#ref) + 1;
        q.r#ref = Some(tx.make_ref("queue", qid, next_rev));
        q.claim_id = None;
        q.held |= claimed;
        tx.put(q);
    }
    let (code, label) = match claimed {
        true => (
            IssueCode::OwnershipUncertain,
            format!("send_outcome_unknown:{cause}"),
        ),
        false => (IssueCode::StaleTurn, format!("send_cancelled:{cause}")),
    };
    if let Some((agent_id, _)) = &s.started_turn
        && let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned()
    {
        let ordinal = citations::next_ordinal(tx, &agent.thread_id)?;
        let turn_id = tx
            .internal_ref()
            .agents
            .get(agent_id)
            .map(|meta| meta.turn_id.clone())
            .unwrap_or_default();
        let (item_id, marker_id) = (tx.next_id("transcript"), tx.next_id("marker"));
        tx.put(v1::TranscriptItem {
            r#ref: Some(tx.make_ref("transcript", &item_id, 1)),
            thread_id: agent.thread_id,
            turn_id,
            wave_id: agent.wave_id.unwrap_or_default(),
            ordinal,
            occurred_at: Some(ts(tx.now)),
            body: Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
                marker_id,
                label,
            })),
            attachments: Vec::new(),
            citations: Vec::new(),
        });
    }
    tx.settle_receipt(
        s.actor,
        s.device_id,
        v1::Receipt {
            client_request_id: s.command_id,
            target: s.target,
            phase: Some(v1::ReceiptPhase::Failed as i32),
            revision: 0,
            result: None,
            issue: Some(issue(code).into_issue()),
            ..Default::default()
        },
    );
    blockers::capacity_freed(tx, &sender);
    Ok(true)
}
