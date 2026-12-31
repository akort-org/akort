//! Who may hold or await a lease, and what becomes of the leases and waiters of a holder that no longer may.

use std::collections::BTreeSet;

use akort_daemon_kernel::ledger::is_node_archived;
use akort_daemon_kernel::session::SESSION_PROCESS_PREFIX;
use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode, LeasePhase};
use rusqlite::{OptionalExtension, params};

use super::{give_back, holder_agents, holder_processes, is_revoking, promote_waiters, revocation};
use crate::error::{Rejection, issue};
use crate::state::{DaemonState, agent_state, ref_id};
use crate::storage::Tx;

const LANE_ENDED_REASON: &str = "its implementer has ended; message it first, or use phase verify";

/// States of a linked host's dispatch after which it runs nothing more (`dispatch_worktrees.state`).
const ENDED_DISPATCH: [&str; 5] = ["returned", "no_change", "cancelled", "expired", "failed"];

/// Why `agent_id` may hold nothing; `None` for a live agent.
fn agent_refusal(state: &DaemonState, agent_id: &str) -> Option<&'static str> {
    let Some(agent) = state.get::<v1::Agent>(agent_id) else {
        return Some("this agent does not exist");
    };
    match agent_state(agent) {
        Some(AgentState::Done) => return Some("this agent has finished; message it first"),
        Some(AgentState::Failed) => return Some("this agent has failed; message it first"),
        Some(AgentState::Stopped) => return Some("this agent is stopped; resume it first"),
        _ => {}
    }
    let stopping = state
        .internal
        .agents
        .get(agent_id)
        .is_some_and(|meta| meta.explicit_stop);
    stopping.then_some("this agent is being stopped")
}

fn lane_done(state: &DaemonState, node_id: &str) -> bool {
    let meta = state.internal.nodes.get(node_id);
    meta.is_some_and(|meta| meta.done)
}

/// Whether an agent or a lane may hold or await a lease in `phase`; `Err` says why not. A linked host's dispatch
/// is not in the state and so is refused here: see [`holder_refusal`].
pub fn eligible(state: &DaemonState, holder_id: &str, phase: Option<i32>) -> Result<(), String> {
    if state.get::<v1::Agent>(holder_id).is_some() {
        return agent_refusal(state, holder_id).map_or(Ok(()), |why| Err(why.to_owned()));
    }
    let Some(node) = state.get::<v1::PlanNode>(holder_id) else {
        return Err(format!("no agent or lane has the id {holder_id}"));
    };
    if lane_done(state, holder_id) {
        return Err("this lane is done".to_owned());
    }
    let checks = [LeasePhase::Verify as i32, LeasePhase::Gate as i32];
    let outlives_owner = phase.is_some_and(|phase| checks.contains(&phase));
    if outlives_owner || node.owner.is_empty() || agent_refusal(state, &node.owner).is_none() {
        return Ok(());
    }
    Err(LANE_ENDED_REASON.to_owned())
}

/// The state of the linked host's dispatch `holder_id` names; `None` when it names an agent, a lane or nothing.
fn dispatch_state(tx: &Tx, holder_id: &str) -> Result<Option<String>, Rejection> {
    let known =
        tx.get::<v1::Agent>(holder_id).is_some() || tx.get::<v1::PlanNode>(holder_id).is_some();
    if known {
        return Ok(None);
    }
    tx.sql
        .query_row(
            "SELECT state FROM dispatch_worktrees WHERE dispatch_id = ?1",
            params![holder_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))
}

/// Why `holder_id` may not acquire or await a lease in `phase`; `None` = it may. Adds what only the ledger knows to
/// [`eligible`]: archived lanes and linked hosts' dispatches.
pub fn holder_refusal(
    tx: &Tx,
    holder_id: &str,
    phase: Option<i32>,
) -> Result<Option<String>, Rejection> {
    if is_node_archived(tx.sql, holder_id)? {
        return Ok(Some("this lane is archived".to_owned()));
    }
    if let Some(dispatch) = dispatch_state(tx, holder_id)? {
        let ended = ENDED_DISPATCH.contains(&dispatch.as_str());
        return Ok(ended.then(|| format!("this dispatch has ended ({dispatch})")));
    }
    Ok(eligible(tx.state(), holder_id, phase).err())
}

