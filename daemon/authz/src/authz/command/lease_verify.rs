//! Lease commands and lane verification.

use akort_proto::v1;
use tonic::Status;

use super::{AgentCall, misrouted};
use crate::authz::actions::CommandAction;
use crate::authz::resolve::require_live_node_in_mission;
use crate::authz::roles::{BuiltInTool, CanonicalRole};
use crate::authz::schedule::holder_authorized_for_agent;
use crate::authz::scope::{node_in_subtree, non_empty};

pub(super) fn authorize(
    call: &AgentCall<'_>,
    has: &dyn Fn(BuiltInTool) -> bool,
) -> Result<(), Status> {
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
        _ => Err(misrouted()),
    }
}
