use akort_provider_types::launch::TurnAttempt;

use super::completion;
use super::turn_state::settle_turn;
use crate::error::Rejection;
use crate::restart_keys::release_attempt_in_tx;
use crate::state::TurnEnd;
use crate::storage::Tx;

/// Why a turn ended whose runtime was proven gone.
#[doc(hidden)]
pub const RUNTIME_GONE_REASON: &str = "the agent's runtime stopped before its turn ended";

/// Ends a turn no runtime will report: settled, its attempt cleared, then judged as failed. Whatever goes on with the
/// agent must already count as its continuation here: a session hold, an open row, a queued message or a notice.
#[doc(hidden)]
pub fn settle_interrupted_turn(
    tx: &mut Tx,
    agent_id: &str,
    turn: &TurnAttempt,
    pin_generation: u64,
    reason: &str,
) -> Result<(), Rejection> {
    settle_turn(
        tx,
        agent_id,
        &turn.turn_id,
        turn.turn_generation,
        pin_generation,
    )?;
    release_attempt_in_tx(tx, agent_id, &turn.intent_key);
    let end = TurnEnd {
        turn_id: turn.turn_id.clone(),
        turn_generation: turn.turn_generation,
        completed: false,
        reason: Some(reason.to_owned()),
    };
    completion::on_attempt_settled(tx, agent_id, end)
}

#[cfg(test)]
pub(super) mod tests;
