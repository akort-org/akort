use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{OptionalExtension, params};

use super::completion::{self, DeliveryEnd};
use super::envelope::{ENVELOPE_CLAIM, ENVELOPE_RETRY, ENVELOPE_ROTATION, with_envelope};
use super::intents::{AgentOutboxReport, RestartEnvelopes};
use super::settlement::{ClaimSettlement, fail_dispatched, finish_claim, requeue_claim};
use super::turn_state::settle_turn;
use super::{rotation, waves};
use crate::error::issue;
use crate::outbox::OUTBOX_KIND_RESTART_AGENT;
use crate::storage::Tx;

/// A restart that left the runner `Transient`: a seed that may have reached a provider stays claimed for
/// reconcile; otherwise it is requeued with its durable progress, and the restart plan (never a cold wake) resumes it.
#[doc(hidden)]
pub fn restart_transient(
    tx: &mut Tx,
    intent_key: &str,
    claim_generation: u64,
) -> Result<bool, crate::error::Rejection> {
    let row = crate::harness::session_store::restart_row(tx, intent_key)
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if row.is_some_and(|row| crate::restart_keys::seed_in_flight(&row.envelopes)) {
        return Ok(false);
    }
    requeue_claim(tx, intent_key, claim_generation)
}

/// How `fail_restart` finished a claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum RestartEnd {
    /// The claim had already moved; nothing changed.
    Moved,
    /// Finished with its one T10 retry enqueued.
    Retried,
    /// Failed terminally, its turn settled (OD2).
    Failed,
}

impl RestartEnd {
    #[doc(hidden)]
    pub fn count(self, report: &mut AgentOutboxReport) {
        match self {
            RestartEnd::Moved => {}
            RestartEnd::Retried => report.retried += 1,
            RestartEnd::Failed => report.failed += 1,
        }
    }
}

/// A restart that cannot or did not execute. T10: the first proven non-execution finishes this row and enqueues
/// one `:r1` retry in the same tx; a retry, a Stop or an exhausted cap fails it, abandons its rotation and (OD2)
/// settles its turn, since nothing of it runs.
#[doc(hidden)]
pub fn fail_restart(
    tx: &mut Tx,
    s: ClaimSettlement,
    reason: String,
    retryable: bool,
) -> Result<RestartEnd, crate::error::Rejection> {
    let finished = |done: bool| match done {
        true => RestartEnd::Failed,
        false => RestartEnd::Moved,
    };
    let Some((agent_id, turn_id, turn_generation)) = s.restart_turn.clone() else {
        return fail_dispatched(tx, s, reason, None).map(finished);
    };
    let Some(envelopes) = crate::harness::session_store::restart_row(tx, &s.intent_key)
        .map_err(|_| issue(IssueCode::Unsupported))?
        .map(|row| row.envelopes)
    else {
        return Ok(RestartEnd::Moved);
    };
    let stopped = crate::harness::session_store::resume_fence(tx, &agent_id)
        == Some(crate::harness::session_store::ResumeFence::Stopped);
    if retryable
        && !stopped
        && crate::restart_keys::retry_index(&envelopes) == 0
        && let Some(retried) = retry_restart(tx, &s, &agent_id, &envelopes)?
    {
        return Ok(match retried {
            true => RestartEnd::Retried,
            false => RestartEnd::Moved,
        });
    }
    if let Some(rotation) = &envelopes.rotation {
        rotation::abandon_in_tx(tx, &agent_id, rotation.rotation_gen);
    }
    crate::restart_keys::release_attempt_in_tx(tx, &agent_id, &s.intent_key);
    let intent_key = s.intent_key.clone();
    if !fail_dispatched(tx, s, reason.clone(), None)? {
        return Ok(RestartEnd::Moved);
    }
    let pin_generation = tx
        .get::<v1::Pin>(&agent_id)
        .map(|pin| pin.generation)
        .unwrap_or_default();
    match settle_turn(tx, &agent_id, &turn_id, turn_generation, pin_generation) {
        Ok(_) => {}
        Err(rejection)
            if [IssueCode::StaleTurn, IssueCode::OwnershipUncertain]
                .iter()
                .any(|code| rejection.issue().code == Some(*code as i32)) =>
        {
            waves::continue_after_failure(tx, &agent_id)?;
        }
        Err(rejection) => return Err(rejection),
    }
    completion::on_delivery_ended(
        tx,
        &agent_id,
        &intent_key,
        DeliveryEnd::RestartFailed { reason },
    )?;
    Ok(RestartEnd::Failed)
}

/// T10's one retry: done here plus `<key>:r1` carrying the origin and progress; `None` when the rotation it
/// would retry is no longer the applied one.
fn retry_restart(
    tx: &mut Tx,
    s: &ClaimSettlement,
    agent_id: &str,
    envelopes: &RestartEnvelopes,
) -> Result<Option<bool>, crate::error::Rejection> {
    let rotation = match &envelopes.rotation {
        None => None,
        Some(sent) => {
            let applied = tx
                .internal_ref()
                .agents
                .get(agent_id)
                .and_then(|meta| meta.rotation.as_ref())
                .filter(|intent| {
                    intent.rotation_gen == sent.rotation_gen
                        && intent.state == crate::state::RotationState::Applied
                })
                .and_then(|intent| rotation::restart_rotation(intent, 1));
            match applied {
                Some(retried) => Some(retried),
                None => return Ok(None),
            }
        }
    };
    let payload: Option<Vec<u8>> = tx
        .sql
        .query_row(
            "SELECT payload FROM outbox WHERE intent_key = ?1 AND state = 'claimed' AND claim_generation = ?2",
            params![s.intent_key, s.claim_generation as i64],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let Some(payload) = payload else {
        return Ok(Some(false));
    };
    let mut value: serde_json::Value =
        serde_json::from_slice(&payload).map_err(|_| issue(IssueCode::Unsupported))?;
    if let Some(object) = value.as_object_mut() {
        object.remove(ENVELOPE_CLAIM);
    }
    let mut bytes = serde_json::to_vec(&value).map_err(|_| issue(IssueCode::Unsupported))?;
    if let Some(rotation) = &rotation {
        bytes = with_envelope(&bytes, ENVELOPE_ROTATION, rotation)?;
    }
    let retry = crate::restart_keys::retry_index(envelopes) + 1;
    bytes = with_envelope(&bytes, ENVELOPE_RETRY, &retry)?;
    if !finish_claim(tx, &s.intent_key, s.claim_generation, "done")? {
        return Ok(Some(false));
    }
    tx.enqueue(
        crate::restart_keys::retry_key(&s.intent_key),
        OUTBOX_KIND_RESTART_AGENT,
        ("agents", agent_id),
        bytes,
    );
    Ok(Some(true))
}
