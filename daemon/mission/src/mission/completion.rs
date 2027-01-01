//! How an agent ends and what brings it back: the one writer of `Done`, `Failed` and `Stopped`, and its hooks.

use akort_daemon_kernel::redact::redact_bearers;
use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};

use super::{
    ask, blockers, checkout, child_results, delivery, refresh_mission, set_agent_state,
    truncate_utf8, watchers, waves,
};
use crate::error::{Rejection, issue};
use crate::ledger::{bump, mission_of_agent, revision};
use crate::process::holders::end_holder;
use crate::state::{TurnEnd, agent_state};
use crate::storage::Tx;

pub(super) mod rule;

pub use rule::{busy, has_continuation};

/// Who brings work to an agent that has ended; a system notice never reopens a `Failed` one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// A message or restart from a person or an agent.
    Message,
    /// A notice or restart of the daemon itself.
    System,
}

/// How a delivery ended without a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryEnd {
    /// The Send was refused or provably never ran.
    Refused { reason: String },
    /// The agent's turn or pin had moved on before the Send or restart started.
    Stale,
    /// A wake whose notices no longer applied.
    NothingToSay,
    /// The restart failed and is not retried.
    RestartFailed { reason: String },
}

/// The only writer of `Done`, `Failed` and `Stopped`; any other state is refused. Ending an agent twice in the same
/// state changes nothing. Its steps can start other agents, so each one reads the state again.
pub fn finish(
    tx: &mut Tx,
    agent_id: &str,
    state: AgentState,
    reason: Option<String>,
) -> Result<Option<u64>, Rejection> {
    if !waves::is_terminal(Some(state)) {
        tracing::error!(%agent_id, ?state, "finish called with a state that does not end an agent");
        return Err(issue(IssueCode::Unsupported));
    }
    let Some(mut agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(None);
    };
    let before = agent_state(&agent);
    if before == Some(state) && agent.overlay.is_none() {
        return Ok(Some(revision(&agent.r#ref)));
    }
    agent.state = Some(state as i32);
    agent.overlay = None;
    let rev = bump(&mut agent.r#ref);
    tx.put(agent);
    // Only a stale overlay went; the ending itself was recorded when it happened.
    if before == Some(state) {
        return Ok(Some(rev));
    }
    child_results::record(tx, agent_id, state, clean_reason(reason))?;
    let now_ms = tx.now.timestamp_millis();
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.ended_at_ms = Some(now_ms);
    }
    // Before any step that can start another agent. Not for `Done`: the results of a wave that fires would reopen it.
    if state != AgentState::Done {
        waves::seal_own_waves(tx, agent_id)?;
    }
    ask::withdraw_requests(tx, agent_id)?;
    ask::reroute_from(tx, agent_id)?;
    end_holder(tx, agent_id)?;
    waves::on_member_terminal(tx, agent_id)?;
    child_results::route_direct(tx, agent_id)?;
    if before == Some(AgentState::Running) {
        blockers::capacity_freed(tx, agent_id);
    }
    if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
        refresh_mission(tx, &mission_id);
    }
    Ok(tx
        .get::<v1::Agent>(agent_id)
        .map(|agent| revision(&agent.r#ref)))
}

/// Brings an ended agent back for new work. `false` when a `System` cause leaves a `Failed` agent ended: the caller
/// may leave it a notice but must not start it. A `Stopped` agent stays stopped; only a resume or restart lifts that.
pub fn reopen(tx: &mut Tx, agent_id: &str, cause: Cause) -> Result<bool, Rejection> {
    // Before the state is looked at: an agent that only waits, or is stopped, can have a failed worktree too.
    checkout::ask_again(tx, agent_id, cause);
    let state = tx.get::<v1::Agent>(agent_id).and_then(agent_state);
    match (state, cause) {
        (Some(AgentState::Failed), Cause::System) => return Ok(false),
        (Some(AgentState::Done), _) | (Some(AgentState::Failed), Cause::Message) => {}
        _ => return Ok(true),
    }
    set_agent_state(tx, agent_id, AgentState::Waiting)?;
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.ended_at_ms = None;
    }
    waves::on_member_reopened(tx, agent_id);
    if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
        refresh_mission(tx, &mission_id);
    }
    Ok(true)
}

/// Decides what follows a settled turn, after its attempt is cleared.
pub fn on_attempt_settled(tx: &mut Tx, agent_id: &str, end: TurnEnd) -> Result<(), Rejection> {
    // Another user of the folder may have waited for this turn, see `checkout::claim_gate`.
    if checkout::uses_checkout(tx.state(), agent_id) {
        tx.wake_outbox();
    }
    let end = TurnEnd {
        reason: clean_reason(end.reason),
        ..end
    };
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.last_turn_end = Some(end.clone());
    }
    // Both can create a continuation, so they come before it is looked for.
    waves::seal_own_waves(tx, agent_id)?;
    ask::remind_unanswered(tx, agent_id)?;
    if !rule::is_live_child(tx, agent_id)
        || rule::current_end(tx, agent_id) != Some(&end)
        || has_continuation(tx, agent_id)?
    {
        return Ok(());
    }
    match end.completed {
        true => apply_rule(tx, agent_id),
        false => fail(tx, agent_id, end.reason),
    }
}

/// Decides what follows a Send or restart that ended without a turn; `intent_key` tells a system wake from a message.
pub fn on_delivery_ended(
    tx: &mut Tx,
    agent_id: &str,
    intent_key: &str,
    outcome: DeliveryEnd,
) -> Result<(), Rejection> {
    waves::owe_inbox_a_retry(tx, agent_id)?;
    let refusal = match outcome {
        DeliveryEnd::Refused { reason } | DeliveryEnd::RestartFailed { reason } => {
            Some(clean_reason(Some(reason)))
        }
        DeliveryEnd::Stale | DeliveryEnd::NothingToSay => None,
    };
    let wake = waves::is_wake_send(intent_key);
    if wake && let Some(reason) = &refusal {
        report_refused_wake(tx, agent_id, reason.as_deref())?;
    }
    if !rule::is_live_child(tx, agent_id)
        || rule::turn_open(tx, agent_id)
        || has_continuation(tx, agent_id)?
    {
        return Ok(());
    }
    match refusal {
        // A failed wake never fails the agent: `wake_if_idle` would skip it for good.
        Some(reason) if !wake => fail(tx, agent_id, reason),
        _ => apply_rule(tx, agent_id),
    }
}

/// Completes every `Waiting` child whose completion no event triggered; answers how many there were.
pub fn backstop(tx: &mut Tx) -> Result<usize, Rejection> {
    let children = rule::children(tx.state());
    let waiting: Vec<String> = tx
        .rows::<v1::Agent>()
        .iter()
        .filter(|(_, agent)| agent_state(agent) == Some(AgentState::Waiting))
        .map(|(agent_id, _)| agent_id.clone())
        .collect();
    let mut completed = 0;
    for agent_id in waiting {
        if rule::complete(tx, &children, &agent_id)? {
            tracing::warn!(code = "completion_trigger_missing", %agent_id, "maintenance completed an agent no event had completed");
            completed += 1;
        }
    }
    Ok(completed)
}

fn apply_rule(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    let children = rule::children(tx.state());
    rule::complete(tx, &children, agent_id).map(drop)
}

/// Ends a child nothing will continue. A watcher stays `Waiting`: its next trigger runs it again.
fn fail(tx: &mut Tx, agent_id: &str, reason: Option<String>) -> Result<(), Rejection> {
    if watchers::is_watcher_agent(tx.state(), agent_id) {
        tracing::warn!(%agent_id, reason = reason.as_deref().unwrap_or(NO_REASON), "a watcher's turn failed; its next trigger runs it again");
        return Ok(());
    }
    finish(tx, agent_id, AgentState::Failed, reason).map(drop)
}

const WAKES_BEFORE_REPORT: u32 = 3;

/// Says once per undelivered inbox that the agent cannot be started; maintenance goes on retrying.
fn report_refused_wake(tx: &mut Tx, agent_id: &str, reason: Option<&str>) -> Result<(), Rejection> {
    let live = !rule::has_ended(tx, agent_id);
    let oldest = tx.internal_ref().agents.get(agent_id).and_then(|meta| {
        let due = live && meta.wake_attempts >= WAKES_BEFORE_REPORT;
        meta.system_inbox.first().filter(|_| due)
    });
    let Some(key) = oldest.map(|wake| format!("wake_refused:{agent_id}:{}", wake.transcript_id))
    else {
        return Ok(());
    };
    let reason = reason.unwrap_or(NO_REASON);
    report_once(
        tx,
        agent_id,
        &key,
        &format!("could not be started: {reason}; retrying"),
    )
}

/// Puts `what` in the agent's thread and tells its parent; the marker is the durable record that both happened.
fn report_once(tx: &mut Tx, agent_id: &str, key: &str, what: &str) -> Result<(), Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(());
    };
    let reported = tx.transcripts().has_marker(&agent.thread_id, key);
    if reported.map_err(crate::transcript::unreadable)? {
        return Ok(());
    }
    tracing::warn!(%agent_id, %key, %what, "an agent cannot go on by itself");
    let turn_id = delivery::current_turn(tx, agent_id);
    let label = format!("This agent {what}");
    delivery::put_marker(tx, &agent, turn_id, key.to_owned(), label)?;
    let watcher = watchers::is_watcher_agent(tx.state(), agent_id);
    match rule::parent_of(tx.state(), agent_id) {
        Some(parent_id) if !watcher => {
            let text = format!("{} (agent {agent_id}) {what}", agent.title);
            let text = redact_bearers(&text).into_owned();
            waves::enqueue_system_wake(tx, &parent_id, key, text, None)
        }
        _ => Ok(()),
    }
}

pub(super) const NO_REASON: &str = "no reason was given";
const MAX_REASON_BYTES: usize = 512;

/// A reason as it may be stored and shown: bearers go first, so the cut cannot leave part of one. Idempotent.
pub(super) fn clean_reason(reason: Option<String>) -> Option<String> {
    let reason = reason?;
    let redacted = redact_bearers(reason.trim());
    let cut = truncate_utf8(&redacted, MAX_REASON_BYTES);
    (!cut.is_empty()).then(|| cut.to_owned())
}

#[cfg(test)]
pub(super) mod tests;
