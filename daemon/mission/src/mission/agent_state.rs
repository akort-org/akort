use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};

use super::{blockers, waves};
use crate::error::issue;
use crate::ledger::{bump, mission_of_agent, required, revision, target};
use crate::state::agent_state;
use crate::storage::Tx;

pub(crate) fn agent_target(
    meta_field: &Option<v1::CommandMeta>,
) -> Result<String, crate::error::Rejection> {
    required(target(meta_field)?.entity_id.as_ref())
}

/// Recomputes derived mission counts after agent or request transitions; writes only on change.
#[doc(hidden)]
pub fn refresh_mission(tx: &mut Tx, mission_id: &str) {
    let Some(mut mission) = tx.get::<v1::Mission>(mission_id).cloned() else {
        return;
    };
    let counts = tx.state().agent_counts(mission_id);
    let request_count = tx
        .rows::<v1::OwnerRequest>()
        .values()
        .filter(|request| {
            request.resolution.is_none()
                && mission_of_agent(tx.state(), &request.source_id).as_deref() == Some(mission_id)
        })
        .count() as u64;
    if mission.counts.as_ref() != Some(&counts) || mission.request_count != request_count {
        mission.counts = Some(counts);
        mission.request_count = request_count;
        bump(&mut mission.r#ref);
        tx.put(mission);
    }
}

/// Writes a state of a live agent; `Done`, `Failed` and `Stopped` are refused, only `completion::finish` writes them.
#[doc(hidden)]
pub fn set_agent_state(
    tx: &mut Tx,
    agent_id: &str,
    state: AgentState,
) -> Result<Option<u64>, crate::error::Rejection> {
    if waves::is_terminal(Some(state)) {
        tracing::error!(%agent_id, ?state, "an ending bypassed completion::finish; refused");
        return Err(issue(IssueCode::Unsupported));
    }
    let Some(mut agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(None);
    };
    if agent_state(&agent) == Some(state) && agent.overlay.is_none() {
        return Ok(Some(revision(&agent.r#ref)));
    }
    let stops_running =
        agent_state(&agent) == Some(AgentState::Running) && state != AgentState::Running;
    agent.state = Some(state as i32);
    if !matches!(
        state,
        AgentState::Running | AgentState::Waiting | AgentState::Queued
    ) {
        agent.overlay = None;
    }
    let rev = bump(&mut agent.r#ref);
    tx.put(agent);
    if stops_running {
        blockers::capacity_freed(tx, agent_id);
    }
    Ok(Some(rev))
}
