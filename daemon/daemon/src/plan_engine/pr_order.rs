//! Which of a lane's linked PRs is current: the last one linked. An order that was not recorded is unknown, never guessed.

use super::pipelining::gate;
pub(crate) use crate::pr_evidence::{PrUnknown, current, linked};
use crate::state::{DaemonState, ref_id};
use crate::storage::Tx;

pub(super) fn any_linked(state: &DaemonState, lane_id: &str) -> bool {
    linked(state, lane_id).next().is_some()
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

#[cfg(test)]
#[path = "pr_order_tests.rs"]
mod tests;
