use std::collections::{BTreeMap, BTreeSet};

use akort_daemon_kernel::redact::redact_bearers;
use akort_daemon_routing::capacity::turn_in_flight;
use akort_proto::v1;
use akort_proto::v1::IssueCode;

use super::nodes::put_node;
use super::pipelining::launch::LaunchKind;
use super::{contracts, pipelining};
use crate::design::gate::{WitnessCheck, WitnessPass};
use crate::error::{Rejection, gate_blocked, invalid, issue, not_found, revision_conflict};
use crate::mission::{
    delivery, missing_route, pause_phase, refresh_mission, required, revision, target, waves,
};
use crate::selection::decode_run_selection_bytes;
use crate::staging::{STAGED_BATCH_KIND, read_sealed};
use crate::state::{DaemonState, agent_state};
use crate::storage::{Accepted, Decision, Tx};

fn decode_run_selection(
    tx: &Tx,
    mission_id: &str,
    selection_ref: &v1::Ref,
    consumer: &v1::Target,
) -> Result<BTreeSet<String>, Rejection> {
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

/// Whether `run_ready` would launch `node`: in `mission_id`, idle, no turn of its owner open, incoming edges unlocked, contract outputs published.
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
            // A resumed agent is Running with its turn already closed; it is free.
            && turn_in_flight(state, &node.owner)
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
    // One receipt names one kind; the nodes over budget are logged and ready again on the next run.
    if accepted.issue.is_some() {
        return Ok(accepted);
    }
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

/// Blocker kind of an accepted `run_ready` receipt for ready nodes whose owner cannot take them; same id format.
pub const RUN_READY_OWNER_UNAVAILABLE: &str = "run_ready_owner_unavailable";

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

/// The owners of the nodes one run looks at. Each is judged before any of its nodes is marked running.
#[derive(Default)]
struct Owners {
    refused: BTreeMap<String, String>,
    judged: BTreeSet<String>,
    /// The nodes each owner was given, in launch order.
    launched: BTreeMap<String, Vec<v1::PlanNode>>,
    /// The ready nodes left alone because of their owner.
    left_alone: Vec<String>,
}

impl Owners {
    /// Whether the node's owner can take work at all; reads only, so a dead owner costs no design check.
    fn admits(&mut self, tx: &Tx, node: &v1::PlanNode) -> Result<bool, Rejection> {
        if node.owner.is_empty() {
            return Ok(true);
        }
        if self.judged.insert(node.owner.clone())
            && let Some(reason) = owner_refusal(tx, &node.owner)?
        {
            self.refused.insert(node.owner.clone(), reason);
        }
        Ok(self.keeps(node))
    }

    /// Finds the owner's route before its first node is marked running; an earlier owner may have taken the last account.
    fn routes(&mut self, tx: &mut Tx, node: &v1::PlanNode) -> Result<bool, Rejection> {
        if node.owner.is_empty() || self.launched.contains_key(&node.owner) {
            return Ok(true);
        }
        if let Some(reason) = delivery::route_for_work(tx, &node.owner)? {
            self.refused.insert(node.owner.clone(), reason);
        }
        Ok(self.keeps(node))
    }

    /// Leaves the node ready, and names it, when its owner was refused.
    fn keeps(&mut self, node: &v1::PlanNode) -> bool {
        let Some(reason) = self.refused.get(&node.owner) else {
            return true;
        };
        tracing::warn!(
            code = RUN_READY_OWNER_UNAVAILABLE,
            node = %node.id,
            owner = %node.owner,
            %reason,
            "a ready node was not launched"
        );
        self.left_alone.push(node.id.clone());
        false
    }

    /// Wakes each owner once, naming every node it was given.
    fn wake(&self, tx: &mut Tx) -> Result<(), Rejection> {
        for (owner, nodes) in &self.launched {
            let Some(first) = nodes.first() else {
                continue;
            };
            let key = format!("run_ready:{owner}:{}:{}", first.id, first.revision);
            waves::enqueue_system_wake(tx, owner, &key, wake_text(nodes), None)?;
        }
        if !self.launched.is_empty() {
            tx.wake_outbox();
        }
        Ok(())
    }
}

fn wake_text(nodes: &[v1::PlanNode]) -> String {
    let mut text = "[system] These plan nodes you own were launched. Work on them now:".to_owned();
    for node in nodes {
        text.push_str("\n- ");
        text.push_str(&node.id);
        if let Some(title) = node.title.as_deref().filter(|title| !title.is_empty()) {
            text.push_str(": ");
            text.push_str(title);
        }
    }
    // Titles are written by other agents.
    redact_bearers(&text).into_owned()
}

/// Why `owner` cannot take a node; `None` for one with a pin, or with a route that is still to land.
fn owner_refusal(tx: &Tx, owner: &str) -> Result<Option<String>, Rejection> {
    let (Some(agent), Some(meta)) = (
        tx.get::<v1::Agent>(owner),
        tx.internal_ref().agents.get(owner),
    ) else {
        return Ok(Some("its owner does not exist any more".to_owned()));
    };
    let ended = match agent_state(agent) {
        Some(v1::AgentState::Stopped) => Some("its owner is stopped"),
        Some(v1::AgentState::Failed) => Some("its owner has failed"),
        _ if meta.explicit_stop => Some("its owner is being stopped"),
        _ => None,
    };
    if let Some(reason) = ended {
        return Ok(Some(reason.to_owned()));
    }
    if meta.spawn_route.is_some() || tx.get::<v1::Pin>(owner).is_some() {
        return Ok(None);
    }
    missing_route(tx, owner)
}

/// Launches what is ready. The issue of `Accepted` names the nodes whose owner cannot take them; the list names those
/// left alone because the request ran out of design check budget.
pub fn launch_ready(
    tx: &mut Tx,
    request: &v1::RunReadyRequest,
) -> Result<(Accepted, Vec<String>), Rejection> {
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
    let mut owners = Owners::default();
    let mut over_budget = Vec::new();
    let mut pass = WitnessPass::default();
    for node in ready {
        let node_id = node.id.clone();
        if !owners.admits(tx, &node)? {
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
        if !owners.routes(tx, &node)? {
            continue;
        }
        tx.internal()
            .nodes
            .entry(node_id.clone())
            .or_default()
            .running = true;
        pipelining::launch::record(tx, &node_id, LaunchKind::Launch)?;
        if !node.owner.is_empty() {
            let given = owners.launched.entry(node.owner.clone()).or_default();
            given.push(node.clone());
        }
        put_node(tx, node);
        launched_count += 1;
    }
    if launched_count > 0 {
        owners.wake(tx)?;
        refresh_mission(tx, &mission_id);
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
    let accepted = Accepted::intent(launched_count, mission_ref);
    let left_alone = owners.left_alone;
    let blockers = tx.make_ref(
        RUN_READY_OWNER_UNAVAILABLE,
        &encode_node_ids(&left_alone),
        0,
    );
    let accepted = name_over_budget(accepted, blockers, left_alone.len() as u64);
    Ok((accepted, over_budget))
}
