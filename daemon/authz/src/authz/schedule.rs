use akort_proto::v1;
use tonic::Status;

use super::roles::CanonicalRole;
use super::scope::{
    canonical_agent_mission, canonical_node_mission, is_same_or_descendant, trimmed_non_empty,
};
use crate::state::DaemonState;

#[doc(hidden)]
pub fn mission_project<'a>(state: &'a DaemonState, mission_id: &str) -> Option<&'a str> {
    state
        .get::<v1::Mission>(mission_id)
        .map(|mission| mission.project_id.as_str())
        .filter(|project| !project.is_empty())
}

pub(super) fn require_schedule_manager(role: CanonicalRole) -> Result<(), Status> {
    if matches!(
        role,
        CanonicalRole::Root | CanonicalRole::SubCoordinator | CanonicalRole::Lead
    ) {
        Ok(())
    } else {
        Err(Status::permission_denied(
            "scheduled tasks restricted to root, sub_coordinator, or lead",
        ))
    }
}

pub(super) fn require_schedule_own_project<'a>(
    state: &'a DaemonState,
    mission_id: &str,
) -> Result<&'a str, Status> {
    mission_project(state, mission_id)
        .ok_or_else(|| Status::permission_denied("agent mission project not found"))
}

pub(super) fn ensure_agent_schedule_binding(
    existing: &v1::ScheduledTask,
    mission_id: &str,
) -> Result<(), Status> {
    if trimmed_non_empty(existing.bound_mission_id.as_ref()).is_some_and(|m| m != mission_id) {
        return Err(Status::permission_denied(
            "cannot mutate or run a schedule bound to another mission",
        ));
    }
    Ok(())
}

pub(super) fn authorize_agent_schedule_target(
    state: &DaemonState,
    role: CanonicalRole,
    mission_id: &str,
    scheduled_task_id: &str,
    target: &v1::Target,
) -> Result<(), Status> {
    require_schedule_manager(role)?;
    let own = require_schedule_own_project(state, mission_id)?;
    if trimmed_non_empty(target.project_id.as_ref()).is_some_and(|p| p != own) {
        return Err(Status::permission_denied(
            "cross-project scheduled task access denied",
        ));
    }
    let id = scheduled_task_id.trim();
    if !id.is_empty()
        && let Some(task) = state.get::<v1::ScheduledTask>(id)
    {
        if task.project_id != own {
            return Err(Status::permission_denied(
                "cross-project scheduled task access denied",
            ));
        }
        ensure_agent_schedule_binding(task, mission_id)?;
    }
    Ok(())
}

pub(super) fn holder_authorized_for_agent(
    state: &DaemonState,
    role: CanonicalRole,
    caller_agent_id: &str,
    caller_mission_id: &str,
    holder_id: &str,
) -> bool {
    if holder_id.is_empty() {
        return false;
    }
    if holder_id == caller_agent_id {
        return true;
    }
    if state.get::<v1::Agent>(holder_id).is_some() {
        if canonical_agent_mission(state, holder_id) != Some(caller_mission_id) {
            return false;
        }
        return match role {
            CanonicalRole::Root => true,
            CanonicalRole::Lead | CanonicalRole::SubCoordinator | CanonicalRole::Fanout => {
                is_same_or_descendant(state, caller_agent_id, holder_id)
            }
            _ => false,
        };
    }
    if let Some(node) = state.get::<v1::PlanNode>(holder_id) {
        if canonical_node_mission(state, holder_id) != Some(caller_mission_id) {
            return false;
        }
        return match role {
            CanonicalRole::Root => true,
            CanonicalRole::Lead | CanonicalRole::SubCoordinator | CanonicalRole::Fanout => {
                is_same_or_descendant(state, caller_agent_id, &node.owner)
            }
            CanonicalRole::Implementer
            | CanonicalRole::HighReasoningImplementer
            | CanonicalRole::Tester => node.owner == caller_agent_id,
            _ => false,
        };
    }
    false
}
