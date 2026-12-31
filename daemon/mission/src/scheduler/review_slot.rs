use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};

use super::dispatch_governance::{emit_model_approval_request, evaluate_dispatch_governance};
use super::pending_route::{parked_dispatch_pending, store_pending_route};
use super::policy::resolve_policy;
use super::spawn_task::{SpawnTask, agent_target, deliver_task};
use crate::error::{invalid, issue, not_found};
use crate::mission::{mission_of_agent, refresh_mission, set_agent_state};
use crate::routing::governance::{ChainEntry, DispatchKind, GovernanceDecision};
use crate::spawn_admission::reject_reason_rejection;
use crate::state::{ReviewBinding, agent_state};
use crate::storage::{Accepted, Decision, Tx};

/// Review spawns bind `(lane|plan, head_sha, slot, round)`; `Some(agent_id)` names a same-slot reviewer to reuse, a finished one too.
pub(super) fn resolve_review(
    tx: &Tx,
    request: &v1::SpawnRequest,
    mission_id: &str,
) -> Result<Option<(ReviewBinding, Option<String>)>, crate::error::Rejection> {
    let spec = match request
        .action
        .and_then(|raw| v1::SpawnAction::try_from(raw).ok())
    {
        Some(v1::SpawnAction::RequestReview) => false,
        Some(v1::SpawnAction::RequestSpecReview) => true,
        _ => return Ok(None),
    };
    if request.lane_id.is_empty() || (!spec && request.head_sha.is_empty()) {
        return Err(invalid());
    }
    let subject = tx
        .get::<v1::PlanNode>(&request.lane_id)
        .ok_or_else(not_found)?;
    if !crate::authz::coordinator_scopes_node(
        tx.state(),
        &request.parent_id,
        mission_id,
        &request.lane_id,
    ) {
        return Err(issue(IssueCode::PermissionDenied));
    }
    let lane_slot = (!spec)
        .then(|| subject.review_slot_id.clone())
        .flatten()
        .filter(|slot| !slot.is_empty());
    let slot = Some(request.review_slot_id.clone())
        .filter(|slot| !slot.is_empty())
        .or(lane_slot)
        .unwrap_or_else(|| {
            let kind = if spec { "spec-review" } else { "review" };
            format!("{kind}:{}:{}", request.parent_id, request.lane_id)
        });
    // The holder keeps its binding until superseded, so rounds never repeat within a slot.
    let holder = crate::authz::review_slot_holder(tx.state(), &request.parent_id, &slot);
    let last_round = holder.map_or(0, |(_, binding)| binding.round);
    let live_holder = holder
        .map(|(id, _)| id)
        .filter(|id| {
            tx.get::<v1::Agent>(id).is_some_and(|agent| {
                agent.role_key == request.role_key
                    && !matches!(
                        agent_state(agent),
                        Some(AgentState::Failed | AgentState::Stopped)
                    )
            })
        })
        .map(str::to_owned);
    let (plan_id, lane_id) = if spec {
        (request.lane_id.clone(), String::new())
    } else {
        (String::new(), request.lane_id.clone())
    };
    let binding = ReviewBinding {
        lane_id,
        head_sha: request.head_sha.clone(),
        review_slot_id: slot,
        round: last_round + 1,
        tail_items: request.tail_items.clone(),
        plan_id,
        structural_revision: subject.structural_revision,
        review_generation: subject.review_generation,
        admitted_review_id: None,
    };
    Ok(Some((binding, live_holder)))
}

/// Re-dispatches a review round to the slot's reviewer instead of spawning a second one.
pub(super) fn reuse_reviewer(
    tx: &mut Tx,
    reviewer_id: &str,
    binding: ReviewBinding,
    task: SpawnTask,
) -> Decision {
    let reviewer = tx
        .get::<v1::Agent>(reviewer_id)
        .cloned()
        .ok_or_else(not_found)?;
    if let Some((route, account_key)) = tx.get::<v1::Pin>(reviewer_id).and_then(|pin| {
        pin.route
            .clone()
            .map(|route| (route, pin.account_key.clone()))
    }) {
        let mission_id = mission_of_agent(tx.state(), reviewer_id).unwrap_or_default();
        let standard_primary =
            resolve_policy(tx.state(), &mission_id, &reviewer.role_key, &route.pool_key)
                .and_then(|policy| policy.primary)
                .map(|primary| primary.model_key);
        match evaluate_dispatch_governance(
            tx,
            DispatchKind::WarmReviewer,
            &mission_id,
            reviewer_id,
            &reviewer.role_key,
            &route,
            &account_key,
            ChainEntry::Standard,
            standard_primary.as_deref(),
            true,
        )? {
            GovernanceDecision::Admit { .. } => {}
            GovernanceDecision::Reject(reason) => {
                return Err(reject_reason_rejection(reason));
            }
            GovernanceDecision::NeedsOwnerApproval {
                approval_id, tuple, ..
            } => {
                let cur_gen = tx
                    .get::<v1::Pin>(reviewer_id)
                    .map_or(0, |pin| pin.generation);
                store_pending_route(
                    tx,
                    reviewer_id,
                    parked_dispatch_pending(&route, &account_key, cur_gen),
                )?;
                let round = binding.round;
                bind_review_slot(tx, reviewer_id, binding)?;
                let child = agent_target(tx.env, reviewer_id, &reviewer.thread_id);
                deliver_task(tx, reviewer_id, &child, round, task)?;
                emit_model_approval_request(
                    tx,
                    reviewer_id,
                    &mission_id,
                    &reviewer.role_key,
                    &approval_id,
                    &tuple,
                    standard_primary.as_deref().unwrap_or_default(),
                );
                set_agent_state(tx, reviewer_id, AgentState::NeedsYou)?;
                refresh_mission(tx, &mission_id);
                return Ok(Accepted::intent(1, reviewer.r#ref));
            }
        }
    }
    let round = binding.round;
    bind_review_slot(tx, reviewer_id, binding)?;
    let child = agent_target(tx.env, reviewer_id, &reviewer.thread_id);
    deliver_task(tx, reviewer_id, &child, round, task)?;
    if crate::mission::delivery::start_queued_work(tx, reviewer_id)? {
        set_agent_state(tx, reviewer_id, AgentState::Running)?;
    }
    if let Some(mission_id) = mission_of_agent(tx.state(), reviewer_id) {
        refresh_mission(tx, &mission_id);
    }
    Ok(Accepted::intent(1, reviewer.r#ref))
}

/// Binds `reviewer_id` to the slot and clears every other binding on it, so a replaced reviewer cannot submit.
pub(super) fn bind_review_slot(
    tx: &mut Tx,
    reviewer_id: &str,
    binding: ReviewBinding,
) -> Result<(), crate::error::Rejection> {
    let parent_id = tx
        .get::<v1::Agent>(reviewer_id)
        .and_then(|agent| agent.parent_id.clone())
        .unwrap_or_default();
    let superseded: Vec<String> = tx
        .rows::<v1::Agent>()
        .iter()
        .filter(|(id, agent)| {
            id.as_str() != reviewer_id && agent.parent_id.as_deref() == Some(parent_id.as_str())
        })
        .map(|(id, _)| id.clone())
        .collect();
    let agents = &mut tx.internal().agents;
    for id in superseded {
        if let Some(meta) = agents.get_mut(&id)
            && meta
                .review_binding
                .as_ref()
                .is_some_and(|prior| prior.review_slot_id == binding.review_slot_id)
        {
            meta.review_binding = None;
        }
    }
    agents
        .get_mut(reviewer_id)
        .ok_or_else(not_found)?
        .review_binding = Some(binding);
    Ok(())
}
