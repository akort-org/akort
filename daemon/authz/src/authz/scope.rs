use akort_proto::v1;
use tonic::Status;

use super::roles::CanonicalRole;
use crate::state::DaemonState;

pub fn canonical_agent_mission<'a>(state: &'a DaemonState, agent_id: &str) -> Option<&'a str> {
    state
        .internal
        .agents
        .get(agent_id)
        .map(|meta| meta.mission_id.as_str())
        .filter(|mission| !mission.is_empty())
}

pub fn canonical_node_mission<'a>(state: &'a DaemonState, node_id: &str) -> Option<&'a str> {
    state
        .internal
        .nodes
        .get(node_id)
        .map(|meta| meta.mission_id.as_str())
        .filter(|mission| !mission.is_empty())
}

pub fn canonical_thread_agent<'a>(state: &'a DaemonState, thread_id: &str) -> Option<&'a str> {
    state.tables.agents.on_thread(thread_id)
}

pub fn is_same_or_descendant(state: &DaemonState, ancestor_id: &str, candidate_id: &str) -> bool {
    if ancestor_id.is_empty() || candidate_id.is_empty() {
        return false;
    }
    let mut cursor = Some(candidate_id);
    for _ in 0..10_000 {
        let Some(current) = cursor else {
            return false;
        };
        if current == ancestor_id {
            return true;
        }
        cursor = state
            .tables
            .agents
            .get(current)
            .and_then(|agent| agent.parent_id.as_deref());
    }
    false
}

/// Doc 07 footnote ² roles: `agent_control` / `subtree_read` reach only direct children in the `agents` table.
pub const fn is_direct_scope_role(role: CanonicalRole) -> bool {
    matches!(
        role,
        CanonicalRole::Lead | CanonicalRole::SubCoordinator | CanonicalRole::Fanout
    )
}

pub fn is_direct_child(state: &DaemonState, parent_id: &str, candidate_id: &str) -> bool {
    !parent_id.is_empty()
        && state
            .tables
            .agents
            .get(candidate_id)
            .and_then(|agent| agent.parent_id.as_deref())
            == Some(parent_id)
}

/// Footnote ² read boundary: the caller itself or one of its direct children.
pub fn is_self_or_direct_child(state: &DaemonState, caller_id: &str, candidate_id: &str) -> bool {
    caller_id == candidate_id || is_direct_child(state, caller_id, candidate_id)
}

/// Doc 07 spawn matrix: the child role keys `caller` may launch through each typed spawn action.
pub const fn spawn_children(
    caller: CanonicalRole,
    action: v1::SpawnAction,
) -> &'static [&'static str] {
    use CanonicalRole as R;
    use v1::SpawnAction as A;
    match (caller, action) {
        (R::Root, A::SpawnCoordinator) => &["sub_coordinator"],
        (R::Root | R::SubCoordinator, A::SpawnLead) => &["lead"],
        (R::Root | R::SubCoordinator | R::Lead, A::Research) => &["researcher"],
        (R::Root | R::SubCoordinator | R::Lead, A::Spec) => &["speccer"],
        (R::Root | R::SubCoordinator | R::Lead, A::RequestSpecReview) => &["spec_reviewer"],
        (R::Lead, A::Implement) => &["implementer", "high_reasoning_implementer"],
        (R::Lead, A::Fanout) => &["fanout", "mechanical"],
        (R::Lead, A::RequestReview) => &["reviewer"],
        (R::Lead | R::Implementer | R::HighReasoningImplementer, A::RunTests) => &["tester"],
        (R::Fanout, A::Fanout) => &["mechanical"],
        _ => &[],
    }
}

const fn coordinator_rank(role: CanonicalRole) -> Option<u8> {
    match role {
        CanonicalRole::Root => Some(0),
        CanonicalRole::SubCoordinator => Some(1),
        CanonicalRole::Lead => Some(2),
        CanonicalRole::Fanout => Some(3),
        _ => None,
    }
}

fn agent_role(state: &DaemonState, agent_id: &str) -> Option<CanonicalRole> {
    CanonicalRole::parse(&state.tables.agents.get(agent_id)?.role_key)
}

/// Zero nesting; Fanout hosts only `mechanical` leaves; testers nest under non-mechanical, non-fanout implementers (`None` = custom).
pub fn spawn_placement_allowed(
    state: &DaemonState,
    parent_id: &str,
    child_key: Option<&str>,
) -> bool {
    let Some(parent) = state.tables.agents.get(parent_id) else {
        return false;
    };
    let Some(parent_role) = CanonicalRole::parse(&parent.role_key) else {
        return false;
    };
    let child = child_key.and_then(CanonicalRole::parse);
    if parent_role == CanonicalRole::Fanout {
        return child_key == Some("mechanical");
    }
    let Some(child_rank) = child.and_then(coordinator_rank) else {
        if coordinator_rank(parent_role).is_some() {
            return true;
        }
        let grandparent_role = parent
            .parent_id
            .as_deref()
            .and_then(|gp| agent_role(state, gp));
        return child == Some(CanonicalRole::Tester)
            && matches!(
                parent_role,
                CanonicalRole::Implementer | CanonicalRole::HighReasoningImplementer
            )
            && parent.role_key != "mechanical"
            && grandparent_role != Some(CanonicalRole::Fanout);
    };
    let mut cursor = Some(parent_id);
    for _ in 0..10_000 {
        let Some(current) = cursor else {
            return true;
        };
        let Some(agent) = state.tables.agents.get(current) else {
            return false;
        };
        let rank = CanonicalRole::parse(&agent.role_key).and_then(coordinator_rank);
        if !rank.is_some_and(|rank| rank < child_rank) {
            return false;
        }
        cursor = agent.parent_id.as_deref().filter(|id| !id.is_empty());
    }
    false
}

