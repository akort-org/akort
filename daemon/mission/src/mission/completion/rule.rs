//! When an agent has nothing left to do: pure reads, and the one place that turns the answer into `Done`.

use std::collections::BTreeMap;

use akort_proto::v1;
use akort_proto::v1::AgentState;
use sha2::Digest;

use crate::error::Rejection;
use crate::mission::owner_recovery::agent_dispatch_held;
pub(in crate::mission) use crate::mission::start_gate::has_ended;
use crate::mission::{control, delivery, watchers};
use crate::state::{DaemonState, TurnEnd, agent_state, ref_id};
use crate::storage::Tx;

/// The children of every agent that has some.
pub(in crate::mission) type Children = BTreeMap<String, Vec<String>>;

pub(in crate::mission) fn children(state: &DaemonState) -> Children {
    let mut children = Children::new();
    for (agent_id, agent) in state.rows::<v1::Agent>() {
        if let Some(parent_id) = &agent.parent_id {
            let siblings = children.entry(parent_id.clone()).or_default();
            siblings.push(agent_id.clone());
        }
    }
    children
}

/// The agent that hears of this one's ending; `None` for a root.
pub(in crate::mission) fn parent_of(state: &DaemonState, agent_id: &str) -> Option<String> {
    let parent_id = state.get::<v1::Agent>(agent_id)?.parent_id.as_ref()?;
    let known = state.get::<v1::Agent>(parent_id).is_some();
    known.then(|| parent_id.clone())
}

/// Only these are ended by the daemon; a root waits for its owner whatever its turn did.
pub(super) fn is_live_child(tx: &Tx, agent_id: &str) -> bool {
    !has_ended(tx, agent_id) && parent_of(tx.state(), agent_id).is_some()
}

pub(super) fn turn_open(tx: &Tx, agent_id: &str) -> bool {
    let meta = tx.internal_ref().agents.get(agent_id);
    meta.is_some_and(|meta| !meta.turn_settled || meta.active_attempt.is_some())
}

/// How the agent's current turn ended; an end recorded for another turn or generation says nothing.
pub(super) fn current_end<'t>(tx: &'t Tx, agent_id: &str) -> Option<&'t TurnEnd> {
    let meta = tx.internal_ref().agents.get(agent_id)?;
    meta.last_turn_end
        .as_ref()
        .filter(|end| end.turn_id == meta.turn_id && end.turn_generation == meta.turn_generation)
}

/// Whether something will still run this agent. A held queue item will not: it waits for a person.
pub fn has_continuation(tx: &Tx, agent_id: &str) -> Result<bool, Rejection> {
    let Some(meta) = tx.internal_ref().agents.get(agent_id) else {
        return Ok(false);
    };
    let mut requests = tx.rows::<v1::OwnerRequest>().values();
    if !meta.system_inbox.is_empty()
        || meta.pending_route.is_some()
        || meta.spawn_route.is_some()
        || delivery::has_waiting_items(tx, agent_id)
        || requests.any(|request| request.source_id == agent_id && request.resolution.is_none())
    {
        return Ok(true);
    }
    Ok(agent_dispatch_held(tx, agent_id)? || crate::handoff::queued_work(tx, agent_id)?)
}

/// Whether this agent itself still works, its children left out.
pub(in crate::mission) fn works(tx: &Tx, agent_id: &str) -> Result<bool, Rejection> {
    Ok(!has_ended(tx, agent_id)
        && !watchers::is_watcher_agent(tx.state(), agent_id)
        && (turn_open(tx, agent_id) || has_continuation(tx, agent_id)?))
}

/// Whether this agent or a child still works. An ended agent is not busy, whatever it kept or runs below it.
pub fn busy(tx: &Tx, agent_id: &str) -> Result<bool, Rejection> {
    busy_among(tx, &children(tx.state()), agent_id)
}

fn busy_among(tx: &Tx, children: &Children, agent_id: &str) -> Result<bool, Rejection> {
    if has_ended(tx, agent_id) || watchers::is_watcher_agent(tx.state(), agent_id) {
        return Ok(false);
    }
    Ok(works(tx, agent_id)? || has_busy_child(tx, children, agent_id)?)
}

fn has_busy_child(tx: &Tx, children: &Children, agent_id: &str) -> Result<bool, Rejection> {
    for child_id in children.get(agent_id).into_iter().flatten() {
        if busy_among(tx, children, child_id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Everything the completion rule asks except the stage checks.
fn is_quiet(tx: &Tx, children: &Children, agent_id: &str) -> Result<bool, Rejection> {
    let state = tx.get::<v1::Agent>(agent_id).and_then(agent_state);
    let idle = matches!(state, Some(AgentState::Waiting | AgentState::Running))
        && is_live_child(tx, agent_id)
        && !watchers::is_watcher_agent(tx.state(), agent_id)
        && !turn_open(tx, agent_id)
        && current_end(tx, agent_id).is_some_and(|end| end.completed);
    Ok(idle && !has_continuation(tx, agent_id)? && !has_busy_child(tx, children, agent_id)?)
}

/// Applies the completion rule; `true` when the agent became `Done`. With unmet checks it is nudged once, then stays
/// `Waiting` and its parent is told once per state of those checks.
pub(super) fn complete(
    tx: &mut Tx,
    children: &Children,
    agent_id: &str,
) -> Result<bool, Rejection> {
    if !is_quiet(tx, children, agent_id)? {
        return Ok(false);
    }
    let unmet = control::unmet_required_stages(tx.state(), agent_id);
    if unmet.is_empty() {
        super::finish(tx, agent_id, AgentState::Done, None)?;
        return Ok(true);
    }
    if !control::nudge_unmet(tx, agent_id)? {
        let key = format!("checks_unmet:{agent_id}:{}", unmet_state(tx, agent_id));
        let what = format!(
            "ended its turn, but required stage checks are still unmet in: {}. It waits; message it, or waive them",
            unmet.join(", ")
        );
        super::report_once(tx, agent_id, &key, &what)?;
    }
    Ok(false)
}

/// Names the unmet checks at their revisions, so a changed state is reported again.
fn unmet_state(tx: &Tx, agent_id: &str) -> String {
    let mut hasher = sha2::Sha256::new();
    for blocker in control::stage_blockers(tx.state(), tx.env, agent_id) {
        let revision = crate::ledger::revision(&blocker.blocking);
        hasher.update(format!("{}@{revision}\0", ref_id(&blocker.blocking)).as_bytes());
    }
    hex::encode(hasher.finalize())[..16].to_owned()
}
