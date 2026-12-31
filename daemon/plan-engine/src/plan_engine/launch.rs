use std::collections::BTreeSet;

use akort_proto::v1;
use akort_proto::v1::IssueCode;

use super::nodes::put_node;
use super::pipelining::launch::LaunchKind;
use super::{contracts, pipelining};
use crate::design::gate::{WitnessCheck, WitnessPass};
use crate::error::{gate_blocked, invalid, issue, not_found, revision_conflict};
use crate::mission::{pause_phase, refresh_mission, required, revision, set_agent_state, target};
use crate::selection::decode_run_selection_bytes;
use crate::staging::{STAGED_BATCH_KIND, read_sealed};
use crate::state::{DaemonState, agent_state};
use crate::storage::{Accepted, Decision, Tx};

fn decode_run_selection(
    tx: &Tx,
    mission_id: &str,
    selection_ref: &v1::Ref,
    consumer: &v1::Target,
) -> Result<BTreeSet<String>, crate::error::Rejection> {
    if selection_ref.kind == STAGED_BATCH_KIND {
        let bytes = read_sealed(tx, selection_ref, v1::StagePurpose::RunSelection, consumer)?;
        let preconditions = decode_run_selection_bytes(&bytes)?;
        for item in &preconditions {
            if tx
                .internal_ref()
                .nodes
                .get(&item.node_id)
                .is_some_and(|meta| !meta.mission_id.is_empty() && meta.mission_id != mission_id)
            {
                return Err(issue(IssueCode::PermissionDenied));
            }
        }
        for item in &preconditions {
            if item.expected_revision != 0
                && let Some(node) = tx.get::<v1::PlanNode>(&item.node_id)
                && node.revision != item.expected_revision
            {
                return Err(revision_conflict(node.revision).with_winner(tx.make_ref(
                    "plan_nodes",
                    &node.id,
                    node.revision,
                )));
            }
        }
        return Ok(preconditions.into_iter().map(|item| item.node_id).collect());
    }
    if selection_ref.id.is_empty() {
        return Err(invalid());
    }
    if tx
        .internal_ref()
        .nodes
        .get(&selection_ref.id)
        .is_some_and(|meta| !meta.mission_id.is_empty() && meta.mission_id != mission_id)
    {
        return Err(issue(IssueCode::PermissionDenied));
    }
    Ok(BTreeSet::from([selection_ref.id.clone()]))
}

/// Whether `run_ready` would launch `node`: in `mission_id`, idle, owner not running, incoming edges unlocked, contract outputs published.
pub fn node_launchable(state: &DaemonState, mission_id: &str, node: &v1::PlanNode) -> bool {
    let Some(node_meta) = state.internal.nodes.get(&node.id) else {
        return false;
    };
    if node_meta.mission_id != mission_id || node_meta.done || node_meta.running {
        return false;
    }
    let owner_busy = !node.owner.is_empty()
        && (state
            .get::<v1::Agent>(&node.owner)
            .is_some_and(|a| agent_state(a) == Some(v1::AgentState::Running))
            || state.rows::<v1::PlanNode>().values().any(|other| {
                other.id != node.id
                    && other.owner == node.owner
                    && state
                        .internal
                        .nodes
                        .get(&other.id)
                        .is_some_and(|m| m.running && !m.done)
            }));
    if owner_busy {
        return false;
    }
    state
        .rows::<v1::Edge>()
        .values()
        .filter(|edge| edge.dependent_id == node.id)
        .all(|edge| pipelining::launch::edge_unlocked(state, edge))
        && contracts::required_outputs_met(state, &node.id)
        && crate::design::gate::design_gate_open(state, node, &[])
}

#[doc(hidden)]
pub fn run_ready(tx: &mut Tx, request: &v1::RunReadyRequest) -> Decision {
    let (accepted, over_budget) = launch_ready(tx, request)?;
    let blockers = tx.make_ref(
        DESIGN_VERIFICATION_BUDGET,
        &encode_node_ids(&over_budget),
        0,
    );
    Ok(name_over_budget(
        accepted,
        blockers,
        over_budget.len() as u64,
    ))
}

/// Blocker kind of an accepted `run_ready` receipt; [`decode_node_ids`] reads the nodes left alone from its id.
pub const DESIGN_VERIFICATION_BUDGET: &str = "design_verification_budget";

