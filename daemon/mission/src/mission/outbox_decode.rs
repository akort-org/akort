use akort_daemon_kernel::session::SessionKey;
use akort_proto::v1;
use akort_proto::v1::IssueCode;
use prost::Message;
use rusqlite::params;

use super::envelope::{
    ClaimRecord, ENVELOPE_CLAIM, ENVELOPE_ORIGIN, decode_claimed_intent, envelope, held_for_owner,
    hold_undecodable,
};
use super::intents::{
    AgentDispatch, AgentDispatchAction, AgentOutboxPayload, CancelOutboxPayload, ClaimedAgentIntent,
};
use crate::error::{invalid, issue};
use crate::harness::session_store::TurnFence;
use crate::outbox::AGENT_OUTBOX_KINDS;
use crate::storage::{Tx, blob_payload};

/// The session each claimed runtime intent of `agent_id` was authorized against; `None` entries hold no session.
#[doc(hidden)]
pub fn claimed_dispatch_keys(
    sql: &rusqlite::Connection,
    agent_id: &str,
) -> rusqlite::Result<Vec<Option<SessionKey>>> {
    let mut stmt = sql.prepare(
        "SELECT payload FROM outbox
         WHERE kind IN (?1, ?2, ?3, ?4) AND state = 'claimed' AND target_kind = 'agents' AND target_id = ?5",
    )?;
    let payloads = stmt
        .query_map(
            params![
                AGENT_OUTBOX_KINDS[0],
                AGENT_OUTBOX_KINDS[1],
                AGENT_OUTBOX_KINDS[2],
                AGENT_OUTBOX_KINDS[3],
                agent_id
            ],
            |row| row.get::<_, Vec<u8>>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(payloads
        .iter()
        .map(|payload| {
            envelope::<ClaimRecord>(payload, ENVELOPE_CLAIM)
                .and_then(|claim| claim.session)
                .map(|(harness_key, provider_key, account_key)| SessionKey {
                    agent_id: agent_id.to_owned(),
                    harness_key,
                    provider_key,
                    account_key,
                })
        })
        .collect())
}

pub(super) fn decode_outbox_payload(
    intent_key: String,
    claim_generation: u64,
    payload_bytes: &[u8],
) -> Result<ClaimedAgentIntent, crate::error::Rejection> {
    let payload: AgentOutboxPayload = match serde_json::from_slice(payload_bytes) {
        Ok(payload) => payload,
        Err(agent_err) => {
            let CancelOutboxPayload::CancelTurn { agent_id, attempt } =
                serde_json::from_slice(payload_bytes).map_err(|_| {
                    tracing::error!(%intent_key, error = %agent_err, "outbox payload cannot be decoded");
                    invalid()
                })?;
            return Ok(ClaimedAgentIntent {
                dispatch: AgentDispatch {
                    command_id: intent_key.clone(),
                    intent_key,
                    claim_generation,
                    agent_id,
                    thread_id: String::new(),
                    turn_id: attempt.turn_id.clone(),
                    turn_generation: attempt.turn_generation,
                    origin: TurnFence {
                        turn_gen: attempt.turn_generation,
                        pin_gen: attempt.pin_generation,
                    },
                    authorization: None,
                    attachments: Vec::new(),
                    action: AgentDispatchAction::CancelTurn { attempt },
                },
                actor: String::new(),
                device_id: String::new(),
                target: None,
                result_ref: None,
                revision: 0,
                draft: None,
                promoted_send_item_id: None,
            });
        }
    };
    let (AgentOutboxPayload::Steer {
        actor, device_id, ..
    }
    | AgentOutboxPayload::Send {
        actor, device_id, ..
    }
    | AgentOutboxPayload::RestartAgent {
        actor, device_id, ..
    }) = &payload;
    if !actor.is_empty() && device_id.is_empty() {
        tracing::error!(%intent_key, %actor, "outbox payload names an actor but no device; its receipt cannot be settled");
        return Err(invalid());
    }
    let Some(origin) = envelope::<TurnFence>(payload_bytes, ENVELOPE_ORIGIN) else {
        tracing::error!(%intent_key, "outbox payload names no turn fence; it is never dispatched");
        return Err(invalid());
    };
    let decode_target = |bytes: &[u8]| {
        (!bytes.is_empty())
            .then(|| v1::Target::decode(bytes).ok())
            .flatten()
    };
    let decode_ref = |bytes: &[u8]| {
        (!bytes.is_empty())
            .then(|| v1::Ref::decode(bytes).ok())
            .flatten()
    };
    match payload {
        AgentOutboxPayload::Steer {
            agent_id,
            thread_id,
            turn_id,
            turn_generation,
            method,
            payload_text,
            attachments,
            promoted_item_id,
            command_id,
            actor,
            device_id,
            target_bytes,
            result_ref_bytes,
            revision,
        } => {
            let method = v1::SteerMethod::try_from(method).map_err(|_| invalid())?;
            let attachments = decode_outbox_attachments(&intent_key, &attachments)?;
            Ok(ClaimedAgentIntent {
                dispatch: AgentDispatch {
                    intent_key,
                    claim_generation,
                    agent_id,
                    thread_id,
                    turn_id,
                    turn_generation,
                    command_id,
                    origin,
                    authorization: None,
                    attachments,
                    action: AgentDispatchAction::Steer {
                        method,
                        payload_text,
                        promoted_item_id,
                    },
                },
                actor,
                device_id,
                target: decode_target(&target_bytes),
                result_ref: decode_ref(&result_ref_bytes),
                revision,
                draft: None,
                promoted_send_item_id: None,
            })
        }
        AgentOutboxPayload::Send {
            agent_id,
            thread_id,
            turn_id,
            turn_generation,
            payload_text,
            attachments,
            command_id,
            actor,
            device_id,
            target_bytes,
            result_ref_bytes,
            revision,
        } => {
            let attachments = decode_outbox_attachments(&intent_key, &attachments)?;
            Ok(ClaimedAgentIntent {
                dispatch: AgentDispatch {
                    intent_key,
                    claim_generation,
                    agent_id,
                    thread_id,
                    turn_id,
                    turn_generation,
                    command_id,
                    origin,
                    authorization: None,
                    attachments,
                    action: AgentDispatchAction::Send { payload_text },
                },
                actor,
                device_id,
                target: decode_target(&target_bytes),
                result_ref: decode_ref(&result_ref_bytes),
                revision,
                draft: None,
                promoted_send_item_id: None,
            })
        }
        AgentOutboxPayload::RestartAgent {
            agent_id,
            thread_id,
            turn_id,
            turn_generation,
            context_policy,
            command_id,
            actor,
            device_id,
            target_bytes,
            result_ref_bytes,
            revision,
        } => {
            let context_policy =
                v1::ContextPolicy::try_from(context_policy).map_err(|_| invalid())?;
            Ok(ClaimedAgentIntent {
                dispatch: AgentDispatch {
                    intent_key,
                    claim_generation,
                    agent_id,
                    thread_id,
                    turn_id,
                    turn_generation,
                    command_id,
                    origin,
                    authorization: None,
                    attachments: Vec::new(),
                    action: AgentDispatchAction::RestartAgent { context_policy },
                },
                actor,
                device_id,
                target: decode_target(&target_bytes),
                result_ref: decode_ref(&result_ref_bytes),
                revision,
                draft: None,
                promoted_send_item_id: None,
            })
        }
    }
}

/// Decodes every attachment on an outbox intent; one unreadable entry refuses the whole message.
fn decode_outbox_attachments(
    intent_key: &str,
    raw: &[Vec<u8>],
) -> Result<Vec<v1::Attachment>, crate::error::Rejection> {
    raw.iter()
        .enumerate()
        .map(|(position, bytes)| {
            v1::Attachment::decode(bytes.as_slice()).map_err(|error| {
                tracing::error!(%intent_key, position, %error, "outbox attachment cannot be decoded");
                invalid()
            })
        })
        .collect()
}

/// `(intent_key, agent_id, is_cancel)` of every pending runtime intent, oldest first.
#[doc(hidden)]
pub fn pending_agent_outbox(
    tx: &mut Tx,
) -> Result<Vec<(String, String, bool)>, crate::error::Rejection> {
    let rows: Vec<(String, Option<Vec<u8>>, i64)> = {
        let mut stmt = tx
            .sql
            .prepare(
                "SELECT intent_key, payload, claim_generation FROM outbox
                 WHERE kind IN (?1, ?2, ?3, ?4) AND state = 'pending'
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
    let mut pending = Vec::new();
    for (intent_key, payload, generation) in rows {
        if held_for_owner(tx, &intent_key) {
            continue;
        }
        match payload.map(|bytes| {
            decode_claimed_intent(intent_key.clone(), generation.max(0) as u64, &bytes)
        }) {
            Some(Ok(intent)) => {
                let dispatch = intent.dispatch;
                let cancel = matches!(dispatch.action, AgentDispatchAction::CancelTurn { .. });
                pending.push((intent_key, dispatch.agent_id, cancel));
            }
            _ => hold_undecodable(tx, intent_key),
        }
    }
    Ok(pending)
}
