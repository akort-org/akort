use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{OptionalExtension, params};

use super::close_sends::close_send;
use super::completion::{self, DeliveryEnd};
use super::intents::{AgentDispatchAction, ClaimedAgentIntent, SteerDraft};
use super::safe_restart::end_unexecuted_safe_restart;
use super::turn_state::start_turn;
use super::{blockers, delivery, waves};
use crate::error::issue;
use crate::harness::session_store::{TurnFence, turn_fence};
use crate::ledger::revision;
use crate::state::ActiveAttempt;
use crate::storage::Tx;

/// Settlement data copied off a claimed intent before its dispatch moves into the runner.
#[doc(hidden)]
pub struct ClaimSettlement {
    #[doc(hidden)]
    pub intent_key: String,
    pub(super) agent_id: String,
    #[doc(hidden)]
    pub claim_generation: u64,
    pub(super) command_id: String,
    pub(super) promoted_item_id: Option<String>,
    #[doc(hidden)]
    pub started_turn: Option<(String, String)>,
    /// A restart's own turn `(agent_id, turn_id, turn_generation)`, settled when the restart fails terminally.
    #[doc(hidden)]
    pub restart_turn: Option<(String, String, u64)>,
    /// A Stop's cancel: idempotent, so an interrupted claim is simply run again.
    #[doc(hidden)]
    pub cancel: bool,
    /// A Steer's own draft and the thread it returns to.
    draft: Option<(String, SteerDraft)>,
    /// A SendNow's promoted item comes back held: it was meant for a turn that is gone.
    hold_promoted: bool,
    /// A SafeRestart owns the generation it began: an uncertain delivery keeps its claim for reconcile.
    #[doc(hidden)]
    pub safe_restart: bool,
    origin: TurnFence,
    pub(super) actor: String,
    pub(super) device_id: String,
    pub(super) target: Option<v1::Target>,
    result_ref: Option<v1::Ref>,
    revision: u64,
}

impl ClaimedAgentIntent {
    #[doc(hidden)]
    pub fn settlement(&self) -> ClaimSettlement {
        let dispatch = &self.dispatch;
        let (promoted_item_id, started_turn) = match &dispatch.action {
            AgentDispatchAction::Steer {
                promoted_item_id, ..
            } => (promoted_item_id.clone(), None),
            AgentDispatchAction::RestartAgent { .. } | AgentDispatchAction::CancelTurn { .. } => {
                (None, None)
            }
            AgentDispatchAction::Send { .. } => (
                self.promoted_send_item_id.clone(),
                Some((dispatch.agent_id.clone(), dispatch.turn_id.clone())),
            ),
        };
        let restart_turn = matches!(dispatch.action, AgentDispatchAction::RestartAgent { .. })
            .then(|| {
                (
                    dispatch.agent_id.clone(),
                    dispatch.turn_id.clone(),
                    dispatch.turn_generation,
                )
            });
        ClaimSettlement {
            intent_key: dispatch.intent_key.clone(),
            agent_id: dispatch.agent_id.clone(),
            claim_generation: dispatch.claim_generation,
            command_id: dispatch.command_id.clone(),
            promoted_item_id,
            started_turn,
            restart_turn,
            cancel: matches!(dispatch.action, AgentDispatchAction::CancelTurn { .. }),
            draft: self
                .draft
                .clone()
                .map(|draft| (dispatch.thread_id.clone(), draft)),
            hold_promoted: matches!(
                dispatch.action,
                AgentDispatchAction::Steer {
                    method: v1::SteerMethod::SendNow,
                    ..
                }
            ),
            safe_restart: matches!(
                dispatch.action,
                AgentDispatchAction::Steer {
                    method: v1::SteerMethod::SafeRestart,
                    ..
                }
            ),
            origin: dispatch.origin,
            actor: self.actor.clone(),
            device_id: self.device_id.clone(),
            target: self.target.clone(),
            result_ref: self.result_ref.clone(),
            revision: self.revision,
        }
    }
}

