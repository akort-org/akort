//! Launch side: which edges unlock, and what a launched lane owes to its `code_ready` prerequisites.

use std::collections::{BTreeMap, BTreeSet};

use akort_proto::v1;

use super::{ReconcileState, SpeculativeDep, UnlockOn, Upstream, hooks, store};
use crate::error::{Rejection, gate_blocked};
use crate::plan_engine::contracts::{contract_id, parse_requirement};
use crate::plan_engine::{current_adoption, pr_order};
use crate::state::{DaemonState, ref_id};
use crate::storage::Tx;

#[derive(Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum LaunchKind {
    /// `run_ready` checked every prerequisite and contract in this transaction; a lane with earlier work still records as `Late`.
    Launch,
    /// The lane was worked on without that check.
    Late,
}

fn is_live(state: &DaemonState, node_id: &str) -> bool {
    state.get::<v1::PlanNode>(node_id).is_some()
}

fn is_done(state: &DaemonState, node_id: &str) -> bool {
    state
        .internal
        .nodes
        .get(node_id)
        .is_some_and(|meta| meta.done)
}

/// Whether the lane was worked on already, so nothing says that work contains an upstream finished since.
fn shows_work(state: &DaemonState, node_id: &str) -> bool {
    let attested = state
        .internal
        .nodes
        .get(node_id)
        .is_some_and(|meta| meta.attestation.is_some());
    let reviewed = state.get::<v1::PlanNode>(node_id).is_some_and(|node| {
        node.verdict.is_some() || node.reviewed_sha.is_some() || node.review_count > 0
    });
    attested
        || reviewed
        || state.internal.pipelining.mark(node_id).is_some()
        || current_adoption(state, node_id).is_some()
        || pr_order::any_linked(state, node_id)
}

