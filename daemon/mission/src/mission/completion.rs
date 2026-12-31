//! How an agent ends and what brings it back: the one writer of `Done`, `Failed` and `Stopped`, and its hooks.

use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};

use super::{ask, blockers, child_results, waves};
use crate::error::{Rejection, issue};
use crate::ledger::{bump, revision};
use crate::state::{TurnEnd, agent_state};
use crate::storage::Tx;

/// Who brings work to an agent that has ended; a system notice never reopens a `Failed` one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// A message or restart from a person or an agent.
    Message,
    /// A notice or restart of the daemon itself.
    System,
}

/// How a delivery ended without a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryEnd {
    /// The Send was refused or provably never ran.
    Refused { reason: String },
    /// The agent's turn or pin had moved on before the Send or restart started.
    Stale,
    /// A wake whose notices no longer applied.
    NothingToSay,
    /// The restart failed and is not retried.
    RestartFailed { reason: String },
}

/// The only writer of `Done`, `Failed` and `Stopped`; any other state is refused. The caller refreshes the mission.
pub fn finish(
    tx: &mut Tx,
    agent_id: &str,
    state: AgentState,
    reason: Option<String>,
) -> Result<Option<u64>, Rejection> {
    if !waves::is_terminal(Some(state)) {
        tracing::error!(%agent_id, ?state, "finish called with a state that does not end an agent");
        return Err(issue(IssueCode::Unsupported));
    }
    let Some(mut agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(None);
    };
    let before = agent_state(&agent);
    if before == Some(state) && agent.overlay.is_none() {
        return Ok(Some(revision(&agent.r#ref)));
    }
    agent.state = Some(state as i32);
    agent.overlay = None;
    let rev = bump(&mut agent.r#ref);
    tx.put(agent);
    child_results::record(tx, agent_id, state, reason)?;
    ask::withdraw_requests(tx, agent_id)?;
    ask::reroute_from(tx, agent_id)?;
    waves::on_member_terminal(tx, agent_id)?;
    child_results::route_direct(tx, agent_id)?;
    if before == Some(AgentState::Running) {
        blockers::capacity_freed(tx, agent_id);
    }
    Ok(Some(rev))
}

/// Brings an ended agent back for new work. `false` when a `System` cause leaves a `Failed` agent ended: the caller
/// may leave it a notice but must not start it. No effect yet; lane N1 fills it.
pub fn reopen(_tx: &mut Tx, _agent_id: &str, _cause: Cause) -> Result<bool, Rejection> {
    Ok(true)
}

/// Decides what follows a settled turn, after its attempt is cleared. No effect yet; lane N1 fills it.
pub fn on_attempt_settled(_tx: &mut Tx, _agent_id: &str, _end: TurnEnd) -> Result<(), Rejection> {
    Ok(())
}

/// Decides what follows a Send or restart that ended without a turn; `intent_key` tells a system wake from a
/// message. No effect yet; lane N1 fills it.
pub fn on_delivery_ended(
    _tx: &mut Tx,
    _agent_id: &str,
    _intent_key: &str,
    _outcome: DeliveryEnd,
) -> Result<(), Rejection> {
    Ok(())
}

/// Whether something will still run this agent. Always `true`, which never completes one, until lane N1 fills it.
pub fn has_continuation(_tx: &Tx, _agent_id: &str) -> Result<bool, Rejection> {
    Ok(true)
}

/// Whether this agent or a child still works. Always `true`, which never completes one, until lane N1 fills it.
pub fn busy(_tx: &Tx, _agent_id: &str) -> Result<bool, Rejection> {
    Ok(true)
}

#[cfg(test)]
mod tests;