pub(super) fn encode_node_ids(node_ids: &[String]) -> String {
    serde_json::json!(node_ids).to_string()
}

pub fn decode_node_ids(blocker_id: &str) -> serde_json::Result<Vec<String>> {
    serde_json::from_str(blocker_id)
}

/// Blocker kind of a `run_ready` that failed because the design ledger could not be read.
pub const DESIGN_LEDGER: &str = "design_ledger";

pub(super) fn name_over_budget(accepted: Accepted, blockers: v1::Ref, count: u64) -> Accepted {
    if count == 0 {
        return accepted;
    }
    accepted.with_issue(gate_blocked(blockers, count).into_issue())
}

/// Launches what is ready; also names the nodes left alone because the request ran out of design check budget.
pub fn launch_ready(
    tx: &mut Tx,
    request: &v1::RunReadyRequest,
) -> Result<(Accepted, Vec<String>), crate::error::Rejection> {
    let consumer = target(&request.meta)?.clone();
    let mission_id = required(consumer.mission_id.as_ref())?;
    let mission = tx
        .get::<v1::Mission>(&mission_id)
        .cloned()
        .ok_or_else(not_found)?;
    if mission.archived || pause_phase(&mission) != v1::PausePhase::Live {
        return Err(gate_blocked(
            tx.make_ref("mission_paused", &mission_id, revision(&mission.r#ref)),
            1,
        ));
    }
    let filter_ids = match &request.selection_ref {
        Some(selection_ref) => Some(decode_run_selection(
            tx,
            &mission_id,
            selection_ref,
            &consumer,
        )?),
        None => None,
    };
    let ready: Vec<v1::PlanNode> = tx
        .rows::<v1::PlanNode>()
        .values()
        .filter(|node| {
            filter_ids
                .as_ref()
                .is_none_or(|filter| filter.contains(&node.id))
                && node_launchable(tx.state(), &mission_id, node)
        })
        .cloned()
        .collect();
    let mut launched_count = 0u64;
    let mut launched_owners: BTreeSet<String> = BTreeSet::new();
    let mut woke_agent = false;
    let mut over_budget = Vec::new();
    let mut pass = WitnessPass::default();
    for node in ready {
        let node_id = node.id.clone();
        let owner = node.owner.clone();
        if launched_owners.contains(&owner) {
            continue;
        }
        match crate::design::gate::verify_design_gate(tx, &node, &[], &mut pass) {
            Ok(WitnessCheck::Unchanged) => {}
            Ok(WitnessCheck::OverBudget) => {
                over_budget.push(node_id);
                continue;
            }
            Ok(WitnessCheck::Changed) => continue,
            Err(rejection) if rejection.code() == Some(IssueCode::GateBlocked) => continue,
            Err(_) => return Err(gate_blocked(tx.make_ref(DESIGN_LEDGER, &node_id, 0), 1)),
        }
        if !owner.is_empty() {
            launched_owners.insert(owner.clone());
        }
        tx.internal()
            .nodes
            .entry(node_id.clone())
            .or_default()
            .running = true;
        pipelining::launch::record(tx, &node_id, LaunchKind::Launch)?;
        put_node(tx, node);
        launched_count += 1;
        if !owner.is_empty()
            && tx.get::<v1::Agent>(&owner).is_some_and(|a| {
                matches!(
                    agent_state(a),
                    Some(v1::AgentState::Queued | v1::AgentState::Waiting)
                )
            })
        {
            set_agent_state(tx, &owner, v1::AgentState::Running)?;
            woke_agent = true;
        }
    }
    if woke_agent {
        refresh_mission(tx, &mission_id);
    }
    if launched_count > 0 {
        crate::mission::person_work::stamp(tx, &mission_id)?;
    }
    if !over_budget.is_empty() {
        tracing::warn!(
            code = DESIGN_VERIFICATION_BUDGET,
            %mission_id,
            nodes = ?over_budget,
            "design verification budget reached; run these nodes again"
        );
    }
    let mission_ref = tx
        .get::<v1::Mission>(&mission_id)
        .and_then(|m| m.r#ref.clone())
        .or(mission.r#ref);
    Ok((Accepted::intent(launched_count, mission_ref), over_budget))
}