/// Whether `edge` lets its dependent launch; the contract half is `contracts::required_outputs_met`.
pub(crate) fn edge_unlocked(state: &DaemonState, edge: &v1::Edge) -> bool {
    let prerequisite = edge.prerequisite_id.as_str();
    if !is_live(state, prerequisite) || is_done(state, prerequisite) {
        return true;
    }
    let pipelining = &state.internal.pipelining;
    pipelining.mark(prerequisite).is_some()
        && pipelining.policy(&ref_id(&edge.r#ref)) == UnlockOn::CodeReady
}

/// Live `code_ready` prerequisites of `node_id` that have no row yet, each with its edges' required outputs.
fn unrecorded(state: &DaemonState, node_id: &str) -> BTreeMap<String, Vec<String>> {
    let pipelining = &state.internal.pipelining;
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if pipelining.edge_policies.is_empty() {
        return out;
    }
    let edges = &state.tables.edges;
    for key in edges.incident_edge_ids(node_id) {
        let Some(edge) = edges.get(key) else { continue };
        if edge.dependent_id == node_id
            && pipelining.policy(key) == UnlockOn::CodeReady
            && is_live(state, &edge.prerequisite_id)
            && pipelining
                .upstream(node_id, &edge.prerequisite_id)
                .is_none()
        {
            out.entry(edge.prerequisite_id.clone())
                .or_default()
                .push(edge.required_output.clone());
        }
    }
    out
}

/// The contract versions the lane is taken to be written against.
fn consumed_contracts(
    tx: &Tx,
    node_id: &str,
    outputs: &[String],
    kind: LaunchKind,
) -> Result<BTreeMap<String, u64>, Rejection> {
    let mission_id = tx
        .internal_ref()
        .nodes
        .get(node_id)
        .map(|meta| meta.mission_id.as_str())
        .unwrap_or_default();
    let mut consumed = BTreeMap::new();
    for output in outputs {
        let Some(requirement) = parse_requirement(output) else {
            continue;
        };
        let Some((name, minimum)) = requirement else {
            tracing::warn!(node = %node_id, requirement = %output,
                "malformed contract requirement has no consumed version; contract_requirement_invalid blocks the lane");
            continue;
        };
        let version = match kind {
            LaunchKind::Late => minimum,
            LaunchKind::Launch => {
                let id = contract_id(mission_id, name);
                tx.get::<v1::Contract>(&id)
                    .map(|contract| contract.version)
                    .ok_or_else(|| gate_blocked(tx.make_ref("contracts", &id, 0), 1))?
            }
        };
        let entry = consumed.entry(name.to_owned()).or_insert(version);
        *entry = version.max(*entry);
    }
    Ok(consumed)
}

/// Records a disposition for every `code_ready` prerequisite of `node_id` without one; existing rows stay as they are.
#[doc(hidden)]
pub fn record(tx: &mut Tx, node_id: &str, kind: LaunchKind) -> Result<(), Rejection> {
    let missing = unrecorded(tx.state(), node_id);
    if missing.is_empty() {
        return Ok(());
    }
    let kind = if shows_work(tx.state(), node_id) {
        LaunchKind::Late
    } else {
        kind
    };
    let mut finished_upstream = false;
    for (prerequisite_id, outputs) in missing {
        let done = is_done(tx.state(), &prerequisite_id);
        let mark = tx.internal_ref().pipelining.mark(&prerequisite_id).cloned();
        let row = match (done, mark) {
            (false, None) => continue,
            (true, None) => Upstream::AfterDone,
            (true, Some(_)) if kind == LaunchKind::Launch => Upstream::AfterDone,
            (_, Some(mark)) => {
                if done && mark.final_sha.is_none() {
                    tracing::error!(node = %node_id, prerequisite = %prerequisite_id,
                        "marked prerequisite is done without a final sha");
                    let blocking = tx.make_ref("speculative_final_sha", &prerequisite_id, 0);
                    return Err(gate_blocked(blocking, 1));
                }
                finished_upstream |= done;
                Upstream::Speculative(SpeculativeDep {
                    base_sha: mark.sha,
                    consumed_contracts: consumed_contracts(tx, node_id, &outputs, kind)?,
                    final_sha: mark.final_sha.filter(|_| done),
                    proof: None,
                    bump: None,
                    state: ReconcileState::None,
                })
            }
        };
        store::put_upstream(tx, node_id, &prerequisite_id, row)?;
    }
    if finished_upstream {
        hooks::enqueue(tx, node_id, None);
    }
    hooks::drop_foreign_baseline(tx, node_id)
}

/// How many dependents still need a node in `ids`: unfinished ones, and those whose open landing only the obligation keeps from another PR.
pub(crate) fn compaction_blockers(tx: &Tx, ids: &BTreeSet<String>) -> Result<u64, Rejection> {
    let state = tx.state();
    let pipelining = &state.internal.pipelining;
    if pipelining.is_empty() {
        return Ok(0);
    }
    let landing = crate::pr_sync::lanes_with_open_landings(tx)?;
    let unfinished = |node_id: &str| is_live(state, node_id) && !is_done(state, node_id);
    let mut blocked: BTreeSet<(&str, &str)> = BTreeSet::new();
    for (dependent, rows) in &pipelining.upstreams {
        if !unfinished(dependent) && !landing.contains(dependent) {
            continue;
        }
        for (prerequisite, row) in rows {
            if matches!(row, Upstream::Speculative(_)) && ids.contains(prerequisite) {
                blocked.insert((dependent, prerequisite));
            }
        }
    }
    for (key, policy) in &pipelining.edge_policies {
        let Some(edge) = state.tables.edges.get(key) else {
            continue;
        };
        let (dependent, prerequisite) = (&edge.dependent_id, &edge.prerequisite_id);
        if *policy == UnlockOn::CodeReady
            && ids.contains(prerequisite)
            && pipelining.mark(prerequisite).is_some()
            && pipelining.upstream(dependent, prerequisite).is_none()
            && unfinished(dependent)
        {
            blocked.insert((dependent, prerequisite));
        }
    }
    Ok(blocked.len() as u64)
}

/// Runs after the fold removed its edges: drops the rows of folded nodes and the policies of removed edges.
pub(crate) fn on_compacted(tx: &mut Tx, ids: &BTreeSet<String>) -> Result<(), Rejection> {
    let specs = &mut tx.internal().node_specs;
    for id in ids {
        specs.remove(id);
    }
    store::remove_nodes(tx, ids)?;
    let state = tx.state();
    let removed: BTreeSet<String> = state
        .internal
        .pipelining
        .edge_policies
        .keys()
        .filter(|key| !state.tables.edges.contains_key(*key))
        .cloned()
        .collect();
    store::remove_edge_policies(tx, &removed)
}