/// CAS `claimed → state` on the exact claim generation; false when the claim already moved.
pub(super) fn finish_claim(
    tx: &mut Tx,
    intent_key: &str,
    claim_generation: u64,
    state: &str,
) -> Result<bool, crate::error::Rejection> {
    let updated = tx
        .sql
        .execute(
            "UPDATE outbox SET state = ?3
             WHERE intent_key = ?1 AND state = 'claimed' AND claim_generation = ?2",
            params![intent_key, claim_generation as i64, state],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    Ok(updated == 1)
}

/// True while `intent_key` is still claimed at exactly `claim_generation`.
pub(super) fn claim_held(
    tx: &Tx,
    intent_key: &str,
    claim_generation: u64,
) -> Result<bool, crate::error::Rejection> {
    Ok(claim_state(tx, intent_key, claim_generation)?.as_deref() == Some("claimed"))
}

/// The outbox state of `intent_key` while its row is still at exactly `claim_generation`.
fn claim_state(
    tx: &Tx,
    intent_key: &str,
    claim_generation: u64,
) -> Result<Option<String>, crate::error::Rejection> {
    tx.sql
        .query_row(
            "SELECT state FROM outbox WHERE intent_key = ?1 AND claim_generation = ?2",
            params![intent_key, claim_generation as i64],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))
}

/// Returns an undispatched claim to `pending` so a later drain retries it.
#[doc(hidden)]
pub fn requeue_claim(
    tx: &mut Tx,
    intent_key: &str,
    claim_generation: u64,
) -> Result<bool, crate::error::Rejection> {
    finish_claim(tx, intent_key, claim_generation, "pending")
}

/// How `settle_dispatched` left an acknowledged claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum Dispatched {
    /// This call settled the claim, done or closed as stale.
    Settled,
    /// A Send already closed at this claim (Stop/Restart) while in flight: only its acceptance is recorded.
    Closed,
    /// The claim moved to another generation; nothing of this dispatch is recorded.
    Moved,
}

/// The runtime owns the intent: its acceptance lands on the reservation, then mark it done, consume its promoted
/// item, start a Send's turn, complete the receipt. A Send closed at this exact claim still records acceptance.
#[doc(hidden)]
pub fn settle_dispatched(
    tx: &mut Tx,
    s: ClaimSettlement,
    accepted: Option<ActiveAttempt>,
) -> Result<Dispatched, crate::error::Rejection> {
    let closed = match claim_state(tx, &s.intent_key, s.claim_generation)?.as_deref() {
        Some("claimed") => false,
        Some("done") if s.started_turn.is_some() => true,
        _ => return Ok(Dispatched::Moved),
    };
    if let Some(accepted) = accepted.filter(|accepted| accepted.intent_key == s.intent_key) {
        crate::turns::accept_attempt_in_tx(tx, &s.agent_id, &accepted);
    }
    if closed {
        return Ok(Dispatched::Closed);
    }
    if let Some((agent_id, _)) = &s.started_turn
        && s.origin != turn_fence(tx, agent_id)
    {
        close_send(tx, &s.intent_key, true, "stale")?;
        waves::continue_after_failure(tx, &s.agent_id)?;
        completion::on_delivery_ended(tx, &s.agent_id, &s.intent_key, DeliveryEnd::Stale)?;
        return Ok(Dispatched::Settled);
    }
    if !finish_claim(tx, &s.intent_key, s.claim_generation, "done")? {
        return Ok(Dispatched::Moved);
    }
    if let Some(qid) = s.promoted_item_id
        && tx.get::<v1::QueueItem>(&qid).is_some_and(|q| {
            q.claim_id.as_deref() == Some(s.command_id.as_str())
                || q.claim_id.as_deref() == Some(s.intent_key.as_str())
        })
    {
        tx.internal().queued_send_meta.remove(&qid);
        tx.remove::<v1::QueueItem>(&qid);
    }
    let joined_turn = (s.started_turn.is_none() && !s.cancel).then(|| s.agent_id.clone());
    if let Some((agent_id, turn_id)) = s.started_turn {
        waves::on_send_started(tx, &agent_id, &s.intent_key, &turn_id)?;
        start_turn(tx, &agent_id, turn_id)?;
    }
    tx.settle_receipt(
        s.actor,
        s.device_id,
        v1::Receipt {
            client_request_id: s.command_id,
            target: s.target,
            phase: Some(v1::ReceiptPhase::Completed as i32),
            revision: s.revision,
            result: s.result_ref,
            ..Default::default()
        },
    );
    if let Some(agent_id) = joined_turn {
        judge_ended_turn(tx, &agent_id)?;
    }
    Ok(Dispatched::Settled)
}

/// A turn can end while the row of a restart or Steer in it is still open. The row counted as a continuation then, so
/// the ending is judged again once it closes.
fn judge_ended_turn(tx: &mut Tx, agent_id: &str) -> Result<(), crate::error::Rejection> {
    let ended = tx.internal_ref().agents.get(agent_id).and_then(|meta| {
        let over = meta.turn_settled && meta.active_attempt.is_none();
        meta.last_turn_end.clone().filter(|end| {
            over && end.turn_id == meta.turn_id && end.turn_generation == meta.turn_generation
        })
    });
    match ended {
        Some(end) => completion::on_attempt_settled(tx, agent_id, end),
        None => Ok(()),
    }
}

