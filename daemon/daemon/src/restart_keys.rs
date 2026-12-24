use crate::mission::{RestartEnvelopes, RestartPhase};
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

/// Clears `agent_id`'s active attempt when it is still `intent_key`'s: the attempt was proven never to run.
pub fn release_attempt_in_tx(tx: &mut Tx, agent_id: &str, intent_key: &str) {
    clear_attempt_in_tx(tx, agent_id, |active| active.intent_key == intent_key);
}