/// Removes `waiter` if its holder may no longer wait in the waiter's own phase; `true` if it did.
pub(super) fn remove_refused(tx: &mut Tx, waiter: &v1::Waiter) -> Result<bool, Rejection> {
    let Some(reason) = holder_refusal(tx, &waiter.holder_id, waiter.phase)? else {
        return Ok(false);
    };
    let waiter_id = ref_id(&waiter.r#ref);
    tx.remove::<v1::Waiter>(&waiter_id);
    tracing::info!(
        %waiter_id,
        holder_id = %waiter.holder_id,
        resource_key = %waiter.resource_key,
        %reason,
        "removed a lease waiter whose holder may no longer wait"
    );
    Ok(true)
}

/// Ends the leases and waiters `agent_id` and its lanes may no longer have. Step 4 of `completion::finish`, after the
/// new state is written; does nothing for an agent that holds nothing or is live.
pub fn end_holder(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    let lanes = tx.rows::<v1::PlanNode>().iter();
    let holders: BTreeSet<String> = lanes
        .filter(|(_, node)| node.owner == agent_id)
        .map(|(node_id, _)| node_id.clone())
        .chain(std::iter::once(agent_id.to_owned()))
        .collect();
    end_ineligible(tx, |holder_id| holders.contains(holder_id))
}

/// Boot and every maintenance tick: the same for every holder of this host.
pub fn sweep_holders(tx: &mut Tx) -> Result<(), Rejection> {
    end_ineligible(tx, |_| true)
}

/// Waiters of every resource go first, so no lease that ends here is granted to one of them.
fn end_ineligible(tx: &mut Tx, ours: impl Fn(&str) -> bool) -> Result<(), Rejection> {
    let waiters: Vec<v1::Waiter> = tx
        .rows::<v1::Waiter>()
        .values()
        .filter(|waiter| waiter.environment_id == tx.env && ours(&waiter.holder_id))
        .cloned()
        .collect();
    let leases: Vec<v1::Lease> = tx
        .rows::<v1::Lease>()
        .values()
        .filter(|lease| lease.environment_id == tx.env && ours(&lease.holder_id))
        .cloned()
        .collect();
    let mut resources = BTreeSet::new();
    for waiter in &waiters {
        remove_refused(tx, waiter)?;
        resources.insert(waiter.resource_key.clone());
    }
    for lease in &leases {
        end_lease_if_ineligible(tx, lease)?;
    }
    for resource_key in &resources {
        promote_waiters(tx, resource_key)?;
    }
    Ok(())
}

fn end_lease_if_ineligible(tx: &mut Tx, lease: &v1::Lease) -> Result<(), Rejection> {
    let lease_id = ref_id(&lease.r#ref);
    let holder_id = lease.holder_id.as_str();
    if let Some(state) = dispatch_state(tx, holder_id)? {
        // No agent means no roster and no release proof: a revocation would wait for the Owner forever.
        if ENDED_DISPATCH.contains(&state.as_str()) {
            tracing::warn!(
                code = "lease_of_ended_dispatch",
                %lease_id,
                dispatch_id = %holder_id,
                %state,
                "a linked host's dispatch has ended but still holds a lease"
            );
        }
        return Ok(());
    }
    let Some(reason) = holder_refusal(tx, holder_id, lease.phase)? else {
        return Ok(());
    };
    if let Some(owner) = live_owner_of_done_lane(tx, holder_id)? {
        tracing::warn!(
            code = "lease_of_done_lane",
            %lease_id,
            node_id = %holder_id,
            %owner,
            "a done lane still holds a lease; it ends with its owner"
        );
        return Ok(());
    }
    if is_revoking(lease) {
        revocation::rearm_revocation(tx, lease)?;
        return Ok(());
    }
    if only_warm_sessions(tx.state(), holder_id) {
        return give_back(tx, lease);
    }
    revocation::begin_revocation(tx, &lease_id, &reason)
}

/// Revoking the lease of a lane that a merge marked done would kill the session of an owner that still works.
fn live_owner_of_done_lane(tx: &Tx, node_id: &str) -> Result<Option<String>, Rejection> {
    let state = tx.state();
    if !lane_done(state, node_id) || is_node_archived(tx.sql, node_id)? {
        return Ok(None);
    }
    let owner = state.get::<v1::PlanNode>(node_id).map(|node| &node.owner);
    Ok(owner
        .filter(|owner| agent_refusal(state, owner).is_none())
        .cloned())
}

/// The holder's agent is `Done` and every process row behind the holder is a harness session's own.
fn only_warm_sessions(state: &DaemonState, holder_id: &str) -> bool {
    let done = holder_agents(state, holder_id).iter().any(|agent_id| {
        let agent = state.get::<v1::Agent>(agent_id);
        agent.and_then(agent_state) == Some(AgentState::Done)
    });
    done && holder_processes(state, holder_id)
        .iter()
        .all(|process| ref_id(&process.r#ref).starts_with(SESSION_PROCESS_PREFIX))
}

#[cfg(test)]
mod tests;
