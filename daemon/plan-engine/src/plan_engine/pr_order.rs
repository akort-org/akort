//! Which of a lane's linked PRs is current: the last one linked.

use crate::error::Rejection;
use crate::pr_evidence::{link_order, linked};
use crate::state::DaemonState;
use crate::storage::Tx;

pub(super) fn any_linked(state: &DaemonState, lane_id: &str) -> bool {
    linked(state, lane_id).next().is_some()
}

fn owned_order(tx: &Tx, lane_id: &str) -> Result<Vec<String>, Rejection> {
    let order = link_order(tx.state(), lane_id)?;
    Ok(order.into_iter().map(str::to_owned).collect())
}

/// An order says nothing about a lane with a single PR, so none is kept there.
fn store(tx: &mut Tx, lane_id: &str, order: Vec<String>) {
    let orders = &mut tx.internal().lane_pr_order;
    if order.len() > 1 {
        orders.insert(lane_id.to_owned(), order);
    } else {
        orders.remove(lane_id);
    }
}

/// Call before the row of a linked PR is stored; linking one again keeps its place.
pub(super) fn on_linked(tx: &mut Tx, lane_id: &str, pr_id: &str) -> Result<(), Rejection> {
    let mut order = owned_order(tx, lane_id)?;
    if !order.iter().any(|id| id == pr_id) {
        order.push(pr_id.to_owned());
        store(tx, lane_id, order);
    }
    Ok(())
}

/// Call before the row of an unlinked PR is removed.
pub(crate) fn on_unlinked(tx: &mut Tx, lane_id: &str, pr_id: &str) -> Result<(), Rejection> {
    let mut order = owned_order(tx, lane_id)?;
    // Nothing is recorded for a lone PR or a removed node.
    if tx.internal_ref().lane_pr_order.contains_key(lane_id) {
        order.retain(|id| id != pr_id);
        store(tx, lane_id, order);
    }
    Ok(())
}
