//! Stage, todo and parent-request commands.

use akort_proto::v1;
use tonic::Status;

use super::{AgentCall, misrouted};
use crate::authz::actions::CommandAction;
use crate::authz::resolve::{authorize_agent_artifact_ref, require_live_node_in_mission};
use crate::authz::roles::{BuiltInTool, CanonicalRole};
use crate::authz::scope::{
    canonical_agent_mission, canonical_node_mission, canonical_thread_agent, is_same_or_descendant,
    node_in_subtree, non_empty,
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
            // An empty `todo_id` creates a todo for the target agent, the caller by default.
            let owner = if todo_id.is_empty() {
                let owner = non_empty(target.entity_id.as_ref()).unwrap_or(agent_id);
                if state.get::<v1::Agent>(owner).is_none() {
                    return Err(Status::permission_denied("todo agent not found"));
                }
                owner
            } else {
                let Some(todo) = state.get::<v1::Todo>(todo_id) else {
                    return Err(Status::permission_denied("todo not found"));
                };
                if let Some(eid) = non_empty(target.entity_id.as_ref())
                    && eid != todo_id
                    && eid != todo.agent_id
                {
                    return Err(Status::permission_denied("todo target mismatch"));
                }
                todo.agent_id.as_str()
            };
            if canonical_agent_mission(state, owner) != Some(mission_id) {
                return Err(Status::permission_denied(
                    "cross-mission todo update denied",
                ));
            }
            match role {
                CanonicalRole::Root => {}
                CanonicalRole::Lead | CanonicalRole::SubCoordinator => {
                    if !is_same_or_descendant(state, agent_id, owner) {
                        return Err(Status::permission_denied(
                            "lead todo_update restricted to own subtree",
                        ));
                    }
                }
                _ => {
                    if owner != agent_id {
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
        _ => Err(misrouted()),
    }
}
