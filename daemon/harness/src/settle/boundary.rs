//! Transactional fencing, accounting, executed-model verification, settlement, and hold writes.

use std::collections::BTreeSet;

use akort_proto::v1;

use super::{
    HoldPlan, OutageClose, OutageTerminal, ProviderSignal, Settled, Terminal, TurnAttempt,
    TurnGovernance, Unanswered, UsageSample, clear_attempt_in_tx, governance, record_usage_in_tx,
};
use crate::error::Rejection;
use crate::routing::governance::GovernanceError;
use crate::state::{
    ActiveAttempt, AgentHold, AttemptKey, AttemptKind, AttemptPhase, HoldReason, TurnEnd,
};
use crate::storage::Tx;

/// The cumulative total a runtime thread had counted when an attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watermark {
    pub account_key: String,
    pub thread_id: String,
    pub total: u64,
}

/// Writes the attempt's usage rows and raises its thread watermark in the settling tx, so neither commits without the other.
pub(super) fn account_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    terminal: &Terminal,
) -> Result<(), Rejection> {
    record_usage_in_tx(tx, agent_id, &terminal.usage)?;
    if let Some(watermark) = &terminal.watermark {
        advance_watermark_in_tx(tx, watermark);
    }
    Ok(())
}

/// Raises the thread's committed total, never lowering it, in the tx that settles the attempt.
fn advance_watermark_in_tx(tx: &mut Tx, watermark: &Watermark) {
    match tx.internal().accounts.get_mut(&watermark.account_key) {
        Some(account) => {
            let total = account
                .codex_thread_totals
                .entry(watermark.thread_id.clone())
                .or_default();
            *total = (*total).max(watermark.total);
        }
        None => {
            tracing::warn!(account = %watermark.account_key, "usage watermark for an unknown account dropped")
        }
    }
}

/// Why a settle or hold may not proceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fence {
    Current,
    /// A different turn, generation or pin: the attempt is over.
    Superseded,
    /// Same turn and pin, but ownership is not reconciled yet (an overlay or claimed effect); may pass later.
    Unreconciled,
}

/// Read-only mirror of `settle_turn_boundary`'s fences.
pub(super) fn fence(
    tx: &Tx,
    agent_id: &str,
    attempt: &TurnAttempt,
    pin_generation: u64,
) -> Result<Fence, Rejection> {
    let Some(meta) = tx.internal_ref().agents.get(agent_id) else {
        return Ok(Fence::Superseded);
    };
    let pin = tx
        .get::<akort_proto::v1::Pin>(agent_id)
        .map(|pin| pin.generation);
    if attempt.turn_id.is_empty()
        || meta.turn_id != attempt.turn_id
        || attempt.turn_generation == 0
        || meta.turn_generation != attempt.turn_generation
        || pin != Some(pin_generation)
    {
        return Ok(Fence::Superseded);
    }
    Ok(match crate::scheduler::turn_reconciled(tx, agent_id)? {
        true => Fence::Current,
        false => Fence::Unreconciled,
    })
}

/// Settles after the read-only pre-check and `write_slice`'s executed-model check: the outage close, or the turn
/// boundary and its hooks, the attempt cleared, rotation armed.
pub(super) fn settle_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    attempt: &TurnAttempt,
    pin_generation: u64,
    terminal: &Terminal,
    outage: Option<&OutageTerminal>,
) -> Result<Settled, Rejection> {
    match fence(tx, agent_id, attempt, pin_generation)? {
        Fence::Current => {}
        Fence::Superseded => {
            tracing::warn!(agent_id, ?attempt, "superseded settle; its attempt cleared");
            clear_attempt_in_tx(tx, agent_id, |active| is_attempt(active, attempt));
            return Ok(Settled::Dropped);
        }
        Fence::Unreconciled => {
            tracing::warn!(
                agent_id,
                ?attempt,
                "ownership-uncertain settle; dropped, attempt held"
            );
            return Ok(Settled::Dropped);
        }
    }
    if let (Some(signal), Some(close)) = (&terminal.signal, outage) {
        close(
            tx,
            &OutageClose {
                agent_id,
                attempt,
                pin_generation,
                signal,
            },
        )?;
        return Ok(Settled::OutageClosed);
    }
    // Settling may land a new route, so the reason names the harness that ran the turn before that.
    let reason = failure_reason(tx, agent_id, terminal);
    crate::mission::settle_turn(
        tx,
        agent_id,
        &attempt.turn_id,
        attempt.turn_generation,
        pin_generation,
    )?;
    mark_unanswered(tx, agent_id, attempt, terminal)?;
    if terminal.cut_off {
        // An outage has closed its turn above, with a hold of its own, and a Stop has taken the pin, so the fence ended it.
        crate::mission::delivery::mark_unanswered(tx, agent_id, &attempt.turn_id, CUT_OFF)?;
    }
    let end = TurnEnd {
        turn_id: attempt.turn_id.clone(),
        turn_generation: attempt.turn_generation,
        completed: terminal.completed,
        reason,
    };
    let cleared = clear_attempt_in_tx(tx, agent_id, |active| {
        active.intent_key == attempt.intent_key
    });
    crate::mission::completion::on_attempt_settled(tx, agent_id, end)?;
    if let Some(active) = cleared {
        crate::mission::rotation::arm_on_settle_in_tx(
            tx,
            agent_id,
            &active,
            terminal.usage.last(),
        )?;
    }
    if terminal.completed {
        tx.note_turn_completed(agent_id, &attempt.turn_id);
    }
    Ok(Settled::Settled)
}

