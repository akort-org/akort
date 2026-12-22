//! Which of a lane's linked PRs is current: the last one linked. An order that was not recorded is unknown, never guessed.

use akort_proto::v1;

use super::pipelining::gate;
use super::review_gates::is_merged;
use crate::state::{DaemonState, ref_id};
use crate::storage::Tx;

/// The lane has several PRs and no record of which was linked last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PrUnknown;

fn linked<'a>(state: &'a DaemonState, lane_id: &str) -> impl Iterator<Item = &'a v1::PullRequest> {
    state
        .tables
        .prs
        .values()
        .filter(move |pr| pr.lane_id == lane_id)
}

pub(super) fn any_linked(state: &DaemonState, lane_id: &str) -> bool {
    linked(state, lane_id).next().is_some()
}

pub(super) fn current<'a>(
    state: &'a DaemonState,
    lane_id: &str,
) -> Result<Option<&'a v1::PullRequest>, PrUnknown> {
    let order = state.internal.lane_pr_order.get(lane_id);
    if let Some(last) = order.and_then(|order| order.iter().rev().find_map(|id| state.get(id))) {
        return Ok(Some(last));
    }
    let mut linked = linked(state, lane_id);
    match (linked.next(), linked.next()) {
        (Some(_), Some(_)) => Err(PrUnknown),
        (only, _) => Ok(only),
    }
}

/// An order says nothing about a lane with a single PR, so none is kept there.
fn store(tx: &mut Tx, lane_id: &str, order: Vec<String>) {
    let several = linked(tx.state(), lane_id).nth(1).is_some();
    let orders = &mut tx.internal().lane_pr_order;
    if several && !order.is_empty() {
        orders.insert(lane_id.to_owned(), order);
    } else {
        orders.remove(lane_id);
    }
}

/// Call once the row of a newly linked PR is stored.
pub(super) fn on_linked(tx: &mut Tx, lane_id: &str, pr_id: &str) {
    let state = tx.state();
    let recorded = state.internal.lane_pr_order.get(lane_id).cloned();
    let mut order = recorded.unwrap_or_else(|| {
        let ids = linked(state, lane_id).map(|pr| ref_id(&pr.r#ref));
        let earlier: Vec<String> = ids.filter(|id| id != pr_id).collect();
        // The order among several earlier PRs is unknown, so only the new one is recorded.
        if earlier.len() == 1 {
            earlier
        } else {
            Vec::new()
        }
    });
    order.push(pr_id.to_owned());
    store(tx, lane_id, order);
}

/// Linking a PR again is the explicit choice of a lane whose current PR is unknown; else it changes nothing.
pub(super) fn on_relinked(tx: &mut Tx, lane_id: &str, pr_id: &str) {
    let state = tx.state();
    if gate::has_obligations(state, lane_id) && current(state, lane_id).is_err() {
        store(tx, lane_id, vec![pr_id.to_owned()]);
    }
}

/// Call once the row of an unlinked PR is gone.
pub(crate) fn on_unlinked(tx: &mut Tx, lane_id: &str, pr_id: &str) {
    let Some(mut order) = tx.internal_ref().lane_pr_order.get(lane_id).cloned() else {
        return;
    };
    order.retain(|id| id != pr_id);
    store(tx, lane_id, order);
}

/// Call with the lane's first speculative obligation: its only unmerged PR is the follow-up of the merged ones.
pub(super) fn on_obliged(tx: &mut Tx, lane_id: &str) {
    if current(tx.state(), lane_id).is_ok() {
        return;
    }
    let open = linked(tx.state(), lane_id).filter(|pr| !is_merged(pr));
    let open: Vec<String> = open.map(|pr| ref_id(&pr.r#ref)).collect();
    if open.len() == 1 {
        store(tx, lane_id, open);
    } else {
        tracing::warn!(lane = %lane_id, open = open.len(), "several linked PRs and no recorded order; link the PR that lands the lane again");
    }
}

#[cfg(test)]
#[path = "pr_order_tests.rs"]
mod tests;
