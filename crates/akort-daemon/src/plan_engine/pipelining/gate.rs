//! Landing side: blockers for unsettled obligations, and the head a completion binds to.

use akort_proto::v1;
use akort_proto::v1::Verdict;

use super::command::TipAdmission;
use super::{ContractBump, Locator, ReconcileState, RepoBinding, SpeculativeDep, UnlockOn, locate};
use crate::error::{Rejection, gate_blocked, revision_conflict};
use crate::plan_engine::contracts::contract_id;
use crate::plan_engine::review_gates::{
    REVIEW_MISSING_OR_STALE, VERIFICATION_MISSING, blocker, current_attestation, lane_pr, node_ref,
    requires_pr,
};
use crate::plan_engine::verify::default_baseline;
use crate::state::DaemonState;
use crate::storage::Tx;

pub const DISPOSITION_MISSING: &str = "speculative_disposition_missing";
pub const MOVE_IN_PROGRESS: &str = "speculative_move_in_progress";
pub const NEEDS_RECONCILE: &str = "speculative_needs_reconcile";
pub const RECONCILE_PENDING: &str = "speculative_reconcile_pending";
pub const CONTRACT_BUMPED: &str = "speculative_contract_bumped";
pub const LINEAGE_UNPROVEN: &str = "speculative_lineage_unproven";
pub const LOCAL_TIP_UNRESOLVED: &str = "local_tip_unresolved";
pub const LOCAL_TIP_MOVED: &str = "local_tip_moved";

/// Incoming edges whose prerequisite still exists, with their storage keys; a compacted one owes nothing.
fn live_incoming<'a>(
    state: &'a DaemonState,
    node_id: &'a str,
) -> impl Iterator<Item = (&'a str, &'a v1::Edge)> {
    let edges = &state.tables.edges;
    edges
        .incident_edge_ids(node_id)
        .filter_map(|key| Some((key, edges.get(key)?)))
        .filter(move |(_, edge)| {
            edge.dependent_id == node_id
                && state.get::<v1::PlanNode>(&edge.prerequisite_id).is_some()
        })
}

/// Prerequisites behind a `code_ready` edge that have no recorded disposition.
fn unrecorded<'a>(state: &'a DaemonState, node_id: &'a str) -> impl Iterator<Item = &'a str> {
    let pipelining = &state.internal.pipelining;
    live_incoming(state, node_id)
        .filter(move |(key, edge)| {
            pipelining.policy(key) == UnlockOn::CodeReady
                && pipelining
                    .upstream(node_id, &edge.prerequisite_id)
                    .is_none()
        })
        .map(|(_, edge)| edge.prerequisite_id.as_str())
}

pub(super) fn has_deps(state: &DaemonState, node_id: &str) -> bool {
    state.internal.pipelining.deps_of(node_id).next().is_some()
}

pub(crate) fn has_obligations(state: &DaemonState, node_id: &str) -> bool {
    !state.internal.pipelining.is_empty()
        && (has_deps(state, node_id) || unrecorded(state, node_id).next().is_some())
}

/// Counts an unrecorded obligation too: `mark_done` records it only after admission.
pub(crate) fn needs_local_tip(state: &DaemonState, node: &v1::PlanNode) -> bool {
    !requires_pr(node)
        && (state.internal.pipelining.mark(&node.id).is_some() || has_obligations(state, &node.id))
}

/// H: the linked PR's head for a PR node, `None` until the forge sync observes it; else the head of the passing attestation.
pub(crate) fn evidence_head<'a>(state: &'a DaemonState, node: &v1::PlanNode) -> Option<&'a str> {
    if requires_pr(node) {
        return lane_pr(state, &node.id)
            .map(|pr| pr.head_sha.as_str())
            .filter(|head| !head.is_empty());
    }
    state
        .internal
        .nodes
        .get(&node.id)?
        .attestation
        .as_ref()
        .filter(|attestation| attestation.passed == Some(true))
        .map(|attestation| attestation.head_sha.as_str())
}

/// Consumed contracts published at a higher version than the lane took or last acknowledged.
pub(crate) fn live_bumps(
    state: &DaemonState,
    node_id: &str,
    dep: &SpeculativeDep,
) -> Vec<ContractBump> {
    let mission_id = state
        .internal
        .nodes
        .get(node_id)
        .map_or("", |meta| meta.mission_id.as_str());
    dep.consumed_contracts
        .iter()
        .filter_map(|(name, &consumed)| {
            let published = state
                .get::<v1::Contract>(&contract_id(mission_id, name))?
                .version;
            (published > consumed).then(|| ContractBump {
                name: name.clone(),
                consumed,
                published,
            })
        })
        .collect()
}

/// `awaited`: the core already blocks on this prerequisite as `prerequisite_unmet`.
fn unsettled(dep: &SpeculativeDep, head: Option<&str>, awaited: bool) -> Option<&'static str> {
    match &dep.state {
        ReconcileState::NeedsReconcile(_) => Some(NEEDS_RECONCILE),
        ReconcileState::None if dep.final_sha.is_none() && awaited => None,
        ReconcileState::None => Some(RECONCILE_PENDING),
        ReconcileState::Clean | ReconcileState::Reconciled { .. } => {
            let proven = dep.proof.as_ref().is_some_and(|proof| {
                Some(&proof.upstream_sha) == dep.final_sha.as_ref()
                    && Some(proof.tip.as_str()) == head
            });
            (!proven).then_some(LINEAGE_UNPROVEN)
        }
    }
}

