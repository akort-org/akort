use akort_proto::v1::{self, AgentState, IssueCode};
use rusqlite::{OptionalExtension, params};

use super::auto_pin::has_spawn_route;
use super::checkout::{ClaimGate, claim_gate};
use super::close_sends::close_unsettled_sends;
use super::completion::{self, DeliveryEnd};
use super::envelope::{
    ClaimRecord, ENVELOPE_CLAIM, ENVELOPE_PRE_RESERVATION, ENVELOPE_SAFE_RESTART,
    decode_claimed_intent, envelope, hold_undecodable, with_envelope,
};
use super::intents::{AgentDispatchAction, ClaimedAgentIntent};
use super::owner_recovery::{agent_dispatch_held, awaiting_repin};
use super::restart_end::fail_restart;
use super::settlement::{claim_held, fail_claim, fail_dispatched, finish_claim, requeue_claim};
use super::{blockers, watchers, waves};
use crate::error::issue;
use crate::harness::session_store::{
    DispatchAuthorization, DispatchBlock, DispatchCheck, check_dispatch, revalidate_dispatch,
    turn_fence,
};
use crate::ledger::bump;
use crate::restart_keys::release_attempt_in_tx;
use crate::scheduler::leave_before_claim;
use crate::storage::{Tx, blob_payload};

#[doc(hidden)]
pub enum IntentClaim {
    Claimed(Box<ClaimedAgentIntent>, DispatchAuthorization),
    Cold,
    Blocked(DispatchBlock),
    /// Settled failed, never re-authorized: its turn or pin has moved, or its agent's folder failed.
    Stale,
    /// Another drain claimed or settled it first.
    Gone,
}

/// Claims one pending intent only if `check_dispatch` authorizes its agent in this same transaction.
#[doc(hidden)]
pub fn claim_intent(
    tx: &mut Tx,
    intent_key: &str,
    admission_open: bool,
) -> Result<IntentClaim, crate::error::Rejection> {
    claim_through(tx, intent_key, admission_open, claim_gate)
}

/// Whether the intent starts a turn, so that the agent's folder must be ready; a SendNow steer joins the running one.
fn starts_turn(action: &AgentDispatchAction) -> bool {
    match action {
        AgentDispatchAction::Send { .. } | AgentDispatchAction::RestartAgent { .. } => true,
        AgentDispatchAction::Steer { method, .. } => match method {
            v1::SteerMethod::SafeRestart => true,
            v1::SteerMethod::SendNow => false,
        },
        AgentDispatchAction::CancelTurn { .. } => false,
    }
}

/// The payload and claim generation of an outbox row.
type PendingRow = (Option<Vec<u8>>, i64);