pub fn node_in_subtree(state: &DaemonState, ancestor_id: &str, node_id: &str) -> bool {
    state
        .get::<v1::PlanNode>(node_id)
        .is_some_and(|node| is_same_or_descendant(state, ancestor_id, &node.owner))
}

/// Footnote ⁵ scope: Root reaches any node of its mission; every other coordinator only nodes its subtree owns.
pub fn coordinator_scopes_node(
    state: &DaemonState,
    agent_id: &str,
    mission_id: &str,
    node_id: &str,
) -> bool {
    if canonical_node_mission(state, node_id) != Some(mission_id) {
        return false;
    }
    let root = state
        .tables
        .agents
        .get(agent_id)
        .and_then(|agent| CanonicalRole::parse(&agent.role_key))
        == Some(CanonicalRole::Root);
    root || node_in_subtree(state, agent_id, node_id)
}

/// Root: any live step of its mission. Sub-coordinator and Lead: their subtree. Implementer: a live step it owns.
pub fn agent_may_attach(
    state: &DaemonState,
    agent_id: &str,
    mission_id: &str,
    node: &v1::PlanNode,
) -> bool {
    let is_live = state
        .internal
        .nodes
        .get(&node.id)
        .is_some_and(|meta| meta.mission_id == mission_id && !meta.done);
    if !is_live || canonical_agent_mission(state, agent_id) != Some(mission_id) {
        return false;
    }
    let role = state
        .get::<v1::Agent>(agent_id)
        .and_then(|agent| CanonicalRole::parse(&agent.role_key));
    match role {
        Some(CanonicalRole::Root | CanonicalRole::SubCoordinator | CanonicalRole::Lead) => {
            coordinator_scopes_node(state, agent_id, mission_id, &node.id)
        }
        Some(CanonicalRole::Implementer | CanonicalRole::HighReasoningImplementer) => {
            node.owner == agent_id
        }
        _ => false,
    }
}

/// The slot's current assignment under `parent_id`: the bound agent holding the highest round.
pub fn review_slot_holder<'a>(
    state: &'a DaemonState,
    parent_id: &str,
    slot: &str,
) -> Option<(&'a str, &'a crate::state::ReviewBinding)> {
    state
        .tables
        .agents
        .iter()
        .filter(|(_, agent)| agent.parent_id.as_deref() == Some(parent_id))
        .filter_map(|(id, _)| {
            let binding = state.internal.agents.get(id)?.review_binding.as_ref()?;
            (binding.review_slot_id == slot).then_some((id.as_str(), binding))
        })
        .max_by_key(|(_, binding)| binding.round)
}

/// A reviewer may only submit for the `(lane_id | plan_id, head_sha, review_slot_id, round)` bound at `request_review` / `request_spec_review`, while it still holds the slot.
pub(super) fn check_review_binding(
    state: &DaemonState,
    agent_id: &str,
    node_id: &str,
    reviewed_sha: &str,
    review_slot_id: &str,
    review_round: u32,
) -> Result<(), Status> {
    let Some(binding) = state
        .internal
        .agents
        .get(agent_id)
        .and_then(|meta| meta.review_binding.as_ref())
    else {
        return Err(Status::permission_denied(
            "review_submit requires a reviewer bound by request_review or request_spec_review",
        ));
    };
    let parent_id = state
        .tables
        .agents
        .get(agent_id)
        .and_then(|agent| agent.parent_id.as_deref())
        .unwrap_or_default();
    if review_slot_holder(state, parent_id, &binding.review_slot_id)
        .is_none_or(|(holder, _)| holder != agent_id)
    {
        return Err(Status::permission_denied(
            "review_submit from a reviewer superseded on its review slot",
        ));
    }
    let Some(node) = state.get::<v1::PlanNode>(node_id) else {
        return Err(Status::permission_denied(format!(
            "review_submit target {node_id} is not a plan node"
        )));
    };
    let request = v1::ReviewSubmitRequest {
        reviewed_sha: reviewed_sha.to_owned(),
        review_slot_id: review_slot_id.to_owned(),
        review_round,
        ..Default::default()
    };
    // A stale binding passes authz so decide answers REVISION_CONFLICT with the current counter.
    match crate::review_binding::binding_matches(binding, &request, node) {
        Err(crate::review_binding::BindingMismatch::Subject) => {
            Err(Status::permission_denied(format!(
                "review_submit for {node_id} at {reviewed_sha:?}, slot {review_slot_id:?}, round {review_round} does not match the reviewer's binding"
            )))
        }
        Ok(()) | Err(crate::review_binding::BindingMismatch::Stale(_)) => Ok(()),
    }
}

pub(super) fn non_empty(value: Option<&String>) -> Option<&str> {
    value.map(String::as_str).filter(|s| !s.is_empty())
}

pub(super) fn trimmed_non_empty(value: Option<&String>) -> Option<&str> {
    value.map(|s| s.trim()).filter(|s| !s.is_empty())
}