/// Runtime rejection or proven non-execution: fails the claim with a provider issue carrying `reason`.
#[doc(hidden)]
pub fn fail_dispatched(
    tx: &mut Tx,
    s: ClaimSettlement,
    reason: String,
    shown: Option<&str>,
) -> Result<bool, crate::error::Rejection> {
    let failure = v1::Issue {
        provider: Some(v1::ProviderError {
            reason_code: reason,
            ..Default::default()
        }),
        ..issue(IssueCode::ProviderFailure).into_issue()
    };
    fail_claim(tx, s, failure, shown)
}

/// Marks a claim done without running it: restores a promoted item's rank and fails the receipt with `failure`.
pub(super) fn fail_claim(
    tx: &mut Tx,
    s: ClaimSettlement,
    failure: v1::Issue,
    shown: Option<&str>,
) -> Result<bool, crate::error::Rejection> {
    if !finish_claim(tx, &s.intent_key, s.claim_generation, "done")? {
        return Ok(false);
    }
    let agent_id = s.agent_id.clone();
    // A Steer gives its draft back. A restart ends here only when stale; `fail_restart` reports every other end of one.
    let stale = failure.code == Some(IssueCode::StaleTurn as i32);
    let reported = s.started_turn.is_some() || (stale && s.restart_turn.is_some());
    let steer = s.started_turn.is_none() && s.restart_turn.is_none() && !s.cancel;
    let ended = reported.then(|| match stale {
        true => DeliveryEnd::Stale,
        false => DeliveryEnd::Refused {
            reason: delivery::undelivered_reason(&failure, shown).to_owned(),
        },
    });
    // A failed restart's turn is settled right after, and that settlement retries; a stale one has no turn to settle.
    let retries = stale || s.restart_turn.is_none();
    let from_queue = s.promoted_item_id.is_some();
    if let Some(qid) = s.promoted_item_id
        && let Some(mut q) = tx.get::<v1::QueueItem>(&qid).cloned()
        && (q.claim_id.as_deref() == Some(s.command_id.as_str())
            || q.claim_id.as_deref() == Some(s.intent_key.as_str()))
    {
        let next_rev = revision(&q.r#ref) + 1;
        q.r#ref = Some(tx.make_ref("queue", &qid, next_rev));
        q.claim_id = None;
        let hold_send_failure =
            s.started_turn.is_some() && failure.code != Some(IssueCode::StaleTurn as i32);
        q.held |= s.hold_promoted || hold_send_failure;
        tx.put(q);
    }
    if let Some((thread_id, draft)) = s.draft {
        restore_draft(tx, thread_id, draft);
    }
    if s.safe_restart {
        let reason = delivery::undelivered_reason(&failure, shown);
        end_unexecuted_safe_restart(tx, &s.agent_id, &s.intent_key, reason)?;
        waves::on_turn_settled(tx, &s.agent_id)?;
    }
    if let Some((agent_id, turn_id)) = &s.started_turn {
        // A stale Send that came off the queue is back in it, unheld: nothing was lost.
        let requeued = from_queue && failure.code == Some(IssueCode::StaleTurn as i32);
        if !requeued && !s.intent_key.starts_with(waves::WAKE_KEY_PREFIX) {
            delivery::mark_undelivered(tx, agent_id, turn_id, &s.intent_key, &failure, shown)?;
        }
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
            issue: Some(failure),
            ..Default::default()
        },
    );
    if retries {
        waves::continue_after_failure(tx, &agent_id)?;
    }
    blockers::capacity_freed(tx, &agent_id);
    match ended {
        Some(ended) => completion::on_delivery_ended(tx, &agent_id, &s.intent_key, ended)?,
        None if steer => judge_ended_turn(tx, &agent_id)?,
        None => {}
    }
    Ok(true)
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

/// Holds a still-claimed intent whose runtime outcome is unknowable for the Owner; never retried or closed unasked.
#[doc(hidden)]
pub fn fence_uncertain(
    tx: &mut Tx,
    intent_key: String,
    claim_generation: u64,
    reason: String,
) -> Result<bool, crate::error::Rejection> {
    let still_claimed = claim_held(tx, &intent_key, claim_generation)?;
    if still_claimed {
        tx.internal()
            .uncertain_outbox_intents
            .insert(intent_key, reason);
    }
    Ok(still_claimed)
}

#[cfg(test)]
mod tests;
