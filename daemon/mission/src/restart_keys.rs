use crate::mission::{RestartEnvelopes, RestartPhase};
use crate::state::AttemptPhase;
use crate::storage::Tx;
use crate::turns::clear_attempt_in_tx;

/// Suffix of the one re-enqueue T10 allows after a proven non-execution.
pub const RETRY_SUFFIX: &str = ":r1";

/// T10's retry index, read from the envelope the retry was enqueued with; the intent key never decides it.
pub fn retry_index(envelopes: &RestartEnvelopes) -> u32 {
    envelopes.retry
}

pub fn retry_key(intent_key: &str) -> String {
    format!("{intent_key}{RETRY_SUFFIX}")
}

/// True while the restart's seed may have reached a provider, so its claim must stay claimed and be reconciled.
pub fn seed_in_flight(envelopes: &RestartEnvelopes) -> bool {
    matches!(
        envelopes.progress.as_ref().map(|progress| &progress.phase),
        Some(RestartPhase::Seeding(_))
    )
}

/// Clears `agent_id`'s active attempt when it is still `intent_key`'s: the attempt was proven never to run, which the
/// intent's own row records too. Without that record its outcome counts as unknown.
pub fn release_attempt_in_tx(tx: &mut Tx, agent_id: &str, intent_key: &str) {
    let released = clear_attempt_in_tx(tx, agent_id, |active| active.intent_key == intent_key);
    let reserved = released.is_some_and(|attempt| attempt.phase == AttemptPhase::Reserved);
    if reserved && let Err(rejection) = crate::mission::stamp_reservation_released(tx, intent_key) {
        tracing::error!(%agent_id, %intent_key, ?rejection, "a released reservation was not recorded; its outcome counts as unknown");
    }
}
