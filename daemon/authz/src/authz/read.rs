use akort_proto::v1;
use tonic::Status;

use super::actions::ReadScope;
use super::fences::verify_agent_state_fences;
use super::roles::{BuiltInTool, CanonicalRole, capability_allowed};
use super::schedule::{mission_project, require_schedule_manager, require_schedule_own_project};
use super::scope::{
    canonical_agent_mission, canonical_node_mission, canonical_thread_agent, is_direct_scope_role,
    is_same_or_descendant, is_self_or_direct_child, non_empty, trimmed_non_empty,
};
use super::transcript_scope::{artifact_readable_by_mission, verified_import_scope};
use super::visibility::{Viewer, agent_can_see_thread};
use crate::identity::ActorKind;
use crate::state::DaemonState;
use crate::transcript::{Transcripts, is_imported_thread};

/// Wave scope shared by request authorization and member row visibility: same mission, and leads/fanouts only reach their own descendants' waves.
fn wave_parent_in_scope(
    state: &DaemonState,
    role: CanonicalRole,
    agent_id: &str,
    mission_id: &str,
    wave_parent_id: &str,
) -> Result<(), Status> {
    if canonical_agent_mission(state, wave_parent_id) != Some(mission_id) {
        return Err(Status::permission_denied("cross-mission wave read denied"));
    }
    if matches!(
        role,
        CanonicalRole::Lead | CanonicalRole::SubCoordinator | CanonicalRole::Fanout
    ) && !is_same_or_descendant(state, agent_id, wave_parent_id)
    {
        return Err(Status::permission_denied(
            "lead/fanout wave read restricted to own descendants",
        ));
    }
    Ok(())
}

/// Wave member rows are visible iff the viewer holds `wave_manage` and the wave is within its wave scope; independent of `subtree_read`.
pub fn agent_can_see_wave_member(state: &DaemonState, viewer: &Viewer<'_>, wave_id: &str) -> bool {
    match &viewer.actor.kind {
        ActorKind::Owner | ActorKind::Device => true,
        ActorKind::Agent {
            agent_id,
            mission_id,
            ..
        } => viewer.role.is_some_and(|role| {
            viewer.has(BuiltInTool::WaveManage)
                && state.get::<v1::Wave>(wave_id).is_some_and(|wave| {
                    wave_parent_in_scope(state, role, agent_id, mission_id, &wave.parent_id).is_ok()
                })
        }),
        ActorKind::Bridge { .. } => false,
    }
}

/// The viewer's caps must come from `effective_role_class` / `role_allowlist` for its key.
pub fn authorize_read(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    scope: &ReadScope,
) -> Result<(), Status> {
    match &viewer.actor.kind {
        ActorKind::Owner => Ok(()),
        ActorKind::Device => match scope {
            ReadScope::OwnerOnly => Err(Status::permission_denied(
                "owner-only read denied for paired device",
            )),
            ReadScope::Thread { thread_id } => {
                if let Some(tid) = non_empty(thread_id.as_ref())
                    && is_imported_thread(tid)
                    && !agent_can_see_thread(state, viewer, tid)
                {
                    return Err(Status::permission_denied(
                        "imported session thread is outside caller scope",
                    ));
                }
                Ok(())
            }
            _ => Ok(()),
        },
        ActorKind::Agent {
            agent_id,
            role_key,
            mission_id,
            owner_epoch,
            pin_generation,
            ..
        } => {
            let role = verify_agent_state_fences(
                state,
                agent_id,
                role_key,
                viewer.role,
                mission_id,
                *owner_epoch,
                *pin_generation,
            )?;
            authorize_agent_read(
                state,
                viewer.transcripts,
                role,
                viewer.allow.as_deref(),
                agent_id,
                mission_id,
                scope,
            )
        }
        ActorKind::Bridge { .. } => match scope {
            ReadScope::Browser { .. } => Ok(()),
            _ => Err(Status::permission_denied(BRIDGE_LIMITED)),
        },
    }
}

