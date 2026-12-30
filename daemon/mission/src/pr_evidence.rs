use akort_proto::v1;
use akort_proto::v1::{IssueCode, PlanNodeKind};

use crate::error::{Rejection, issue};
use crate::pipelining::UnlockOn;
use crate::plan_engine::pipelining::gate;
use crate::state::DaemonState;

/// Incoming edges whose prerequisite still exists, with their storage keys; a compacted one owes nothing.
#[doc(hidden)]
pub fn live_incoming<'a>(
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
#[doc(hidden)]
pub fn unrecorded<'a>(state: &'a DaemonState, node_id: &'a str) -> impl Iterator<Item = &'a str> {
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

#[doc(hidden)]
pub fn has_deps(state: &DaemonState, node_id: &str) -> bool {
    state.internal.pipelining.deps_of(node_id).next().is_some()
}

#[doc(hidden)]
pub fn has_obligations(state: &DaemonState, node_id: &str) -> bool {
    !state.internal.pipelining.is_empty()
        && (has_deps(state, node_id) || unrecorded(state, node_id).next().is_some())
}

/// Counts an unrecorded obligation too: `mark_done` records it only after admission.
#[doc(hidden)]
pub fn needs_local_tip(state: &DaemonState, node: &v1::PlanNode) -> bool {
    !requires_pr(node)
        && (state.internal.pipelining.mark(&node.id).is_some() || has_obligations(state, &node.id))
}

#[doc(hidden)]
pub fn linked<'a>(
    state: &'a DaemonState,
    lane_id: &str,
) -> impl Iterator<Item = &'a v1::PullRequest> {
    state
        .tables
        .prs
        .values()
        .filter(move |pr| pr.lane_id == lane_id)
}

/// The last linked PR; several PRs without a recorded order are corrupt state, refused rather than guessed.
fn last_linked<'a>(
    state: &'a DaemonState,
    lane_id: &str,
) -> Result<Option<&'a v1::PullRequest>, Rejection> {
    let order = state.internal.lane_pr_order.get(lane_id);
    if let Some(last) = order.and_then(|order| order.iter().rev().find_map(|id| state.get(id))) {
        return Ok(Some(last));
    }
    let mut linked = linked(state, lane_id);
    match (linked.next(), linked.next()) {
        (Some(_), Some(_)) => {
            tracing::error!(lane = %lane_id, "the lane has several linked PRs and no recorded order; it is blocked");
            Err(issue(IssueCode::GateBlocked))
        }
        (only, _) => Ok(only),
    }
}

/// PR/CI/attestation gating applies to `requires_pr == Some(true)`, or unset on LANE and HOTFIX nodes.
pub fn requires_pr(node: &v1::PlanNode) -> bool {
    node.requires_pr.unwrap_or_else(|| {
        matches!(
            node.kind.and_then(|raw| PlanNodeKind::try_from(raw).ok()),
            Some(PlanNodeKind::Lane | PlanNodeKind::Hotfix)
        )
    })
}

/// The lane's current PR: with speculative obligations the last one linked, else the first by storage key.
#[doc(hidden)]
pub fn current_pr<'a>(
    state: &'a DaemonState,
    lane_id: &str,
) -> Result<Option<&'a v1::PullRequest>, Rejection> {
    if gate::has_obligations(state, lane_id) {
        return last_linked(state, lane_id);
    }
    Ok(state.tables.prs.values().find(|pr| pr.lane_id == lane_id))
}

/// The linked PR whose head the node's evidence must name; `Ok(None)` only for a node judged at its local tip or without a PR.
#[doc(hidden)]
pub fn bound_pr<'a>(
    state: &'a DaemonState,
    node_id: &str,
) -> Result<Option<&'a v1::PullRequest>, Rejection> {
    let at_local_tip = state
        .get::<v1::PlanNode>(node_id)
        .is_some_and(|node| gate::needs_local_tip(state, node));
    if at_local_tip {
        Ok(None)
    } else {
        current_pr(state, node_id)
    }
}
