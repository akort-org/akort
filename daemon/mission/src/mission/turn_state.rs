use akort_proto::v1;
use akort_proto::v1::AgentState;

use super::agent_state::{refresh_mission, set_agent_state};
use crate::ledger::mission_of_agent;
use crate::scheduler;
use crate::state::agent_state;
use crate::storage::Tx;

/// Mirror of `start_turn`: ends the turn through `turn_boundary`, then returns an agent still Running it to Waiting.
#[doc(hidden)]
pub fn settle_turn(
    tx: &mut Tx,
    agent_id: &str,
    turn_id: &str,
    turn_generation: u64,
    pin_generation: u64,
) -> Result<Option<v1::Pin>, crate::error::Rejection> {
    let next = scheduler::turn_boundary(tx, agent_id, turn_id, turn_generation, pin_generation)?;
    let still_current = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .is_some_and(|meta| meta.turn_id == turn_id);
    if still_current
        && tx
            .get::<v1::Agent>(agent_id)
            .is_some_and(|agent| agent_state(agent) == Some(AgentState::Running))
    {
        set_agent_state(tx, agent_id, AgentState::Waiting)?;
        if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
            refresh_mission(tx, &mission_id);
        }
    }
    Ok(next)
}

/// A dispatched Send's turn begins: the agent's turn advances and it is marked Running.
pub(super) fn start_turn(
    tx: &mut Tx,
    agent_id: &str,
    turn_id: String,
) -> Result<(), crate::error::Rejection> {
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.turn_id = turn_id;
        meta.turn_generation += 1;
        meta.turn_settled = false;
    }
    set_agent_state(tx, agent_id, AgentState::Running)?;
    if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
        refresh_mission(tx, &mission_id);
    }
    Ok(())
}
