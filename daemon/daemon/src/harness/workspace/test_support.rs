use akort_proto::v1;

use crate::state::DaemonState;

pub(crate) fn agent_mission_project<'s>(
    state: &'s DaemonState,
    agent_id: &str,
) -> Option<(&'s str, &'s str)> {
    super::agent_mission_project(state, agent_id)
}

pub(crate) fn agent_workspace<'s>(
    state: &'s DaemonState,
    agent_id: &str,
) -> Option<(&'s str, &'s v1::Ref)> {
    super::agent_workspace(state, agent_id)
}
