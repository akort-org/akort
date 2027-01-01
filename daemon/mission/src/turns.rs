use akort_daemon_kernel::usage::UsageSample;
use akort_provider_types::launch::TurnAttempt;

use crate::error::Rejection;
use crate::harness::ProviderSignal;
use crate::state::ActiveAttempt;
use crate::storage::Tx;

/// What L7a's outage close receives instead of the normal settle when a provider signal was recorded for the attempt.
pub struct OutageClose<'a> {
    pub agent_id: &'a str,
    pub attempt: &'a TurnAttempt,
    pub pin_generation: u64,
    pub signal: &'a ProviderSignal,
}

/// Writes attempt-keyed usage rows, deduped by `event_id`; never touches the watermark.
#[doc(hidden)]
pub fn record_usage_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    usage: &[UsageSample],
) -> Result<(), Rejection> {
    for sample in usage {
        match crate::usage_record::usage_call_for(tx.state(), agent_id, sample, tx.now) {
            Some(call) => akort_daemon_kernel::telemetry::record_usage_call(tx, &call)?,
            None => tracing::warn!(
                agent_id,
                "usage sample without session or agent; not recorded"
            ),
        }
    }
    Ok(())
}

/// Clears `agent_id`'s active attempt when `owns` claims it, returning it; a newer attempt is never touched.
#[doc(hidden)]
pub fn clear_attempt_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    owns: impl FnOnce(&ActiveAttempt) -> bool,
) -> Option<ActiveAttempt> {
    let meta = tx.internal().agents.get_mut(agent_id)?;
    let cleared = match meta.active_attempt.as_ref().is_some_and(owns) {
        true => {
            meta.attempt_governance = None;
            meta.active_attempt.take()
        }
        false => None,
    };
    // A turn settles before its attempt is cleared, so its account has room only now.
    if cleared.is_some() {
        // First, because freed capacity starts other agents in this same transaction.
        akort_daemon_kernel::tool_outputs::finalize_attempt(tx, &cleared);
        crate::mission::blockers::capacity_freed(tx, agent_id);
    }
    cleared
}

/// Stamps a runtime's acceptance on the reservation it answers; any other attempt, or none, is left as is.
#[doc(hidden)]
pub fn accept_attempt_in_tx(tx: &mut Tx, agent_id: &str, accepted: &ActiveAttempt) {
    let Some(meta) = tx.internal().agents.get_mut(agent_id) else {
        return;
    };
    let answers = |active: &ActiveAttempt| {
        let reserved = ActiveAttempt {
            phase: active.phase.clone(),
            ..accepted.clone()
        };
        reserved == *active
    };
    if let Some(active) = meta.active_attempt.as_mut()
        && answers(active)
    {
        active.phase = accepted.phase.clone();
    }
}
