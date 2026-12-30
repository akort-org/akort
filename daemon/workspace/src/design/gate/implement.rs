// SPDX-License-Identifier: AGPL-3.0-only
//! `DesignGate` admission of MCP `Implement` spawns.

use std::collections::BTreeSet;

use akort_proto::v1;
use akort_proto::v1::IssueCode;

use super::check::check_design_gate_as;
use super::native::Runner;
use super::node_meta;
use super::pass::WitnessPass;
use super::scope::{is_ui_scope, node_covers_scope, scope_covers};
use crate::error::{Rejection, gate_blocked, invalid, issue, not_found};
use crate::state::DaemonState;
use crate::storage::Tx;

fn parent_authorized_for_node(
    state: &DaemonState,
    parent_id: &str,
    mission_id: &str,
    node: &v1::PlanNode,
) -> bool {
    node.owner == parent_id
        || crate::authz::coordinator_scopes_node(state, parent_id, mission_id, &node.id)
}

/// `DesignGate` admission check for MCP `Implement` spawns (F316.2).
/// Every requested UI path must be strictly covered (exact file or `/`-marked subtree) by an authorized node whose gate is open.
#[doc(hidden)]
pub fn check_design_gate_for_implement(
    tx: &Tx,
    mission_id: &str,
    request: &v1::SpawnRequest,
) -> Result<(), Rejection> {
    // The spawned agent joins the mission of its parent, whoever owns the node.
    let runner = Runner::Mission(mission_id);
    let mut pass = WitnessPass::default();
    let owned_scopes: Vec<String> = request
        .owned_files
        .iter()
        .map(|path| akort_daemon_kernel::ledger::canonical_scope(path).ok_or_else(invalid))
        .collect::<Result<_, _>>()?;
    let ui_scopes: Vec<&str> = owned_scopes
        .iter()
        .map(String::as_str)
        .filter(|scope| is_ui_scope(scope))
        .collect();
    let target_node = akort_daemon_kernel::ledger::target(&request.meta)
        .ok()
        .and_then(|t| t.node_id.as_deref())
        .filter(|id| !id.is_empty());
    let lane_node = (!request.lane_id.is_empty()).then_some(request.lane_id.as_str());
    let explicit_node = match (target_node, lane_node) {
        (Some(a), Some(b)) if a != b => return Err(invalid()),
        (Some(id), _) | (_, Some(id)) => Some(id),
        (None, None) => None,
    };
    if let Some(node_id) = explicit_node {
        let (node, meta) = node_meta(tx, node_id)?;
        if meta.mission_id != mission_id || meta.done {
            return Err(not_found());
        }
        if !parent_authorized_for_node(tx.state(), &request.parent_id, mission_id, &node) {
            return Err(issue(IssueCode::PermissionDenied));
        }
        for ui_scope in &ui_scopes {
            if !node_covers_scope(tx.state(), &node.id, ui_scope) {
                return Err(gate_blocked(
                    tx.make_ref("design_gate", &node.id, node.revision),
                    1,
                ));
            }
        }
        return check_design_gate_as(tx, &node, runner, &owned_scopes, &mut pass);
    }

    if !ui_scopes.is_empty() {
        for ui_scope in &ui_scopes {
            let covering: Vec<&v1::PlanNode> = tx
                .rows::<v1::PlanNode>()
                .values()
                .filter(|node| {
                    tx.internal_ref()
                        .nodes
                        .get(&node.id)
                        .is_some_and(|meta| meta.mission_id == mission_id && !meta.done)
                        && parent_authorized_for_node(
                            tx.state(),
                            &request.parent_id,
                            mission_id,
                            node,
                        )
                        && node_covers_scope(tx.state(), &node.id, ui_scope)
                })
                .collect();
            if covering.is_empty() {
                return Err(gate_blocked(tx.make_ref("design_gate", mission_id, 0), 1));
            }
            for node in covering {
                check_design_gate_as(tx, node, runner, &owned_scopes, &mut pass)?;
            }
        }
        return Ok(());
    }

    let mut matched_ids: BTreeSet<String> = BTreeSet::new();
    for lock in tx.rows::<v1::FileLock>().values() {
        if tx
            .internal_ref()
            .nodes
            .get(&lock.holder_lane_id)
            .is_none_or(|meta| meta.mission_id != mission_id || meta.done)
        {
            continue;
        }
        if owned_scopes
            .iter()
            .any(|scope| scope_covers(&lock.canonical_path, scope))
        {
            matched_ids.insert(lock.holder_lane_id.clone());
        }
    }
    if !matched_ids.is_empty() {
        for node_id in &matched_ids {
            if let Some(node) = tx.get::<v1::PlanNode>(node_id) {
                check_design_gate_as(tx, node, runner, &owned_scopes, &mut pass)?;
            }
        }
    } else {
        for node in tx.rows::<v1::PlanNode>().values().filter(|node| {
            node.owner == request.parent_id
                && tx
                    .internal_ref()
                    .nodes
                    .get(&node.id)
                    .is_some_and(|meta| meta.mission_id == mission_id && !meta.done)
        }) {
            check_design_gate_as(tx, node, runner, &owned_scopes, &mut pass)?;
        }
    }
    Ok(())
}