pub(super) const BRIDGE_LIMITED: &str = "bridge credential is limited to local browser RPCs";

pub(super) fn authorize_agent_read(
    state: &DaemonState,
    transcripts: Option<Transcripts<'_>>,
    role: CanonicalRole,
    allow: Option<&[String]>,
    agent_id: &str,
    mission_id: &str,
    scope: &ReadScope,
) -> Result<(), Status> {
    let has = |cap| capability_allowed(role, allow, cap);
    match scope {
        ReadScope::OwnerOnly | ReadScope::HostAdmin => Err(Status::permission_denied(
            "host/admin read denied for agent actor",
        )),
        ReadScope::Plan {
            mission_id: req_mission,
            node_id,
        } => {
            if !has(BuiltInTool::PlanRead) {
                return Err(Status::permission_denied("plan_read capability required"));
            }
            if non_empty(req_mission.as_ref()).is_some_and(|m| m != mission_id) {
                return Err(Status::permission_denied("cross-mission plan read denied"));
            }
            if let Some(nid) = non_empty(node_id.as_ref())
                && state.get::<v1::PlanNode>(nid).is_some()
                && canonical_node_mission(state, nid) != Some(mission_id)
            {
                return Err(Status::permission_denied("cross-mission node read denied"));
            }
            Ok(())
        }
        ReadScope::Browser {
            mission_id: req_mission,
            node_id,
        } => authorize_agent_read(
            state,
            transcripts,
            role,
            allow,
            agent_id,
            mission_id,
            &ReadScope::Plan {
                mission_id: req_mission.clone(),
                node_id: node_id.clone(),
            },
        ),
        ReadScope::Contracts {
            mission_id: req_mission,
        } => {
            if !has(BuiltInTool::ContractRead) {
                return Err(Status::permission_denied(
                    "contract_read capability required",
                ));
            }
            if non_empty(req_mission.as_ref()).is_some_and(|m| m != mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission contract read denied",
                ));
            }
            Ok(())
        }
        ReadScope::Subtree { root_id } => {
            if !has(BuiltInTool::SubtreeRead) {
                return Err(Status::permission_denied(
                    "subtree_read capability required",
                ));
            }
            if root_id.is_empty() {
                return Err(Status::permission_denied(
                    "agent subtree read requires root_id",
                ));
            }
            if canonical_agent_mission(state, root_id) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission subtree read denied",
                ));
            }
            if is_direct_scope_role(role) && !is_self_or_direct_child(state, agent_id, root_id) {
                return Err(Status::permission_denied(
                    "subtree_read restricted to self or direct children",
                ));
            }
            Ok(())
        }
        ReadScope::Ancestors {
            agent_id: target_agent,
        } => {
            if !has(BuiltInTool::SubtreeRead) {
                return Err(Status::permission_denied(
                    "subtree_read capability required",
                ));
            }
            if target_agent.is_empty() {
                return Err(Status::permission_denied(
                    "agent ancestor read requires agent_id",
                ));
            }
            if canonical_agent_mission(state, target_agent) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission ancestor read denied",
                ));
            }
            if is_direct_scope_role(role) && !is_self_or_direct_child(state, agent_id, target_agent)
            {
                return Err(Status::permission_denied(
                    "ancestor read restricted to self or direct children",
                ));
            }
            Ok(())
        }
        ReadScope::Waves { parent_id, wave_id } => {
            if !has(BuiltInTool::WaveManage) && !has(BuiltInTool::SubtreeRead) {
                return Err(Status::permission_denied(
                    "wave_manage or subtree_read capability required",
                ));
            }
            if let Some(wid) = non_empty(wave_id.as_ref())
                && let Some(wave) = state.get::<v1::Wave>(wid)
            {
                wave_parent_in_scope(state, role, agent_id, mission_id, &wave.parent_id)?;
            }
            if let Some(pid) = non_empty(parent_id.as_ref()) {
                wave_parent_in_scope(state, role, agent_id, mission_id, pid)?;
            }
            Ok(())
        }
        ReadScope::Thread { thread_id } => {
            let Some(tid) = non_empty(thread_id.as_ref()) else {
                return Ok(());
            };
            if is_imported_thread(tid) {
                let visible = verified_import_scope(transcripts, tid).is_some_and(|scope| {
                    scope.scrubbed
                        && scope.mission_id.as_deref() == Some(mission_id)
                        && has(BuiltInTool::SubtreeRead)
                });
                return if visible {
                    Ok(())
                } else {
                    Err(Status::permission_denied(
                        "imported session thread is outside agent mission scope",
                    ))
                };
            }
            let self_thread = state
                .get::<v1::Agent>(agent_id)
                .map(|agent| agent.thread_id.as_str());
            if self_thread == Some(tid) {
                return Ok(());
            }
            let Some(owner) = canonical_thread_agent(state, tid) else {
                return Err(Status::permission_denied("unknown thread denied for agent"));
            };
            if canonical_agent_mission(state, owner) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission thread read denied",
                ));
            }
            if !has(BuiltInTool::SubtreeRead) {
                return Err(Status::permission_denied(
                    "cannot read another agent's thread",
                ));
            }
            if is_direct_scope_role(role) && !is_self_or_direct_child(state, agent_id, owner) {
                return Err(Status::permission_denied(
                    "thread read restricted to self or direct children",
                ));
            }
            Ok(())
        }
        ReadScope::AgentScoped { target_agent_id } => {
            let Some(tid) = non_empty(target_agent_id.as_ref()) else {
                return Ok(());
            };
            if tid == agent_id {
                return Ok(());
            }
            if canonical_agent_mission(state, tid) != Some(mission_id) {
                return Err(Status::permission_denied("cross-mission agent read denied"));
            }
            if !has(BuiltInTool::SubtreeRead) {
                return Err(Status::permission_denied(
                    "cannot read another agent's records",
                ));
            }
            if is_direct_scope_role(role) && !is_self_or_direct_child(state, agent_id, tid) {
                return Err(Status::permission_denied(
                    "agent read restricted to self or direct children",
                ));
            }
            Ok(())
        }
        ReadScope::Artifacts {
            artifact_id,
            mission_id: req_mission,
        } => {
            if non_empty(req_mission.as_ref()).is_some_and(|m| m != mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission artifact read denied",
                ));
            }
            if let Some(aid) = non_empty(artifact_id.as_ref()) {
                let base_id = aid.split('/').next().unwrap_or(aid);
                if let Some(artifact) = state
                    .get::<v1::Artifact>(aid)
                    .or_else(|| state.get::<v1::Artifact>(base_id))
                    && !artifact_readable_by_mission(
                        state,
                        transcripts,
                        mission_id,
                        agent_id,
                        artifact,
                    )
                {
                    return Err(Status::permission_denied(
                        "artifact outside agent mission scope",
                    ));
                }
            }
            Ok(())
        }
        ReadScope::PullRequests { pr_id } => {
            if !has(BuiltInTool::PrManage) {
                return Err(Status::permission_denied("pr_manage capability required"));
            }
            if let Some(pid) = non_empty(pr_id.as_ref())
                && let Some(pr) = state.get::<v1::PullRequest>(pid)
                && (pr.lane_id.is_empty()
                    || canonical_node_mission(state, &pr.lane_id) != Some(mission_id))
            {
                return Err(Status::permission_denied("cross-mission PR read denied"));
            }
            Ok(())
        }
        ReadScope::Leases { .. } => {
            if !has(BuiltInTool::LeaseManage) {
                return Err(Status::permission_denied(
                    "lease_manage capability required",
                ));
            }
            Ok(())
        }
        ReadScope::Watchers { watcher_id } => {
            if role != CanonicalRole::Watcher && !has(BuiltInTool::WatcherSet) {
                return Err(Status::permission_denied(
                    "watcher read restricted to root or watcher role",
                ));
            }
            if let Some(wid) = non_empty(watcher_id.as_ref())
                && let Some(watcher) = state.get::<v1::Watcher>(wid)
            {
                if role == CanonicalRole::Watcher && watcher.root_id != agent_id {
                    return Err(Status::permission_denied(
                        "watcher may only inspect its own watcher record",
                    ));
                }
                if canonical_agent_mission(state, &watcher.root_id) != Some(mission_id) {
                    return Err(Status::permission_denied(
                        "cross-mission watcher read denied",
                    ));
                }
            }
            Ok(())
        }
        ReadScope::Search {
            mission_id: req_mission,
        } => {
            if !has(BuiltInTool::SubtreeRead) && !has(BuiltInTool::PlanRead) {
                return Err(Status::permission_denied("search denied for agent role"));
            }
            if non_empty(req_mission.as_ref()).is_some_and(|m| m != mission_id) {
                return Err(Status::permission_denied("cross-mission search denied"));
            }
            Ok(())
        }
        ReadScope::Scope {
            mission_id: req_mission,
            agent_id: lead,
        } => {
            let readable = matches!(
                role,
                CanonicalRole::Root
                    | CanonicalRole::SubCoordinator
                    | CanonicalRole::Lead
                    | CanonicalRole::Reviewer
                    | CanonicalRole::SpecReviewer
            );
            if !readable {
                return Err(Status::permission_denied(
                    "scope_manage denied for agent role",
                ));
            }
            if !has(BuiltInTool::PlanRead) {
                return Err(Status::permission_denied("plan_read capability required"));
            }
            if non_empty(req_mission.as_ref()).is_some_and(|m| m != mission_id)
                || non_empty(lead.as_ref())
                    .is_some_and(|lead| canonical_agent_mission(state, lead) != Some(mission_id))
            {
                return Err(Status::permission_denied("cross-mission scope read denied"));
            }
            let own_line = |lead: &str| {
                is_same_or_descendant(state, agent_id, lead)
                    || is_same_or_descendant(state, lead, agent_id)
            };
            if role != CanonicalRole::Root
                && non_empty(lead.as_ref()).is_some_and(|lead| !own_line(lead))
            {
                return Err(Status::permission_denied(
                    "scope read restricted to own ancestry line",
                ));
            }
            Ok(())
        }
        ReadScope::Docs {
            mission_id: req_mission,
            project_id,
        } => {
            if role == CanonicalRole::Watcher {
                return Err(Status::permission_denied("docs denied for agent role"));
            }
            if non_empty(req_mission.as_ref()).is_some_and(|m| m != mission_id) {
                return Err(Status::permission_denied("cross-mission docs read denied"));
            }
            require_own_docs_project(state, mission_id, non_empty(project_id.as_ref()))
        }
        ReadScope::ScheduledTasks {
            project_id,
            scheduled_task_id,
        } => {
            require_schedule_manager(role)?;
            let own = require_schedule_own_project(state, mission_id)?;
            if trimmed_non_empty(project_id.as_ref()).is_some_and(|p| p != own) {
                return Err(Status::permission_denied(
                    "cross-project scheduled task read denied",
                ));
            }
            if let Some(id) = trimmed_non_empty(scheduled_task_id.as_ref())
                && let Some(task) = state.get::<v1::ScheduledTask>(id)
                && task.project_id != own
            {
                return Err(Status::permission_denied(
                    "cross-project scheduled task read denied",
                ));
            }
            Ok(())
        }
    }
}

/// Agents read and write only the docs of their own mission's project; a missing project fails closed.
pub(super) fn require_own_docs_project(
    state: &DaemonState,
    mission_id: &str,
    requested: Option<&str>,
) -> Result<(), Status> {
    let own = mission_project(state, mission_id);
    match (requested, own) {
        (Some(requested), Some(own)) if requested == own => Ok(()),
        (None, _) => Err(Status::permission_denied("docs project is required")),
        _ => Err(Status::permission_denied(
            "cross-project docs access denied",
        )),
    }
}
