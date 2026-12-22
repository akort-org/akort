//! Which of a lane's linked PRs is current: the last one linked, recorded from the second link on.

use akort_proto::v1;

use super::review_gates::is_merged;
use crate::state::{DaemonState, ref_id};
use crate::storage::Tx;

fn linked<'a>(state: &'a DaemonState, lane_id: &str) -> impl Iterator<Item = &'a v1::PullRequest> {
    state
        .tables
        .prs
        .values()
        .filter(move |pr| pr.lane_id == lane_id)
}

/// Ranks PRs linked before the order was recorded; the greatest is current.
fn unordered_rank(pr: &v1::PullRequest) -> (bool, u64) {
    (!is_merged(pr), pr.number)
}

pub(super) fn current<'a>(state: &'a DaemonState, lane_id: &str) -> Option<&'a v1::PullRequest> {
    match state.internal.lane_pr_order.get(lane_id) {
        Some(order) => order.iter().rev().find_map(|id| state.get(id)),
        None => linked(state, lane_id).max_by_key(|pr| unordered_rank(pr)),
    }
}

/// Call before the row of a newly linked PR is stored.
pub(super) fn on_linked(tx: &mut Tx, lane_id: &str, pr_id: &str) {
    let state = tx.state();
    let mut order = state.internal.lane_pr_order.get(lane_id).cloned();
    let order = order.get_or_insert_with(|| {
        let mut earlier: Vec<&v1::PullRequest> = linked(state, lane_id).collect();
        earlier.sort_by_key(|pr| unordered_rank(pr));
        earlier.iter().map(|pr| ref_id(&pr.r#ref)).collect()
    });
    if order.is_empty() {
        return;
    }
    order.push(pr_id.to_owned());
    let order = std::mem::take(order);
    tx.internal()
        .lane_pr_order
        .insert(lane_id.to_owned(), order);
}

/// Call once the row of an unlinked PR is gone; a lone PR needs no order.
pub(crate) fn on_unlinked(tx: &mut Tx, lane_id: &str, pr_id: &str) {
    let Some(mut order) = tx.internal_ref().lane_pr_order.get(lane_id).cloned() else {
        return;
    };
    order.retain(|id| id != pr_id);
    let orders = &mut tx.internal().lane_pr_order;
    if order.len() < 2 {
        orders.remove(lane_id);
    } else {
        orders.insert(lane_id.to_owned(), order);
    }
}

#[cfg(test)]
#[path = "pr_order_tests.rs"]
mod tests;