/// A passing attestation measured against its own head saw no change of the lane, whatever order it was taken and
/// the obligation recorded in; only a lane whose baseline in force is that commit may be empty.
fn measured_against_itself(state: &DaemonState, node_id: &str) -> bool {
    current_attestation(state, node_id).is_some_and(|attestation| {
        attestation.baseline_id == attestation.head_sha
            && default_baseline(state, node_id).as_ref() != Some(&attestation.head_sha)
    })
}

/// Whether the gate refuses the lane's passing attestation whatever else holds; an ordinary lane is not judged here.
pub(crate) fn refuses_evidence(state: &DaemonState, node_id: &str) -> bool {
    has_obligations(state, node_id)
        && (current_attestation(state, node_id).is_none()
            || measured_against_itself(state, node_id))
}

/// Everything speculation adds to the gate core; empty for a node without obligations or a mark.
pub fn blockers(state: &DaemonState, env: &str, node_id: &str) -> Vec<v1::Blocker> {
    let pipelining = &state.internal.pipelining;
    if pipelining.is_empty() {
        return Vec::new();
    }
    let Some(node) = state.get::<v1::PlanNode>(node_id) else {
        return Vec::new();
    };
    let block = |on: &str, reason: &str| blocker(env, node_id, node_ref(env, on), reason);
    let mut out: Vec<v1::Blocker> = unrecorded(state, node_id)
        .map(|prerequisite_id| block(prerequisite_id, DISPOSITION_MISSING))
        .collect();
    if pipelining.moves.contains_key(node_id) {
        out.push(block(node_id, MOVE_IN_PROGRESS));
    }
    let head = evidence_head(state, node);
    for (prerequisite_id, dep) in pipelining.deps_of(node_id) {
        let done = state
            .internal
            .nodes
            .get(prerequisite_id)
            .is_some_and(|meta| meta.done);
        let awaited = !done
            && live_incoming(state, node_id)
                .any(|(_, edge)| edge.prerequisite_id == prerequisite_id);
        if let Some(reason) = unsettled(dep, head, awaited) {
            out.push(block(prerequisite_id, reason));
        }
        if !live_bumps(state, node_id, dep).is_empty() {
            out.push(block(prerequisite_id, CONTRACT_BUMPED));
        }
    }
    if has_obligations(state, node_id) && measured_against_itself(state, node_id) {
        out.push(block(node_id, VERIFICATION_MISSING));
    }
    let speculative = has_deps(state, node_id);
    if requires_pr(node) || !(speculative || pipelining.mark(node_id).is_some()) {
        return out;
    }
    if current_attestation(state, node_id).is_none() {
        out.push(block(node_id, VERIFICATION_MISSING));
    }
    let at_head = head.is_some() && node.reviewed_sha.as_deref() == head;
    let reviewed = if speculative {
        at_head && node.verdict == Some(Verdict::Approve as i32)
    } else {
        at_head || node.verdict.is_none()
    };
    if !reviewed {
        out.push(block(node_id, REVIEW_MISSING_OR_STALE));
    }
    out
}

/// F1 of a node whose blockers have all passed; `None` when nothing depends on knowing it.
pub(crate) fn completion_head(
    tx: &Tx,
    node: &v1::PlanNode,
    tip: &TipAdmission,
) -> Result<Option<String>, Rejection> {
    let state = tx.state();
    if state.internal.pipelining.is_empty() {
        return Ok(None);
    }
    let head = evidence_head(state, node);
    if requires_pr(node) {
        return Ok(head.map(str::to_owned));
    }
    if !needs_local_tip(state, node) {
        return Ok(None);
    }
    let repo = RepoBinding::current(tx, &node.id)?;
    let locator = locate::locator(state, node);
    match bind_tip(tip, repo.as_ref(), locator.as_ref(), head) {
        Ok(sha) => Ok(Some(sha.to_owned())),
        Err(Unbound::Stale) => Err(revision_conflict(node.revision)),
        Err(Unbound::Blocked(kind)) => {
            tracing::warn!(node = %node.id, kind, ?tip, evidence_head = ?head,
                "completion refused: the local tip is not the evidence head");
            Err(gate_blocked(tx.make_ref(kind, &node.id, node.revision), 1))
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Unbound {
    /// Read through a binding or locator that is not the current one, or not read at all: retry.
    Stale,
    Blocked(&'static str),
}

/// The admitted tip, if it was read where the lane lives now and is the commit the evidence covers.
fn bind_tip<'t>(
    admission: &'t TipAdmission,
    current_repo: Option<&RepoBinding>,
    current_locator: Option<&Locator>,
    head: Option<&str>,
) -> Result<&'t str, Unbound> {
    if !admission.is_current(current_repo, current_locator) {
        return Err(Unbound::Stale);
    }
    match admission {
        TipAdmission::NotNeeded => Err(Unbound::Stale),
        TipAdmission::Unresolved { .. } => Err(Unbound::Blocked(LOCAL_TIP_UNRESOLVED)),
        TipAdmission::Tip { tip, .. } if Some(tip.as_str()) != head => {
            Err(Unbound::Blocked(LOCAL_TIP_MOVED))
        }
        TipAdmission::Tip { tip, .. } => Ok(tip),
    }
}

#[cfg(test)]
#[path = "gate_tests.rs"]
mod tests;