/// True whatever failed; the program may still run.
const CUT_OFF: &str = "The agent's turn failed before it finished.";

/// Says in the thread that a failed turn left nothing there, or why Akort ended it, whatever its settle or model check decided.
pub(super) fn mark_unanswered(
    tx: &mut Tx,
    agent_id: &str,
    attempt: &TurnAttempt,
    terminal: &Terminal,
) -> Result<(), Rejection> {
    match unanswered_reason(tx, agent_id, terminal) {
        Some(reason) => {
            let label = match &terminal.unanswered {
                Some(Unanswered::Ended(_)) => reason,
                _ => format!("Not answered: {reason}"),
            };
            crate::mission::delivery::mark_unanswered(tx, agent_id, &attempt.turn_id, &label)
        }
        None => Ok(()),
    }
}

fn harness_name<'t>(tx: &'t Tx, agent_id: &str) -> &'t str {
    tx.get::<v1::Pin>(agent_id)
        .and_then(|pin| pin.route.as_ref())
        .map_or("the agent", |route| route.harness_key.as_str())
}

/// Why a turn did not complete, whether or not it left text; `None` only for a completed one.
fn failure_reason(tx: &Tx, agent_id: &str, terminal: &Terminal) -> Option<String> {
    if terminal.completed {
        return None;
    }
    // After some text a failure and a cancel read the same here; only the thread tells them apart.
    unanswered_reason(tx, agent_id, terminal).or_else(|| {
        let harness = harness_name(tx, agent_id);
        let signal = terminal.signal.as_ref();
        Some(match signal.and_then(|signal| signal.http_status) {
            Some(status) => format!("{harness} stopped before its turn finished (HTTP {status})"),
            None => format!("{harness} stopped before its turn finished"),
        })
    })
}

/// Why a failed turn left nothing in the thread, or why Akort ended it; `None` for any other turn.
fn unanswered_reason(tx: &Tx, agent_id: &str, terminal: &Terminal) -> Option<String> {
    let harness = || harness_name(tx, agent_id);
    Some(match terminal.unanswered.as_ref()? {
        Unanswered::Ended(why) => why.to_string(),
        Unanswered::NotRun(why) => why.to_string(),
        Unanswered::Failed {
            http_status: Some(status),
        } => format!("{} failed (HTTP {status})", harness()),
        Unanswered::Failed { http_status: None } => {
            format!("{} failed before it answered", harness())
        }
    })
}

/// The distinct models the provider reported; an empty model_key is an unreported field (see `CallUsage`), not an executed model.
pub(super) fn reported_models(usage: &[UsageSample]) -> BTreeSet<&str> {
    usage
        .iter()
        .filter_map(|sample| sample.call.as_ref())
        .map(|call| call.model_key.as_str())
        .filter(|model| !model.is_empty())
        .collect()
}

/// F521: checks every reported model against the dispatched policy; a strict mismatch, missing evidence on a strict or
/// gated turn, an unverifiable tuple, or lost dispatch facts fail the agent.
pub(super) fn executed_model_blocked(
    tx: &mut Tx,
    agent_id: &str,
    attempt: &TurnAttempt,
    gov: &TurnGovernance,
    evidence: &Terminal,
) -> Result<bool, Rejection> {
    let gov = match gov {
        TurnGovernance::Dispatched(gov) => gov,
        TurnGovernance::Lost(why) => {
            // Never the outage close: nobody knows the login of this turn, so its rejection may not count against the current one.
            let reason = match &evidence.signal {
                Some(signal) => format!("{why}. The provider also reported {}", reported(signal)),
                None => (*why).to_owned(),
            };
            refuse_turn(tx, agent_id, attempt, reason)?;
            return Ok(true);
        }
    };
    let authorized = gov.input();
    let mut executed = reported_models(&evidence.usage);
    // No evidence verifies as the empty model: a strict or gated turn then fails closed, a lenient one passes unrecorded.
    if executed.is_empty()
        && matches!(
            governance::executed_model_check(&authorized, &gov.policy, ""),
            Err(GovernanceError::ExecutedModelMismatch(_))
        )
    {
        executed.insert("");
    }
    for model in executed {
        let reason = match governance::record_executed_model_check(
            tx,
            &gov.mission_id,
            gov.plan_node_id.as_deref(),
            &authorized,
            &gov.policy,
            model,
        ) {
            Ok(_) => continue,
            Err(GovernanceError::Db(error)) => {
                tracing::error!(agent_id, ?attempt, %error, "executed model check not recorded; retried next tick");
                return Err(crate::error::issue(v1::IssueCode::Unsupported));
            }
            Err(error) => error.to_string(),
        };
        refuse_turn(tx, agent_id, attempt, reason)?;
        return Ok(true);
    }
    Ok(false)
}

