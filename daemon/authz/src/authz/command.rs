use std::collections::BTreeSet;

use akort_daemon_kernel::identity::Actor;
use akort_proto::v1;
use prost::Message;
use rusqlite::{OptionalExtension, params};
use tonic::Status;

use super::actions::CommandAction;
use super::fences::verify_agent_state_fences;
use super::read::{BRIDGE_LIMITED, require_own_docs_project};
use super::resolve::{
    authorize_agent_artifact_ref, read_sealed_for_authz, require_live_node_in_mission,
    resolve_canonical_watcher, resolve_pr_for_thread,
};
use super::roles::{
    BuiltInTool, CanonicalRole, agent_allowlist, capability_allowed, effective_role_class,
};
use super::schedule::{
    authorize_agent_schedule_target, ensure_agent_schedule_binding, holder_authorized_for_agent,
    require_schedule_manager, require_schedule_own_project,
};
use super::scope::{
    canonical_agent_mission, canonical_node_mission, canonical_thread_agent, check_review_binding,
    is_direct_child, is_direct_scope_role, is_same_or_descendant, node_in_subtree, non_empty,
    spawn_children, spawn_placement_allowed, trimmed_non_empty,
};
use super::visibility::own_unlink_pr_receipt;
use crate::identity::ActorKind;
use crate::selection::{MAX_COMPACT_SELECTION, decode_run_selection_bytes};
use crate::staging::STAGED_BATCH_KIND;
use crate::state::DaemonState;

/// Exact incoming command identity for replay-aware pre-replay authorization checks.
#[derive(Debug, Clone, Copy)]
pub struct ReplayContext<'a> {
    pub method: &'a str,
    pub client_request_id: &'a str,
    pub request_bytes: &'a [u8],
}

/// Authorizes without a `ReplayContext`, so replay-only exceptions (post-unlink PR retry) are denied.
pub fn authorize_command_with_sql(
    sql: Option<&rusqlite::Connection>,
    state: &DaemonState,
    actor: &Actor,
    action: &CommandAction,
    target: &v1::Target,
) -> Result<(), Status> {
    authorize_command_with_replay(sql, state, actor, action, target, None)
}

