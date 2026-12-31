//! Review, finding, landing and pull-request commands.

use akort_proto::v1;
use prost::Message;
use tonic::Status;

use super::{AgentCall, misrouted};
use crate::authz::actions::CommandAction;
use crate::authz::resolve::{
    authorize_agent_artifact_ref, read_sealed_for_authz, require_live_node_in_mission,
    resolve_pr_for_thread,
};
use crate::authz::roles::{BuiltInTool, CanonicalRole};
use crate::authz::scope::{
    canonical_agent_mission, check_review_binding, is_same_or_descendant, node_in_subtree,
    non_empty,
};
use crate::authz::visibility::own_unlink_pr_receipt;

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
        actor_device,
        action,
        target,
        replay,
    } = *call;
    match action {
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
        _ => Err(misrouted()),
    }
}