/// A provider error in a few words.
fn reported(signal: &ProviderSignal) -> String {
    match (signal.http_status, signal.reason_code.as_str()) {
        (Some(status), _) => format!("HTTP {status}"),
        (None, "") if signal.network_failure => "a network failure".to_owned(),
        (None, "") => "an error".to_owned(),
        (None, code) => code.to_owned(),
    }
}

/// Ends a turn whose output must not be published: its attempt is cleared unsettled and its agent fails with `reason`.
fn refuse_turn(
    tx: &mut Tx,
    agent_id: &str,
    attempt: &TurnAttempt,
    reason: String,
) -> Result<(), Rejection> {
    clear_attempt_in_tx(tx, agent_id, |active| {
        active.intent_key == attempt.intent_key
    });
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.turn_settled = true;
    }
    tracing::error!(agent_id, ?attempt, %reason, "executed model refused; turn not settled, agent failed");
    crate::mission::completion::finish(tx, agent_id, v1::AgentState::Failed, Some(reason))?;
    if let Some(mission_id) = crate::mission::mission_of_agent(tx.state(), agent_id) {
        crate::mission::refresh_mission(tx, &mission_id);
    }
    Ok(())
}

/// True when `active` is exactly `attempt`: same intent and the same turn it was reserved for.
fn is_attempt(active: &ActiveAttempt, attempt: &TurnAttempt) -> bool {
    active.intent_key == attempt.intent_key
        && active.turn_id == attempt.turn_id
        && active.turn_generation == attempt.turn_generation
}

/// Durable `SettleFailed` hold, fenced like the settle it replaces; `None` defers it to a later tick.
pub(super) fn hold_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    attempt: &TurnAttempt,
    pin_generation: u64,
    hold: &HoldPlan,
) -> Result<Option<Settled>, Rejection> {
    match fence(tx, agent_id, attempt, pin_generation)? {
        Fence::Current => {}
        Fence::Unreconciled => {
            tracing::warn!(
                agent_id,
                ?attempt,
                "settle-failed hold waits for ownership to reconcile"
            );
            return Ok(None);
        }
        Fence::Superseded => {
            tracing::warn!(
                agent_id,
                ?attempt,
                "turn moved on before its settle-failed hold; usage kept, tail discarded"
            );
            record_usage_in_tx(tx, agent_id, &hold.usage)?;
            clear_attempt_in_tx(tx, agent_id, |active| is_attempt(active, attempt));
            return Ok(Some(Settled::Dropped));
        }
    }
    let since_ms = tx.now.timestamp_millis();
    let Some(meta) = tx.internal().agents.get_mut(agent_id) else {
        return Ok(Some(Settled::Dropped));
    };
    let recorded = meta
        .active_attempt
        .clone()
        .filter(|active| active.intent_key == attempt.intent_key);
    // Before L4a records active attempts the ledger's own identity is all that is known.
    let attempt = recorded.unwrap_or_else(|| ActiveAttempt {
        intent_key: attempt.intent_key.clone(),
        turn_id: attempt.turn_id.clone(),
        turn_generation: attempt.turn_generation,
        kind: AttemptKind::Send,
        key: AttemptKey::default(),
        session_gen: 0,
        session_bind_token: String::new(),
        pin_generation,
        phase: AttemptPhase::Accepted {
            provider_turn_id: None,
        },
    });
    let (truncated_bytes, truncated_rows) = (hold.truncated.bytes, hold.truncated.rows);
    tracing::error!(
        agent_id,
        ?attempt,
        truncated_bytes,
        truncated_rows,
        "settle refused; holding the agent with its unwritten usage and tail"
    );
    meta.agent_hold_id = super::super::session_store::mint_hold_id(meta);
    meta.hold = Some(AgentHold {
        reason: HoldReason::SettleFailed {
            attempt,
            usage: hold.usage.clone(),
            truncated_bytes,
            truncated_rows,
        },
        since_ms,
    });
    Ok(Some(Settled::Held))
}