pub fn authorize_command_with_replay(
    sql: Option<&rusqlite::Connection>,
    state: &DaemonState,
    actor: &Actor,
    action: &CommandAction,
    target: &v1::Target,
    replay: Option<ReplayContext<'_>>,
) -> Result<(), Status> {
    match &actor.kind {
        ActorKind::Owner => Ok(()),
        ActorKind::Device => match action {
            CommandAction::OwnerOnly(method) => Err(Status::permission_denied(format!(
                "paired device is not authorized for owner-only command {method}"
            ))),
            CommandAction::DeclareResource => Err(Status::permission_denied(
                "paired device is not authorized for owner-only command DeclareResourceRequest",
            )),
            CommandAction::ReviewDelta => Err(Status::permission_denied(
                "review_delta requires root or owner",
            )),
            // review_submit's binding and round-budget exemption is the Owner's alone; decide relies on this deny.
            CommandAction::ReviewSubmit { .. } => Err(Status::permission_denied(
                "review_submit requires a bound reviewer or the owner",
            )),
            CommandAction::UpdateScope { criteria } => crate::waiver::deny_waiver(
                sql,
                target,
                criteria,
                "paired device may not waive scope criteria",
            ),
            CommandAction::UpdateStage { waive: true, .. } => Err(Status::permission_denied(
                "paired device may not waive stage checks",
            )),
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
            // Without a ledger only canonical keys resolve; custom keys fail closed.
            let resolved = sql.map_or_else(
                || CanonicalRole::parse(role_key),
                |conn| effective_role_class(conn, role_key),
            );
            let role = verify_agent_state_fences(
                state,
                agent_id,
                role_key,
                resolved,
                mission_id,
                *owner_epoch,
                *pin_generation,
            )?;
            if non_empty(target.mission_id.as_ref()).is_some_and(|m| m != mission_id) {
                return Err(Status::permission_denied("cross-mission mutation denied"));
            }
            if target.owner_epoch != 0 && target.owner_epoch != *owner_epoch {
                return Err(Status::permission_denied(
                    "target owner_epoch does not match agent token",
                ));
            }
            authorize_agent_command(
                sql,
                state,
                role,
                agent_id,
                mission_id,
                &actor.principal,
                &actor.device,
                action,
                target,
                replay,
            )
        }
        ActorKind::Bridge { .. } => match action {
            CommandAction::BrowserBinding(_) => Ok(()),
            _ => Err(Status::permission_denied(BRIDGE_LIMITED)),
        },
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn authorize_agent_command(
    sql: Option<&rusqlite::Connection>,
    state: &DaemonState,
    role: CanonicalRole,
    agent_id: &str,
    mission_id: &str,
    actor_principal: &str,
    actor_device: &str,
    action: &CommandAction,
    target: &v1::Target,
    replay: Option<ReplayContext<'_>>,
) -> Result<(), Status> {
    let allow = agent_allowlist(sql, state, agent_id);
    let has = |cap| capability_allowed(role, allow.as_deref(), cap);
    match action {
        CommandAction::StageBatch => {
            if let Some(nid) = non_empty(target.node_id.as_ref()) {
                require_live_node_in_mission(state, mission_id, nid)?;
            }
            if let Some(tid) = non_empty(target.thread_id.as_ref()) {
                let Some(owner) = canonical_thread_agent(state, tid) else {
                    return Err(Status::permission_denied(
                        "unknown thread target denied for staged batch",
                    ));
                };
                if canonical_agent_mission(state, owner) != Some(mission_id) {
                    return Err(Status::permission_denied(
                        "cross-mission staged batch target denied",
                    ));
                }
            }
            if let Some(eid) = non_empty(target.entity_id.as_ref()) {
                if state.get::<v1::Agent>(eid).is_some()
                    && canonical_agent_mission(state, eid) != Some(mission_id)
                {
                    return Err(Status::permission_denied(
                        "cross-mission staged batch entity denied",
                    ));
                }
                if state.get::<v1::PlanNode>(eid).is_some()
                    && canonical_node_mission(state, eid) != Some(mission_id)
                {
                    return Err(Status::permission_denied(
                        "cross-mission staged batch node entity denied",
                    ));
                }
                if let Some(pr) = state.get::<v1::PullRequest>(eid)
                    && (pr.lane_id.is_empty()
                        || canonical_node_mission(state, &pr.lane_id) != Some(mission_id))
                {
                    return Err(Status::permission_denied(
                        "cross-mission staged batch PR entity denied",
                    ));
                }
                if let Some(finding) = state.get::<v1::Finding>(eid)
                    && canonical_node_mission(state, &finding.lane_id) != Some(mission_id)
                {
                    return Err(Status::permission_denied(
                        "cross-mission staged batch finding entity denied",
                    ));
                }
                if let Some(watcher) = state.get::<v1::Watcher>(eid)
                    && canonical_agent_mission(state, &watcher.root_id) != Some(mission_id)
                {
                    return Err(Status::permission_denied(
                        "cross-mission staged batch watcher entity denied",
                    ));
                }
                if let Some(item) = state.get::<v1::QueueItem>(eid)
                    && canonical_thread_agent(state, &item.thread_id)
                        .and_then(|owner| canonical_agent_mission(state, owner))
                        != Some(mission_id)
                {
                    return Err(Status::permission_denied(
                        "cross-mission staged batch queue entity denied",
                    ));
                }
            }
            Ok(())
        }
        CommandAction::UpdateStage {
            check_id,
            waive,
            evidence_ref,
        } => {
            if !has(BuiltInTool::StageUpdate) {
                return Err(Status::permission_denied(
                    "stage_update capability required",
                ));
            }
            if *waive && role != CanonicalRole::Root && !role.is_subtree_coordinator() {
                return Err(Status::permission_denied(
                    "only root, a coordinator or the owner may waive stage checks",
                ));
            }
            let Some(check) = state.get::<v1::StageCheck>(check_id) else {
                return Err(Status::permission_denied("stage check not found"));
            };
            let Some(stage) = state.get::<v1::Stage>(&check.stage_id) else {
                return Err(Status::permission_denied("stage not found"));
            };
            let Some(owner_ref) = stage.owner.as_ref() else {
                return Err(Status::permission_denied("stage has no verified owner"));
            };
            match owner_ref.kind.as_str() {
                "agents" => {
                    if canonical_agent_mission(state, &owner_ref.id) != Some(mission_id) {
                        return Err(Status::permission_denied(
                            "cross-mission stage update denied",
                        ));
                    }
                    if role != CanonicalRole::Root
                        && !is_same_or_descendant(state, agent_id, &owner_ref.id)
                    {
                        return Err(Status::permission_denied("stage belongs to another agent"));
                    }
                }
                "plan_nodes" => {
                    require_live_node_in_mission(state, mission_id, &owner_ref.id)?;
                    if !matches!(role, CanonicalRole::Root)
                        && !node_in_subtree(state, agent_id, &owner_ref.id)
                    {
                        return Err(Status::permission_denied("stage belongs to another lane"));
                    }
                }
                "missions" if owner_ref.id == mission_id => {}
                "missions" => {
                    return Err(Status::permission_denied(
                        "cross-mission stage update denied",
                    ));
                }
                _ => {
                    return Err(Status::permission_denied(
                        "unsupported stage owner scope for agent",
                    ));
                }
            }
            if let Some(evidence) = evidence_ref.as_ref() {
                authorize_agent_artifact_ref(
                    sql,
                    state,
                    mission_id,
                    agent_id,
                    actor_principal,
                    target,
                    evidence,
                )?;
            }
            Ok(())
        }
        CommandAction::UpdateTodo { todo_id } => {
            if !has(BuiltInTool::TodoUpdate) {
                return Err(Status::permission_denied("todo_update capability required"));
            }
            let Some(todo) = state.get::<v1::Todo>(todo_id) else {
                return Err(Status::permission_denied("todo not found"));
            };
            if let Some(eid) = non_empty(target.entity_id.as_ref())
                && eid != todo_id
                && eid != todo.agent_id
            {
                return Err(Status::permission_denied("todo target mismatch"));
            }
            if canonical_agent_mission(state, &todo.agent_id) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission todo update denied",
                ));
            }
            match role {
                CanonicalRole::Root => {}
                CanonicalRole::Lead | CanonicalRole::SubCoordinator => {
                    if !is_same_or_descendant(state, agent_id, &todo.agent_id) {
                        return Err(Status::permission_denied(
                            "lead todo_update restricted to own subtree",
                        ));
                    }
                }
                _ => {
                    if todo.agent_id != agent_id {
                        return Err(Status::permission_denied(
                            "worker may only update its own todos",
                        ));
                    }
                }
            }
            Ok(())
        }
        CommandAction::AskParent { context_ref } => {
            if !has(BuiltInTool::AskParent) {
                return Err(Status::permission_denied("ask_parent capability required"));
            }
            if non_empty(target.entity_id.as_ref()).is_some_and(|eid| eid != agent_id) {
                return Err(Status::permission_denied(
                    "ask_parent may only originate from the calling agent",
                ));
            }
            if let Some(context) = context_ref.as_ref() {
                authorize_agent_artifact_ref(
                    sql,
                    state,
                    mission_id,
                    agent_id,
                    actor_principal,
                    target,
                    context,
                )?;
            }
            Ok(())
        }
        CommandAction::AnswerRequest { request_id } => {
            let Some(request) = state.get::<v1::OwnerRequest>(request_id) else {
                return Err(Status::permission_denied("request not found"));
            };
            let addressed = request
                .route_ref
                .as_ref()
                .is_some_and(|route| route.kind == "agents" && route.id == agent_id);
            if !addressed || canonical_agent_mission(state, &request.source_id) != Some(mission_id)
            {
                return Err(Status::permission_denied(
                    "request is not addressed to this agent",
                ));
            }
            Ok(())
        }
        CommandAction::Escalate => {
            if !has(BuiltInTool::Escalate) {
                return Err(Status::permission_denied("escalate capability required"));
            }
            if let Some(eid) = non_empty(target.entity_id.as_ref())
                && state.get::<v1::Agent>(eid).is_some()
            {
                if canonical_agent_mission(state, eid) != Some(mission_id) {
                    return Err(Status::permission_denied("cross-mission escalate denied"));
                }
                if role == CanonicalRole::Watcher && eid != agent_id {
                    return Err(Status::permission_denied(
                        "watcher may only escalate on its own behalf",
                    ));
                }
                if role.is_subtree_coordinator() && !is_same_or_descendant(state, agent_id, eid) {
                    return Err(Status::permission_denied(
                        "lead escalate restricted to own subtree",
                    ));
                }
            }
            Ok(())
        }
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
        CommandAction::PlanEdit { patch_ref } => {
            if !has(BuiltInTool::PlanEdit) {
                return Err(Status::permission_denied("plan_edit capability required"));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "plan_edit requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)?;
            if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, nid) {
                return Err(Status::permission_denied(
                    "lead plan_edit restricted to own subtree",
                ));
            }
            if let Some(patch) = patch_ref
                && patch.kind == "owner"
                && !patch.id.is_empty()
            {
                if canonical_agent_mission(state, &patch.id) != Some(mission_id) {
                    return Err(Status::permission_denied(
                        "plan_edit owner patch outside caller mission",
                    ));
                }
                if role.is_subtree_coordinator()
                    && !is_same_or_descendant(state, agent_id, &patch.id)
                {
                    return Err(Status::permission_denied(
                        "lead plan_edit owner patch restricted to own subtree",
                    ));
                }
            }
            Ok(())
        }
        CommandAction::RunReady { selection_ref } => {
            if !has(BuiltInTool::PlanEdit) {
                return Err(Status::permission_denied("plan_edit capability required"));
            }
            if non_empty(target.mission_id.as_ref()) != Some(mission_id)
                || state.get::<v1::Mission>(mission_id).is_none()
            {
                return Err(Status::permission_denied(
                    "run_ready requires caller mission target",
                ));
            }
            match selection_ref {
                None => {
                    if role != CanonicalRole::Root {
                        return Err(Status::permission_denied(
                            "non-root run_ready requires an explicit selection_ref within own subtree",
                        ));
                    }
                    Ok(())
                }
                Some(sel) => {
                    let selected_ids: BTreeSet<String> = if sel.kind == STAGED_BATCH_KIND {
                        let sql = sql.ok_or_else(|| {
                            Status::permission_denied(
                                "staged run_ready authorization requires ledger transaction",
                            )
                        })?;
                        let bytes = read_sealed_for_authz(
                            sql,
                            state,
                            actor_principal,
                            sel,
                            v1::StagePurpose::RunSelection,
                            target,
                        )?;
                        let rows = decode_run_selection_bytes(&bytes).map_err(|_| {
                            Status::permission_denied("invalid staged run_ready selection")
                        })?;
                        rows.into_iter().map(|row| row.node_id).collect()
                    } else if !sel.id.is_empty() {
                        if !sel.environment_id.is_empty()
                            && sel.environment_id != target.environment_id
                        {
                            return Err(Status::permission_denied(
                                "run_ready selection_ref environment mismatch",
                            ));
                        }
                        BTreeSet::from([sel.id.clone()])
                    } else {
                        return Err(Status::permission_denied("empty run_ready selection_ref"));
                    };
                    if selected_ids.is_empty() {
                        return Err(Status::permission_denied("empty run_ready selection"));
                    }
                    for nid in &selected_ids {
                        require_live_node_in_mission(state, mission_id, nid)?;
                        if role != CanonicalRole::Root && !node_in_subtree(state, agent_id, nid) {
                            return Err(Status::permission_denied(
                                "lead run_ready restricted to own subtree",
                            ));
                        }
                    }
                    Ok(())
                }
            }
        }
        CommandAction::ReviewDelta => {
            if role != CanonicalRole::Root || !has(BuiltInTool::PlanEdit) {
                return Err(Status::permission_denied(
                    "review_delta requires root or owner",
                ));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "review_delta requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)
        }
        CommandAction::PlanCompact {
            selection,
            selection_ref,
        } => {
            if !has(BuiltInTool::PlanCompact) {
                return Err(Status::permission_denied(
                    "plan_compact requires root or owner",
                ));
            }
            let preconditions = match (selection.is_empty(), selection_ref.as_ref()) {
                (false, None) if selection.len() <= MAX_COMPACT_SELECTION => selection.clone(),
                (true, Some(sel_ref)) => {
                    let sql = sql.ok_or_else(|| {
                        Status::permission_denied(
                            "staged plan_compact authorization requires ledger transaction",
                        )
                    })?;
                    let bytes = read_sealed_for_authz(
                        sql,
                        state,
                        actor_principal,
                        sel_ref,
                        v1::StagePurpose::PlanCompactSelection,
                        target,
                    )?;
                    let mut slice = bytes.as_slice();
                    let mut rows = Vec::new();
                    while !slice.is_empty() {
                        rows.push(
                            v1::NodeRevisionPrecondition::decode_length_delimited(&mut slice)
                                .map_err(|_| {
                                    Status::permission_denied("invalid staged compact selection")
                                })?,
                        );
                    }
                    rows
                }
                _ => {
                    return Err(Status::permission_denied(
                        "plan_compact requires inline selection or staged selection_ref",
                    ));
                }
            };
            if preconditions.is_empty() {
                return Err(Status::permission_denied("empty plan_compact selection"));
            }
            for item in &preconditions {
                if item.node_id.is_empty() {
                    return Err(Status::permission_denied(
                        "plan_compact selection contains empty node_id",
                    ));
                }
                if state.get::<v1::PlanNode>(&item.node_id).is_some() {
                    require_live_node_in_mission(state, mission_id, &item.node_id)?;
                    if role != CanonicalRole::Root
                        && !node_in_subtree(state, agent_id, &item.node_id)
                    {
                        return Err(Status::permission_denied(
                            "plan_compact restricted to own subtree",
                        ));
                    }
                } else {
                    // Own-mission archived nodes remain authorized so idempotent retries can replay.
                    let archived_in_mission = sql
                        .and_then(|conn| {
                            conn.query_row(
                                "SELECT 1 FROM archived_plan_nodes WHERE mission_id = ?1 AND node_id = ?2 LIMIT 1",
                                params![mission_id, item.node_id],
                                |_| Ok(()),
                            )
                            .optional()
                            .ok()
                        })
                        .flatten()
                        .is_some();
                    if role != CanonicalRole::Root || !archived_in_mission {
                        return Err(Status::permission_denied(
                            "plan_compact selection contains node outside caller mission",
                        ));
                    }
                }
            }
            Ok(())
        }
        CommandAction::GrantFiles => {
            if !has(BuiltInTool::FileGrant) {
                return Err(Status::permission_denied("file_grant capability required"));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "file_grant requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)?;
            if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, nid) {
                return Err(Status::permission_denied(
                    "lead file_grant restricted to own subtree",
                ));
            }
            Ok(())
        }
        CommandAction::ReleaseFiles { grant_id } => {
            if !has(BuiltInTool::FileGrant) {
                return Err(Status::permission_denied("file_grant capability required"));
            }
            let Some(gid) = non_empty(grant_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "release_files requires grant_ref",
                ));
            };
            for lock in state.tables.file_locks.values() {
                if lock.grant_ref.as_ref().is_some_and(|g| g.id == gid) {
                    if non_empty(target.node_id.as_ref())
                        .is_some_and(|nid| nid != lock.holder_lane_id)
                    {
                        return Err(Status::permission_denied(
                            "release_files target node_id mismatch",
                        ));
                    }
                    require_live_node_in_mission(state, mission_id, &lock.holder_lane_id)?;
                    if role.is_subtree_coordinator()
                        && !node_in_subtree(state, agent_id, &lock.holder_lane_id)
                    {
                        return Err(Status::permission_denied(
                            "lead release_files restricted to own subtree",
                        ));
                    }
                }
            }
            Ok(())
        }
        CommandAction::PublishContract { signature_ref } => {
            if !has(BuiltInTool::ContractPublish) {
                return Err(Status::permission_denied(
                    "contract_publish capability required",
                ));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "contract_publish requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)?;
            match role {
                CanonicalRole::Root => {}
                CanonicalRole::Lead | CanonicalRole::SubCoordinator => {
                    if !node_in_subtree(state, agent_id, nid) {
                        return Err(Status::permission_denied(
                            "lead contract_publish restricted to own subtree",
                        ));
                    }
                }
                CanonicalRole::HighReasoningImplementer => {
                    let Some(node) = state.get::<v1::PlanNode>(nid) else {
                        return Err(Status::permission_denied(
                            "high_reasoning_implementer requires an existing assigned seam node",
                        ));
                    };
                    if node.owner != agent_id || node.kind != Some(v1::PlanNodeKind::Seam as i32) {
                        return Err(Status::permission_denied(
                            "high_reasoning_implementer may only publish contracts on its own assigned seam node",
                        ));
                    }
                }
                _ => {
                    return Err(Status::permission_denied(
                        "contract_publish capability required",
                    ));
                }
            }
            if let Some(signature) = signature_ref.as_ref() {
                authorize_agent_artifact_ref(
                    sql,
                    state,
                    mission_id,
                    agent_id,
                    actor_principal,
                    target,
                    signature,
                )?;
            }
            Ok(())
        }
        CommandAction::LeaseAcquire { holder_id } => {
            if !has(BuiltInTool::LeaseManage) {
                return Err(Status::permission_denied(
                    "lease_manage capability required",
                ));
            }
            if !holder_authorized_for_agent(state, role, agent_id, mission_id, holder_id) {
                return Err(Status::permission_denied(
                    "lease holder_id is outside caller authority",
                ));
            }
            Ok(())
        }
        CommandAction::LeaseRelease { lease_id } => {
            if !has(BuiltInTool::LeaseManage) {
                return Err(Status::permission_denied(
                    "lease_manage capability required",
                ));
            }
            if let Some(lease) = state.get::<v1::Lease>(lease_id)
                && !holder_authorized_for_agent(state, role, agent_id, mission_id, &lease.holder_id)
            {
                return Err(Status::permission_denied(
                    "cannot release a lease held outside caller authority",
                ));
            }
            Ok(())
        }
        CommandAction::LeaseCancelWait { waiter_id } => {
            if !has(BuiltInTool::LeaseManage) {
                return Err(Status::permission_denied(
                    "lease_manage capability required",
                ));
            }
            if let Some(waiter) = state.get::<v1::Waiter>(waiter_id)
                && !holder_authorized_for_agent(
                    state,
                    role,
                    agent_id,
                    mission_id,
                    &waiter.holder_id,
                )
            {
                return Err(Status::permission_denied(
                    "cannot cancel a waiter held outside caller authority",
                ));
            }
            Ok(())
        }
        CommandAction::PlanVerifyLane => {
            if !has(BuiltInTool::LaneVerify) || role == CanonicalRole::Reviewer {
                return Err(Status::permission_denied(
                    "lane_verify mutation capability required",
                ));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "lane_verify requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)?;
            match role {
                CanonicalRole::Root | CanonicalRole::Tester => {}
                CanonicalRole::Lead | CanonicalRole::SubCoordinator | CanonicalRole::Fanout => {
                    if !node_in_subtree(state, agent_id, nid) {
                        return Err(Status::permission_denied(
                            "lead/fanout lane_verify restricted to own subtree",
                        ));
                    }
                }
                CanonicalRole::Implementer | CanonicalRole::HighReasoningImplementer => {
                    if !state
                        .get::<v1::PlanNode>(nid)
                        .is_some_and(|node| node.owner == agent_id)
                    {
                        return Err(Status::permission_denied(
                            "implementer may only verify its own assigned lane",
                        ));
                    }
                }
                _ => {
                    return Err(Status::permission_denied(
                        "lane_verify mutation capability required",
                    ));
                }
            }
            Ok(())
        }
        CommandAction::ReviewSubmit {
            reviewed_sha,
            review_slot_id,
            review_round,
            verdict,
        } => {
            if !has(BuiltInTool::ReviewSubmit) {
                return Err(Status::permission_denied(
                    "review_submit restricted to reviewer or spec_reviewer",
                ));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "review_submit requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)?;
            check_review_binding(
                state,
                agent_id,
                nid,
                reviewed_sha,
                review_slot_id,
                *review_round,
            )?;
            let Some(verdict) = verdict.as_ref() else {
                return Err(Status::permission_denied("review verdict is required"));
            };
            let mut affected_nodes: Vec<String> = verdict
                .blocking_findings
                .iter()
                .map(|f| f.affected_node_id.clone())
                .chain(
                    verdict
                        .follow_ups
                        .iter()
                        .map(|f| f.affected_node_id.clone()),
                )
                .collect();
            let mut evidence_refs: Vec<v1::Ref> = verdict
                .blocking_findings
                .iter()
                .filter_map(|f| f.evidence_ref.clone())
                .chain(
                    verdict
                        .follow_ups
                        .iter()
                        .filter_map(|f| f.evidence_ref.clone()),
                )
                .collect();
            if let Some(batch_ref) = &verdict.batch_ref {
                let sql = sql.ok_or_else(|| {
                    Status::permission_denied(
                        "staged review_submit authorization requires ledger transaction",
                    )
                })?;
                let bytes = read_sealed_for_authz(
                    sql,
                    state,
                    actor_principal,
                    batch_ref,
                    v1::StagePurpose::ReviewVerdict,
                    target,
                )?;
                let sealed = v1::ReviewVerdict::decode(bytes.as_slice()).map_err(|_| {
                    Status::permission_denied("invalid staged review verdict batch")
                })?;
                if sealed.batch_ref.is_some() {
                    return Err(Status::permission_denied(
                        "nested staged review verdict batch denied",
                    ));
                }
                for finding in sealed.blocking_findings {
                    affected_nodes.push(finding.affected_node_id);
                    if let Some(evidence) = finding.evidence_ref {
                        evidence_refs.push(evidence);
                    }
                }
                for follow_up in sealed.follow_ups {
                    affected_nodes.push(follow_up.affected_node_id);
                    if let Some(evidence) = follow_up.evidence_ref {
                        evidence_refs.push(evidence);
                    }
                }
            }
            for affected_id in &affected_nodes {
                require_live_node_in_mission(state, mission_id, affected_id)?;
                if matches!(
                    role,
                    CanonicalRole::Lead | CanonicalRole::SubCoordinator | CanonicalRole::Fanout
                ) && !node_in_subtree(state, agent_id, affected_id)
                {
                    return Err(Status::permission_denied(
                        "review_submit affected node outside caller subtree",
                    ));
                }
            }
            for evidence in &evidence_refs {
                authorize_agent_artifact_ref(
                    sql,
                    state,
                    mission_id,
                    agent_id,
                    actor_principal,
                    target,
                    evidence,
                )?;
            }
            Ok(())
        }
        CommandAction::TriageFinding {
            disposition,
            assignee,
            prerequisite,
        } => {
            if !has(BuiltInTool::FindingTriage) {
                return Err(Status::permission_denied(
                    "finding_triage restricted to root or lead",
                ));
            }
            let Some(fid) = non_empty(target.entity_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "finding_triage requires target entity_id",
                ));
            };
            let Some(finding) = state.get::<v1::Finding>(fid) else {
                return Err(Status::permission_denied("finding not found"));
            };
            if non_empty(target.node_id.as_ref()).is_some_and(|nid| nid != finding.lane_id) {
                return Err(Status::permission_denied(
                    "finding_triage target node_id mismatch",
                ));
            }
            require_live_node_in_mission(state, mission_id, &finding.lane_id)?;
            if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, &finding.lane_id)
            {
                return Err(Status::permission_denied(
                    "lead finding_triage restricted to own subtree",
                ));
            }
            if !finding.source_lane_id.is_empty() {
                require_live_node_in_mission(state, mission_id, &finding.source_lane_id)?;
                if role.is_subtree_coordinator()
                    && !node_in_subtree(state, agent_id, &finding.source_lane_id)
                {
                    return Err(Status::permission_denied(
                        "lead finding_triage source_lane outside own subtree",
                    ));
                }
            }
            if *disposition == Some(v1::TriageDisposition::BoundLane as i32)
                && prerequisite.is_none()
            {
                return Err(Status::permission_denied(
                    "bound_lane triage requires prerequisite node",
                ));
            }
            if let Some(prereq) = prerequisite {
                if prereq.id.is_empty()
                    || (!prereq.environment_id.is_empty()
                        && prereq.environment_id != target.environment_id)
                {
                    return Err(Status::permission_denied(
                        "invalid finding_triage prerequisite ref",
                    ));
                }
                require_live_node_in_mission(state, mission_id, &prereq.id)?;
                if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, &prereq.id) {
                    return Err(Status::permission_denied(
                        "lead finding_triage prerequisite outside own subtree",
                    ));
                }
            }
            if *disposition == Some(v1::TriageDisposition::FixNow as i32)
                && non_empty(assignee.as_ref()).is_none()
            {
                return Err(Status::permission_denied(
                    "fix_now triage requires assignee agent",
                ));
            }
            if let Some(assignee_id) = non_empty(assignee.as_ref()) {
                if state.get::<v1::Agent>(assignee_id).is_none()
                    || canonical_agent_mission(state, assignee_id) != Some(mission_id)
                {
                    return Err(Status::permission_denied(
                        "finding_triage assignee outside caller mission",
                    ));
                }
                if role.is_subtree_coordinator()
                    && !is_same_or_descendant(state, agent_id, assignee_id)
                {
                    return Err(Status::permission_denied(
                        "lead finding_triage assignee outside own subtree",
                    ));
                }
            }
            Ok(())
        }
        CommandAction::UpdateFinding { evidence_ref } => {
            if !has(BuiltInTool::FindingUpdate) {
                return Err(Status::permission_denied(
                    "finding_update capability required",
                ));
            }
            let Some(fid) = non_empty(target.entity_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "finding_update requires target entity_id",
                ));
            };
            let Some(finding) = state.get::<v1::Finding>(fid) else {
                return Err(Status::permission_denied("finding not found"));
            };
            if non_empty(target.node_id.as_ref()).is_some_and(|nid| nid != finding.lane_id) {
                return Err(Status::permission_denied(
                    "finding_update target node_id mismatch",
                ));
            }
            require_live_node_in_mission(state, mission_id, &finding.lane_id)?;
            if !finding.source_lane_id.is_empty() {
                require_live_node_in_mission(state, mission_id, &finding.source_lane_id)?;
            }
            if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, &finding.lane_id)
            {
                return Err(Status::permission_denied(
                    "lead finding_update restricted to own subtree",
                ));
            }
            if matches!(
                role,
                CanonicalRole::Implementer | CanonicalRole::HighReasoningImplementer
            ) && !state
                .get::<v1::PlanNode>(&finding.lane_id)
                .is_some_and(|node| node.owner == agent_id)
            {
                return Err(Status::permission_denied(
                    "implementer may only update findings on its own assigned lane",
                ));
            }
            if let Some(evidence) = evidence_ref.as_ref() {
                authorize_agent_artifact_ref(
                    sql,
                    state,
                    mission_id,
                    agent_id,
                    actor_principal,
                    target,
                    evidence,
                )?;
            }
            Ok(())
        }
        CommandAction::LaneComplete => {
            if !has(BuiltInTool::LaneComplete) {
                return Err(Status::permission_denied(
                    "lane_complete restricted to root or lead",
                ));
            }
            let Some(nid) = non_empty(target.node_id.as_ref()) else {
                return Err(Status::permission_denied(
                    "lane_complete requires target node_id",
                ));
            };
            require_live_node_in_mission(state, mission_id, nid)?;
            if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, nid) {
                return Err(Status::permission_denied(
                    "lead lane_complete restricted to own subtree",
                ));
            }
            Ok(())
        }
        CommandAction::RetryLanding { stage_receipt } => {
            if !has(BuiltInTool::LaneComplete) {
                return Err(Status::permission_denied(
                    "lane_complete restricted to root or lead",
                ));
            }
            let Some(stage_ref) = stage_receipt.as_ref().filter(|r| !r.id.is_empty()) else {
                return Err(Status::permission_denied(
                    "retry_landing requires stage_receipt",
                ));
            };
            if !stage_ref.environment_id.is_empty()
                && stage_ref.environment_id != target.environment_id
            {
                return Err(Status::permission_denied(
                    "retry_landing stage_receipt environment mismatch",
                ));
            }
            let Some(stage) = state.get::<v1::LandingStage>(&stage_ref.id) else {
                return Err(Status::permission_denied("landing stage not found"));
            };
            if non_empty(target.node_id.as_ref()).is_some_and(|nid| nid != stage.lane_id) {
                return Err(Status::permission_denied(
                    "retry_landing target node_id mismatch",
                ));
            }
            if non_empty(target.entity_id.as_ref())
                .is_some_and(|eid| eid != stage_ref.id && eid != stage.lane_id)
            {
                return Err(Status::permission_denied(
                    "retry_landing target entity_id mismatch",
                ));
            }
            require_live_node_in_mission(state, mission_id, &stage.lane_id)?;
            if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, &stage.lane_id) {
                return Err(Status::permission_denied(
                    "lead retry_landing restricted to own subtree",
                ));
            }
            Ok(())
        }
        CommandAction::PrMutate { pr_id, thread_id } => {
            if !matches!(
                role,
                CanonicalRole::Root | CanonicalRole::Lead | CanonicalRole::SubCoordinator
            ) || !has(BuiltInTool::PrManage)
            {
                return Err(Status::permission_denied(
                    "pr write actions restricted to root or lead",
                ));
            }
            let pr = if let Some(tid) = non_empty(thread_id.as_ref()) {
                let (_thread, pr) = resolve_pr_for_thread(state, tid, target)?;
                pr
            } else {
                let pid = non_empty(pr_id.as_ref())
                    .ok_or_else(|| Status::permission_denied("PR target is required"))?;
                let Some(pr) = state.get::<v1::PullRequest>(pid) else {
                    if own_unlink_pr_receipt(
                        sql,
                        actor_principal,
                        actor_device,
                        pid,
                        target,
                        replay,
                    ) {
                        return Ok(());
                    }
                    return Err(Status::permission_denied("PR not found"));
                };
                if non_empty(target.node_id.as_ref())
                    .is_some_and(|nid| pr.lane_id.is_empty() || nid != pr.lane_id)
                {
                    return Err(Status::permission_denied("PR target node_id mismatch"));
                }
                pr
            };
            if pr.lane_id.is_empty() {
                return Err(Status::permission_denied(
                    "unlinked PR has no verified mission scope",
                ));
            }
            require_live_node_in_mission(state, mission_id, &pr.lane_id)?;
            if role.is_subtree_coordinator() && !node_in_subtree(state, agent_id, &pr.lane_id) {
                return Err(Status::permission_denied(
                    "lead PR mutation restricted to own subtree",
                ));
            }
            Ok(())
        }
        CommandAction::UpdateScope { .. } if !has(BuiltInTool::PlanEdit) => {
            Err(Status::permission_denied("plan_edit capability required"))
        }
        CommandAction::UpdateScope { criteria } => match role {
            CanonicalRole::Root => Ok(()),
            CanonicalRole::SubCoordinator | CanonicalRole::Lead => {
                crate::waiver::deny_waiver(
                    sql,
                    target,
                    criteria,
                    "only owner or root may waive scope criteria",
                )?;
                let Some(lead) = non_empty(target.entity_id.as_ref()) else {
                    return Err(Status::permission_denied(
                        "update_scope requires target agent",
                    ));
                };
                if canonical_agent_mission(state, lead) != Some(mission_id)
                    || !is_same_or_descendant(state, agent_id, lead)
                {
                    return Err(Status::permission_denied(
                        "lead update_scope restricted to own subtree",
                    ));
                }
                Ok(())
            }
            _ => Err(Status::permission_denied(
                "scope_manage is read-only for this role",
            )),
        },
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
    }
}
