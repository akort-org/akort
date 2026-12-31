//! What an ended agent leaves for its parent: recorded once, then delivered by its wave's barrier or directly.

use akort_proto::v1::AgentState;

use crate::error::Rejection;
use crate::state::TerminalResult;
use crate::storage::Tx;

/// Stores the ending in the agent's `open_results` unless it is exempt. No effect yet; lane N1 fills it.
pub(super) fn record(
    _tx: &mut Tx,
    _agent_id: &str,
    _state: AgentState,
    _reason: Option<String>,
) -> Result<(), Rejection> {
    Ok(())
}

/// Takes every open result of the wave's members, each with its agent id. Takes none yet; lane N1 fills it.
pub(super) fn consume_for_barrier(
    _tx: &mut Tx,
    _wave_id: &str,
) -> Result<Vec<(String, TerminalResult)>, Rejection> {
    Ok(Vec::new())
}

/// Sends the parent what no barrier will deliver. No effect yet; lane N1 fills it.
pub(super) fn route_direct(_tx: &mut Tx, _agent_id: &str) -> Result<(), Rejection> {
    Ok(())
}
