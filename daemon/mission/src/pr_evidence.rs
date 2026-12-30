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

/// Kind and `reason_code` of the refusal of a lane whose linked PRs have no usable order.
pub const PR_ORDER_CORRUPT: &str = "lane_pr_order_corrupt";

/// The lane's linked PR ids, oldest link first. Several PRs need a recorded order naming each exactly once, fewer need none, else the lane is refused; a removed node has no order.
#[doc(hidden)]
pub fn link_order<'a>(state: &'a DaemonState, lane_id: &str) -> Result<Vec<&'a str>, Rejection> {
    let prs = state.tables.prs.iter();
    let held: Vec<&str> = prs
        .filter(|(_, pr)| pr.lane_id == lane_id)
        .map(|(id, _)| id.as_str())
        .collect();
    let order = state.internal.lane_pr_order.get(lane_id);
    let intact = match order {
        None => held.len() < 2 || state.get::<v1::PlanNode>(lane_id).is_none(),
        Some(order) => {
            held.len() > 1
                && order.len() == held.len()
                && held.iter().all(|id| order.iter().any(|named| named == id))
        }
    };
    if !intact {
        tracing::error!(lane = %lane_id, ?held, ?order, "the recorded order of the lane's linked PRs is corrupt; the lane is blocked");
        return Err(issue(IssueCode::GateBlocked));
    }
    Ok(order.map_or(held, |order| order.iter().map(String::as_str).collect()))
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
    let order = link_order(state, lane_id)?;
    let current = if gate::has_obligations(state, lane_id) {
        order.last()
    } else {
        order.iter().min()
    };
    Ok(current.and_then(|id| state.get(id)))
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
