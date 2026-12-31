//! Commands on the agent tree: spawn, waves, control, stops and watchers.

use akort_proto::v1;
use tonic::Status;

use super::{AgentCall, misrouted};
use crate::authz::actions::CommandAction;
use crate::authz::resolve::{authorize_agent_artifact_ref, resolve_canonical_watcher};
use crate::authz::roles::{BuiltInTool, CanonicalRole};
use crate::authz::scope::{
    canonical_agent_mission, canonical_thread_agent, is_direct_child, is_direct_scope_role,
    is_same_or_descendant, non_empty, spawn_children, spawn_placement_allowed,
};

pub(super) fn authorize(
    call: &AgentCall<'_>,
    has: &dyn Fn(BuiltInTool) -> bool,
) -> Result<(), Status> {
    let AgentCall {
        sql,
        state,
        role,
        agent_id,
        mission_id,
        actor_principal,
        action,
        target,
        ..
    } = *call;
    match action {
        CommandAction::Spawn {
            parent_id,
            child_role_key,
            wave_id,
            action,
            task_ref,
        } => {
            if !has(BuiltInTool::Delegate) {
                return Err(Status::permission_denied("delegate capability required"));
            }
            if let Some(task) = task_ref {
                authorize_agent_artifact_ref(
                    sql,
                    state,
                    mission_id,
                    agent_id,
                    actor_principal,
                    target,
                    task,
                )?;
            }
            let action = action
                .and_then(|raw| v1::SpawnAction::try_from(raw).ok())
                .ok_or_else(|| Status::permission_denied("spawn requires a typed SpawnAction"))?;
            let custom = action == v1::SpawnAction::DelegateCustom;
            if custom {
                if !matches!(
                    role,
                    CanonicalRole::Root | CanonicalRole::SubCoordinator | CanonicalRole::Lead
                ) {
                    return Err(Status::permission_denied(
                        "only root, sub_coordinator and lead may delegate custom roles",
                    ));
                }
                if CanonicalRole::parse(child_role_key).is_some() {
                    return Err(Status::invalid_argument(
                        "delegate_custom requires a configured non-canonical role key",
                    ));
                }
            } else if !spawn_children(role, action).contains(&child_role_key.as_str()) {
                return Err(Status::permission_denied(format!(
                    "{} may not spawn {child_role_key} via {}",
                    role.as_str(),
                    action.as_str_name()
                )));
            }
            if canonical_agent_mission(state, parent_id) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "spawn parent must belong to caller mission",
                ));
            }
            if let Some(wid) = non_empty(wave_id.as_ref())
                && let Some(wave) = state.get::<v1::Wave>(wid)
            {
                if canonical_agent_mission(state, &wave.parent_id) != Some(mission_id) {
                    return Err(Status::permission_denied("cross-mission wave spawn denied"));
                }
                if role.is_subtree_coordinator()
                    && !is_same_or_descendant(state, agent_id, &wave.parent_id)
                {
                    return Err(Status::permission_denied(
                        "lead may only spawn into waves inside its own subtree",
                    ));
                }
            }
            if !is_same_or_descendant(state, agent_id, parent_id) {
                return Err(Status::permission_denied(
                    "spawn parent must be inside the caller's subtree",
                ));
            }
            let child_key = if custom {
                None
            } else {
                CanonicalRole::parse(child_role_key).ok_or_else(|| {
                    Status::permission_denied("spawn requires a canonical child role")
                })?;
                Some(child_role_key.as_str())
            };
            if !spawn_placement_allowed(state, parent_id, child_key) {
                return Err(Status::permission_denied(format!(
                    "{child_role_key} may not nest under {parent_id}: zero-nesting rule"
                )));
            }
            match role {
                CanonicalRole::Root | CanonicalRole::Lead | CanonicalRole::SubCoordinator => {}
                CanonicalRole::Implementer | CanonicalRole::HighReasoningImplementer => {
                    if parent_id != agent_id {
                        return Err(Status::permission_denied(
                            "implementers may only offload tests to their own tester child",
                        ));
                    }
                }
                CanonicalRole::Fanout => {
                    if parent_id != agent_id {
                        return Err(Status::permission_denied(
                            "fanout may only spawn direct children",
                        ));
                    }
                    let Some(wid) = non_empty(wave_id.as_ref()) else {
                        return Err(Status::permission_denied(
                            "fanout spawn must target its own wave",
                        ));
                    };
                    if let Some(wave) = state.get::<v1::Wave>(wid)
                        && wave.parent_id != agent_id
                    {
                        return Err(Status::permission_denied(
                            "fanout may only spawn into its own wave",
                        ));
                    }
                }
                _ => return Err(Status::permission_denied("delegate capability required")),
            }
            Ok(())
        }
        CommandAction::OpenWave { parent_id } => {
            if !has(BuiltInTool::WaveManage) {
                return Err(Status::permission_denied("wave_manage capability required"));
            }
            if canonical_agent_mission(state, parent_id) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "wave parent must belong to caller mission",
                ));
            }
            if role == CanonicalRole::Fanout && parent_id != agent_id {
                return Err(Status::permission_denied(
                    "fanout may only open its own wave",
                ));
            }
            if role.is_subtree_coordinator() && !is_same_or_descendant(state, agent_id, parent_id) {
                return Err(Status::permission_denied(
                    "lead may only open waves inside its own subtree",
                ));
            }
            Ok(())
        }
        CommandAction::SealWave { wave_id } => {
            if !has(BuiltInTool::WaveManage) {
                return Err(Status::permission_denied("wave_manage capability required"));
            }
            let Some(wave) = state.get::<v1::Wave>(wave_id) else {
                return Err(Status::permission_denied("wave not found"));
            };
            if canonical_agent_mission(state, &wave.parent_id) != Some(mission_id) {
                return Err(Status::permission_denied("cross-mission seal_wave denied"));
            }
            if role == CanonicalRole::Fanout && wave.parent_id != agent_id {
                return Err(Status::permission_denied(
                    "fanout may only seal its own wave",
                ));
            }
            if role.is_subtree_coordinator()
                && !is_same_or_descendant(state, agent_id, &wave.parent_id)
            {
                return Err(Status::permission_denied(
                    "lead may only seal waves inside its own subtree",
                ));
            }
            Ok(())
        }
        CommandAction::AgentControl {
            queue_item_id,
            allow_thread_fallback,
        } => {
            if !has(BuiltInTool::AgentControl) {
                return Err(Status::permission_denied(
                    "agent_control capability required",
                ));
            }
            let target_agent = if let Some(item_id) = non_empty(queue_item_id.as_ref()) {
                let item = state
                    .get::<v1::QueueItem>(item_id)
                    .ok_or_else(|| Status::permission_denied("queue item not found"))?;
                if non_empty(target.entity_id.as_ref()).is_some_and(|eid| eid != item_id) {
                    return Err(Status::permission_denied("queue item target mismatch"));
                }
                if non_empty(target.thread_id.as_ref()).is_some_and(|tid| tid != item.thread_id) {
                    return Err(Status::permission_denied("queue item thread mismatch"));
                }
                canonical_thread_agent(state, &item.thread_id).ok_or_else(|| {
                    Status::permission_denied(
                        "agent_control requires a canonical target agent in caller mission",
                    )
                })?
            } else if *allow_thread_fallback {
                if let Some(eid) = non_empty(target.entity_id.as_ref()) {
                    let agent = state.get::<v1::Agent>(eid).ok_or_else(|| {
                        Status::permission_denied("agent_control target agent not found")
                    })?;
                    if non_empty(target.thread_id.as_ref())
                        .is_some_and(|tid| tid != agent.thread_id)
                    {
                        return Err(Status::permission_denied(
                            "agent_control entity_id and thread_id mismatch",
                        ));
                    }
                    eid
                } else {
                    non_empty(target.thread_id.as_ref())
                        .and_then(|tid| canonical_thread_agent(state, tid))
                        .ok_or_else(|| {
                            Status::permission_denied(
                                "agent_control requires a canonical target agent in caller mission",
                            )
                        })?
                }
            } else {
                let eid = non_empty(target.entity_id.as_ref()).ok_or_else(|| {
                    Status::permission_denied("agent_control requires target entity_id")
                })?;
                let agent = state.get::<v1::Agent>(eid).ok_or_else(|| {
                    Status::permission_denied("agent_control target agent not found")
                })?;
                if non_empty(target.thread_id.as_ref()).is_some_and(|tid| tid != agent.thread_id) {
                    return Err(Status::permission_denied(
                        "agent_control entity_id and thread_id mismatch",
                    ));
                }
                eid
            };
            if canonical_agent_mission(state, target_agent) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission agent_control denied",
                ));
            }
            if is_direct_scope_role(role) && !is_direct_child(state, agent_id, target_agent) {
                return Err(Status::permission_denied(
                    "agent_control restricted to direct children",
                ));
            }
            Ok(())
        }
        CommandAction::StopSubtree { scope_ref } => {
            if !has(BuiltInTool::AgentControl) {
                return Err(Status::permission_denied(
                    "agent_control capability required",
                ));
            }
            let Some(scope) = scope_ref.as_ref().filter(|r| !r.id.is_empty()) else {
                return Err(Status::permission_denied(
                    "stop_subtree requires a canonical scope_ref",
                ));
            };
            if !scope.kind.is_empty() && !matches!(scope.kind.as_str(), "agent" | "agents") {
                return Err(Status::permission_denied(
                    "stop_subtree scope_ref must reference an agent",
                ));
            }
            if !scope.environment_id.is_empty() && scope.environment_id != target.environment_id {
                return Err(Status::permission_denied(
                    "stop_subtree scope_ref environment mismatch",
                ));
            }
            let Some(scope_agent) = state.get::<v1::Agent>(&scope.id) else {
                return Err(Status::permission_denied(
                    "stop_subtree scope_ref agent not found",
                ));
            };
            if non_empty(target.entity_id.as_ref()).is_some_and(|eid| eid != scope.id) {
                return Err(Status::permission_denied(
                    "stop_subtree target entity_id does not match scope_ref",
                ));
            }
            if non_empty(target.thread_id.as_ref()).is_some_and(|tid| tid != scope_agent.thread_id)
            {
                return Err(Status::permission_denied(
                    "stop_subtree target thread_id does not match scope_ref",
                ));
            }
            if canonical_agent_mission(state, &scope.id) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission stop_subtree denied",
                ));
            }
            if is_direct_scope_role(role) && !is_direct_child(state, agent_id, &scope.id) {
                return Err(Status::permission_denied(
                    "stop_subtree restricted to direct children",
                ));
            }
            for (member_id, _) in akort_daemon_kernel::ledger::descendants(state, &scope.id) {
                if canonical_agent_mission(state, &member_id) != Some(mission_id) {
                    return Err(Status::permission_denied(
                        "stop_subtree includes agent outside caller mission",
                    ));
                }
            }
            Ok(())
        }
        CommandAction::StopAll { scope_ref } => {
            if role != CanonicalRole::Root || !has(BuiltInTool::AgentControl) {
                return Err(Status::permission_denied(
                    "tree-wide stop/pause/resume requires root or owner",
                ));
            }
            let Some(scope) = scope_ref.as_ref().filter(|r| !r.id.is_empty()) else {
                return Err(Status::permission_denied(
                    "stop_all requires a canonical mission scope_ref",
                ));
            };
            if !matches!(scope.kind.as_str(), "mission" | "missions") {
                return Err(Status::permission_denied(
                    "stop_all scope_ref must target a mission",
                ));
            }
            if !scope.environment_id.is_empty() && scope.environment_id != target.environment_id {
                return Err(Status::permission_denied(
                    "stop_all scope_ref environment mismatch",
                ));
            }
            if scope.id != mission_id || state.get::<v1::Mission>(&scope.id).is_none() {
                return Err(Status::permission_denied("cross-mission stop_all denied"));
            }
            if non_empty(target.mission_id.as_ref()).is_some_and(|mid| mid != scope.id) {
                return Err(Status::permission_denied(
                    "stop_all target mission_id does not match scope_ref",
                ));
            }
            if non_empty(target.entity_id.as_ref()).is_some_and(|eid| eid != scope.id) {
                return Err(Status::permission_denied(
                    "stop_all target entity_id does not match scope_ref",
                ));
            }
            Ok(())
        }
        CommandAction::RootTreeControl => {
            if role != CanonicalRole::Root || !has(BuiltInTool::AgentControl) {
                return Err(Status::permission_denied(
                    "tree-wide stop/pause/resume requires root or owner",
                ));
            }
            if non_empty(target.mission_id.as_ref()) != Some(mission_id)
                || state.get::<v1::Mission>(mission_id).is_none()
            {
                return Err(Status::permission_denied(
                    "tree-wide pause/resume requires caller mission target",
                ));
            }
            Ok(())
        }
        CommandAction::SetWatcher { rule_ref, action } => {
            if role != CanonicalRole::Root || !has(BuiltInTool::WatcherSet) {
                return Err(Status::permission_denied(
                    "set_watcher requires root or owner",
                ));
            }
            let allow_removed = *action == Some(v1::WatcherAction::Remove as i32);
            let (_wid, watcher_mission) =
                resolve_canonical_watcher(state, target, rule_ref.as_ref(), allow_removed)?;
            if watcher_mission != Some(mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission watcher mutation denied",
                ));
            }
            Ok(())
        }
        CommandAction::NotifyWatcherParent { watcher_id } => {
            if !has(BuiltInTool::WatcherNotify) {
                return Err(Status::permission_denied(
                    "watcher_notify capability required",
                ));
            }
            let Some(watcher) = state.get::<v1::Watcher>(watcher_id) else {
                // A removed watcher's own late notify reaches decide, which answers STALE_TURN.
                return match state.internal.removed_watcher_targets.get(watcher_id) {
                    Some(tomb) if tomb.root_id == agent_id && tomb.mission_id == mission_id => {
                        Ok(())
                    }
                    _ => Err(Status::permission_denied("watcher not found")),
                };
            };
            if watcher.root_id != agent_id
                || canonical_agent_mission(state, &watcher.root_id) != Some(mission_id)
            {
                return Err(Status::permission_denied(
                    "watcher may only notify for its own watcher record",
                ));
            }
            Ok(())
        }
        _ => Err(misrouted()),
    }
}