/// The row of `intent_key` while it is pending.
fn pending_row(tx: &Tx, intent_key: &str) -> Result<Option<PendingRow>, crate::error::Rejection> {
    tx.sql
        .query_row(
            "SELECT payload, claim_generation FROM outbox WHERE intent_key = ?1 AND state = 'pending'",
            params![intent_key],
            |row| Ok((blob_payload(row, 0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))
}

/// [`claim_intent`] with the folder gate as an argument, so a test can close it.
fn claim_through(
    tx: &mut Tx,
    intent_key: &str,
    admission_open: bool,
    folder_gate: impl FnOnce(&mut Tx, &str) -> Result<ClaimGate, crate::error::Rejection>,
) -> Result<IntentClaim, crate::error::Rejection> {
    let Some((payload, generation)) = pending_row(tx, intent_key)? else {
        return Ok(IntentClaim::Gone);
    };
    let next_gen = (generation.max(0) as u64) + 1;
    let Some(mut payload) = payload else {
        hold_undecodable(tx, intent_key.to_owned());
        return Ok(IntentClaim::Gone);
    };
    let Ok(mut intent) = decode_claimed_intent(intent_key.to_owned(), next_gen, &payload) else {
        hold_undecodable(tx, intent_key.to_owned());
        return Ok(IntentClaim::Gone);
    };
    if !admission_open {
        return Ok(IntentClaim::Blocked(DispatchBlock::ShuttingDown));
    }
    // A Stop's cancel runs ahead of the resume fence: Stop itself raised that fence.
    if let AgentDispatchAction::CancelTurn { attempt } = &intent.dispatch.action {
        let record = ClaimRecord {
            session: Some((
                attempt.key.harness_key.clone(),
                attempt.key.provider_key.clone(),
                attempt.key.account_key.clone(),
            )),
            session_gen: attempt.session_gen,
        };
        let stamped = with_envelope(&payload, ENVELOPE_CLAIM, &record)?;
        tx.sql
            .execute(
                "UPDATE outbox SET state = 'claimed', claim_generation = ?2, payload = ?3
                 WHERE intent_key = ?1 AND state = 'pending'",
                params![intent_key, next_gen as i64, stamped],
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
        let auth = DispatchAuthorization {
            agent_id: intent.dispatch.agent_id.clone(),
            key: None,
            turn_gen: attempt.turn_generation,
            pin_gen: attempt.pin_generation,
            session_gen: attempt.session_gen,
        };
        return Ok(IntentClaim::Claimed(Box::new(intent), auth));
    }
    // Never two runtimes for one agent: nothing new starts on any route while any of its sessions is held.
    if agent_dispatch_held(tx, &intent.dispatch.agent_id)? {
        return Ok(IntentClaim::Blocked(DispatchBlock::RecoveryHold));
    }
    let restart = matches!(
        intent.dispatch.action,
        AgentDispatchAction::RestartAgent { .. }
    );
    // An agent whose first route, or re-pin after a resume, was not admitted has no pin: its Send waits for one.
    if matches!(intent.dispatch.action, AgentDispatchAction::Send { .. })
        && (has_spawn_route(tx, &intent.dispatch.agent_id)
            || awaiting_repin(tx, &intent.dispatch.agent_id))
    {
        return Ok(IntentClaim::Blocked(DispatchBlock::FenceMoved));
    }
    if starts_turn(&intent.dispatch.action) {
        match folder_gate(tx, &intent.dispatch.agent_id)? {
            ClaimGate::Ready => {}
            ClaimGate::Blocked => return Ok(IntentClaim::Blocked(DispatchBlock::FenceMoved)),
            ClaimGate::Failed { reason } => return fail_without_folder(tx, &intent, reason),
        }
    }
    // Before `check_dispatch`, which would wake the session of the account the agent leaves.
    if matches!(intent.dispatch.action, AgentDispatchAction::Send { .. })
        && leave_before_claim(tx, &intent.dispatch.agent_id, intent_key)?
    {
        let Some((Some(restamped), _)) = pending_row(tx, intent_key)? else {
            return Err(issue(IssueCode::Unsupported));
        };
        intent = decode_claimed_intent(intent_key.to_owned(), next_gen, &restamped)?;
        payload = restamped;
    }
    let auth = match check_dispatch(tx, &intent.dispatch.agent_id) {
        DispatchCheck::Authorized(auth) => auth,
        // W0-F1: waking a cold source would resume its old context natively; the restart plan retires it instead.
        DispatchCheck::Cold(key) if restart => {
            let Some(handle) = crate::harness::session_store::load(tx.sql, &key)
                .map_err(|_| issue(IssueCode::Unsupported))?
            else {
                return Ok(IntentClaim::Blocked(DispatchBlock::FenceMoved));
            };
            let turn = turn_fence(tx, &intent.dispatch.agent_id);
            DispatchAuthorization {
                agent_id: intent.dispatch.agent_id.clone(),
                key: Some(key),
                turn_gen: turn.turn_gen,
                pin_gen: turn.pin_gen,
                session_gen: handle.session_gen,
            }
        }
        DispatchCheck::Cold(_) => return Ok(IntentClaim::Cold),
        DispatchCheck::Blocked(block) => return Ok(IntentClaim::Blocked(block)),
    };
    let record = ClaimRecord {
        session: auth.key.as_ref().map(|key| {
            (
                key.harness_key.clone(),
                key.provider_key.clone(),
                key.account_key.clone(),
            )
        }),
        session_gen: auth.session_gen,
    };
    let stamped = with_envelope(&payload, ENVELOPE_CLAIM, &record)?;
    let stamped = with_envelope(&stamped, ENVELOPE_PRE_RESERVATION, &next_gen)?;
    tx.sql
        .execute(
            "UPDATE outbox SET state = 'claimed', claim_generation = ?2, payload = ?3
             WHERE intent_key = ?1 AND state = 'pending'",
            params![intent_key, next_gen as i64, stamped],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let created_for = intent.dispatch.origin;
    let owns_turn = envelope::<u64>(&payload, ENVELOPE_SAFE_RESTART) == Some(auth.turn_gen);
    if !owns_turn && (created_for.turn_gen != auth.turn_gen || created_for.pin_gen != auth.pin_gen)
    {
        fail_claim(
            tx,
            intent.settlement(),
            issue(IssueCode::StaleTurn).into_issue(),
            None,
        )?;
        return Ok(IntentClaim::Stale);
    }
    intent.dispatch.authorization = Some(auth.clone());
    Ok(IntentClaim::Claimed(Box::new(intent), auth))
}

/// Settles an intent whose agent has no folder and ends the agent, unless another attempt runs or it is a watcher.
fn fail_without_folder(
    tx: &mut Tx,
    intent: &ClaimedAgentIntent,
    reason: String,
) -> Result<IntentClaim, crate::error::Rejection> {
    let (agent_id, intent_key) = (&intent.dispatch.agent_id, &intent.dispatch.intent_key);
    let meta = tx.internal_ref().agents.get(agent_id);
    let attempt = meta.and_then(|meta| meta.active_attempt.as_ref());
    let running = attempt.is_some_and(|attempt| attempt.intent_key != *intent_key);
    let restart = matches!(
        intent.dispatch.action,
        AgentDispatchAction::RestartAgent { .. }
    );
    if running && restart {
        // Under the restart's new turn nobody would judge how the running one ends; the drain asks again within seconds.
        tracing::debug!(code = "checkout_failed_restart_waits", %agent_id, %intent_key, %reason, "a restart without a folder waits for the running turn");
        return Ok(IntentClaim::Blocked(DispatchBlock::FenceMoved));
    }
    mark_claimed(tx, intent_key, intent.dispatch.claim_generation)?;
    // The row was pending, so an attempt it reserved never ran.
    release_attempt_in_tx(tx, agent_id, intent_key);
    if running || watchers::is_watcher_agent(tx.state(), agent_id) {
        tracing::warn!(code = "checkout_failed_agent_kept", %agent_id, %intent_key, running, %reason, "only the intent fails; its agent is not ended");
        fail_restart(tx, intent.settlement(), reason, false)?;
        return Ok(IntentClaim::Stale);
    }
    tracing::warn!(code = "checkout_failed_agent_ended", %agent_id, %intent_key, %reason, "an agent without a folder is ended");
    // Ended first: settling a live agent starts its next queued message, which would ask for the folder again.
    completion::finish(tx, agent_id, AgentState::Failed, Some(reason.clone()))?;
    // A failback restarts the agent, which a failed one refuses; it stays for the next settlement.
    let failback = set_failback(tx, agent_id, false);
    let settlement = intent.settlement();
    let queued = settlement.promoted_item_id.clone();
    fail_restart(tx, settlement, reason, false)?;
    set_failback(tx, agent_id, failback);
    if matches!(intent.dispatch.action, AgentDispatchAction::Send { .. }) {
        release_item(tx, queued);
    }
    close_unsettled_sends(tx, agent_id, "checkout_failed")?;
    Ok(IntentClaim::Stale)
}

/// A queued message that never reached the agent runs first once a new message brings the agent back.
fn release_item(tx: &mut Tx, item_id: Option<String>) {
    let item = item_id.and_then(|id| tx.get::<v1::QueueItem>(&id).cloned());
    if let Some(mut item) = item.filter(|item| item.held && item.claim_id.is_none()) {
        item.held = false;
        bump(&mut item.r#ref);
        tx.put(item);
    }
}

/// Sets whether a failback is pending and answers whether one was.
fn set_failback(tx: &mut Tx, agent_id: &str, pending: bool) -> bool {
    let meta = tx.internal().agents.get_mut(agent_id);
    meta.is_some_and(|meta| std::mem::replace(&mut meta.failback_pending, pending))
}

/// `pending -> claimed` for an intent that is settled right after, without a dispatch.
fn mark_claimed(
    tx: &Tx,
    intent_key: &str,
    claim_generation: u64,
) -> Result<(), crate::error::Rejection> {
    tx.sql
        .execute(
            "UPDATE outbox SET state = 'claimed', claim_generation = ?2
             WHERE intent_key = ?1 AND state = 'pending'",
            params![intent_key, claim_generation as i64],
        )
        .map(drop)
        .map_err(|_| issue(IssueCode::Unsupported))
}

/// The dispatch-time revalidation tx: a still-authorized Send takes the system inbox as it stands now.
/// `Ok(None)` retires a wake Send with nothing left to deliver.
#[doc(hidden)]
pub fn revalidate_for_dispatch(
    tx: &mut Tx,
    mut item: Box<ClaimedAgentIntent>,
    auth: &DispatchAuthorization,
) -> Result<Result<Option<Box<ClaimedAgentIntent>>, DispatchBlock>, crate::error::Rejection> {
    let (intent_key, claim_generation) = (
        item.dispatch.intent_key.clone(),
        item.dispatch.claim_generation,
    );
    if !matches!(item.dispatch.action, AgentDispatchAction::CancelTurn { .. })
        && agent_dispatch_held(tx, &item.dispatch.agent_id)?
    {
        requeue_claim(tx, &intent_key, claim_generation)?;
        return Ok(Err(DispatchBlock::RecoveryHold));
    }
    if matches!(
        item.dispatch.action,
        AgentDispatchAction::RestartAgent { .. } | AgentDispatchAction::CancelTurn { .. }
    ) {
        // The restart's plan tx re-checks every fence against its durable progress; a cold source is expected here.
        return Ok(match claim_held(tx, &intent_key, claim_generation)? {
            true => Ok(Some(item)),
            false => Err(DispatchBlock::FenceMoved),
        });
    }
    if let Err(block) = revalidate_claim(tx, &intent_key, claim_generation, auth)? {
        return Ok(Err(block));
    }
    if let AgentDispatchAction::Send { payload_text } = &mut item.dispatch.action
        && !waves::copy_into_send(tx, &intent_key, &item.dispatch.agent_id, payload_text)?
    {
        finish_claim(tx, &intent_key, claim_generation, "done")?;
        waves::continue_after_failure(tx, &item.dispatch.agent_id)?;
        blockers::capacity_freed(tx, &item.dispatch.agent_id);
        completion::on_delivery_ended(
            tx,
            &item.dispatch.agent_id,
            &intent_key,
            DeliveryEnd::NothingToSay,
        )?;
        return Ok(Ok(None));
    }
    Ok(Ok(Some(item)))
}

/// Fails a pending intent whose session's resume the runtime permanently refused at this turn; never retried.
#[doc(hidden)]
pub fn refuse_intent(
    tx: &mut Tx,
    intent_key: &str,
    reason: String,
) -> Result<bool, crate::error::Rejection> {
    let row: Option<(Vec<u8>, i64)> = tx
        .sql
        .query_row(
            "SELECT payload, claim_generation FROM outbox WHERE intent_key = ?1 AND state = 'pending'",
            params![intent_key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let Some((payload, generation)) = row else {
        return Ok(false);
    };
    let next_gen = (generation.max(0) as u64) + 1;
    let intent = decode_claimed_intent(intent_key.to_owned(), next_gen, &payload)?;
    mark_claimed(tx, intent_key, next_gen)?;
    fail_dispatched(
        tx,
        intent.settlement(),
        format!("resume refused: {reason}"),
        None,
    )
}

/// Re-checks a claim's authorization right before runtime dispatch; a moved fence requeues it undispatched.
fn revalidate_claim(
    tx: &mut Tx,
    intent_key: &str,
    claim_generation: u64,
    auth: &DispatchAuthorization,
) -> Result<Result<(), DispatchBlock>, crate::error::Rejection> {
    if !claim_held(tx, intent_key, claim_generation)? {
        return Ok(Err(DispatchBlock::FenceMoved));
    }
    let checked = revalidate_dispatch(tx, auth);
    if checked.is_err() {
        requeue_claim(tx, intent_key, claim_generation)?;
    }
    Ok(checked)
}

#[cfg(test)]
mod tests;
