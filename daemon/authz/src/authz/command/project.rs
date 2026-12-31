//! Docs and scheduled tasks, plus the commands no agent may run.

use akort_proto::v1;
use tonic::Status;

use super::{AgentCall, misrouted};
use crate::authz::actions::CommandAction;
use crate::authz::read::require_own_docs_project;
use crate::authz::roles::CanonicalRole;
use crate::authz::schedule::{
    authorize_agent_schedule_target, ensure_agent_schedule_binding, require_schedule_manager,
    require_schedule_own_project,
};
use crate::authz::scope::trimmed_non_empty;

pub(super) fn authorize(call: &AgentCall<'_>) -> Result<(), Status> {
    let AgentCall {
        state,
        role,
        agent_id,
        mission_id,
        action,
        target,
        ..
    } = *call;
    match action {
        CommandAction::DocsWrite => {
            let speccer = state
                .get::<v1::Agent>(agent_id)
                .is_some_and(|agent| agent.role_key == "speccer");
            if !(speccer || matches!(role, CanonicalRole::Root) || role.is_subtree_coordinator()) {
                return Err(Status::permission_denied("docs is read-only for this role"));
            }
            let requested = akort_daemon_kernel::ledger::project_for_target(state, Some(target));
            require_own_docs_project(state, mission_id, requested.as_deref())
        }
        CommandAction::UpsertScheduledTask {
            scheduled_task_id,
            project_id,
            bound_mission_id,
            clear_bound_mission,
        } => {
            require_schedule_manager(role)?;
            let own = require_schedule_own_project(state, mission_id)?;
            if trimmed_non_empty(target.project_id.as_ref()).is_some_and(|p| p != own)
                || trimmed_non_empty(project_id.as_ref()).is_some_and(|p| p != own)
            {
                return Err(Status::permission_denied(
                    "cross-project scheduled task access denied",
                ));
            }
            if trimmed_non_empty(bound_mission_id.as_ref()).is_some_and(|m| m != mission_id) {
                return Err(Status::permission_denied(
                    "agent may only bind scheduled tasks to its own mission",
                ));
            }
            if let Some(id) = trimmed_non_empty(scheduled_task_id.as_ref()) {
                if let Some(existing) = state.get::<v1::ScheduledTask>(id) {
                    if existing.project_id != own {
                        return Err(Status::permission_denied(
                            "cross-project scheduled task access denied",
                        ));
                    }
                    ensure_agent_schedule_binding(existing, mission_id)?;
                    let effective_bound = if *clear_bound_mission {
                        None
                    } else {
                        trimmed_non_empty(bound_mission_id.as_ref())
                            .or_else(|| trimmed_non_empty(existing.bound_mission_id.as_ref()))
                    };
                    if effective_bound.is_some_and(|m| m != mission_id) {
                        return Err(Status::permission_denied(
                            "cannot mutate or run a schedule bound to another mission",
                        ));
                    }
                }
            } else {
                let effective = project_id
                    .as_deref()
                    .or(target.project_id.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if effective != Some(own) {
                    return Err(Status::permission_denied(
                        "scheduled task project_id must match agent mission project",
                    ));
                }
            }
            Ok(())
        }
        CommandAction::DeleteScheduledTask { scheduled_task_id }
        | CommandAction::RunScheduledTaskNow { scheduled_task_id } => {
            authorize_agent_schedule_target(state, role, mission_id, scheduled_task_id, target)
        }
        CommandAction::SetPermissions | CommandAction::DeclareResource => {
            Err(Status::permission_denied(format!(
                "agent role {} is not authorized for {action:?}",
                role.as_str()
            )))
        }
        CommandAction::OwnerOnly(method)
        | CommandAction::OwnerOrDeviceOnly(method)
        | CommandAction::BrowserBinding(method) => Err(Status::permission_denied(format!(
            "agent role {} is not authorized for {method}",
            role.as_str()
        ))),
        _ => Err(misrouted()),
    }
}
