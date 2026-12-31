//! What an ended agent leaves for its parent: recorded once, then delivered by its wave's barrier or directly.

use akort_proto::v1;
use akort_proto::v1::AgentState;

use super::completion::rule;
use super::{delivery, watchers, waves};
use crate::error::Rejection;
use crate::state::TerminalResult;
use crate::storage::Tx;

pub(super) mod notice;
mod text;

/// Results one agent may keep waiting for its wave; from here on the oldest goes to the parent directly.
pub(super) const MAX_OPEN_RESULTS: usize = 32;

/// Stores the ending in the agent's `open_results` unless it is exempt. The exemption is decided here, before the
/// barrier looks, so an exempt ending can never reach a notice.
pub(super) fn record(
    tx: &mut Tx,
    agent_id: &str,
    state: AgentState,
    reason: Option<String>,
) -> Result<(), Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(());
    };
    let (seq, turn_id, turn_generation) = {
        let meta = tx.internal().agents.entry(agent_id.to_owned());
        let meta = meta.or_default();
        meta.terminal_seq += 1;
        (
            meta.terminal_seq,
            meta.turn_id.clone(),
            meta.turn_generation,
        )
    };
    if watchers::is_watcher_agent(tx.state(), agent_id) {
        return Ok(());
    }
    let Some(parent_id) = rule::parent_of(tx.state(), agent_id) else {
        return mark_root_ending(tx, &agent, agent_id, state, reason);
    };
    if state == AgentState::Stopped && (tx.actor == parent_id || rule::has_ended(tx, &parent_id)) {
        tracing::debug!(%agent_id, %parent_id, "a stop its parent made or shares is not reported to it");
        return Ok(());
    }
    let text = text::last_words(tx, agent_id, &agent.thread_id, &turn_id)?;
    let artifact_id = match text.is_empty() {
        true => String::new(),
        false => {
            let artifact_id = format!("child-result-{agent_id}-{seq}");
            let source = format!("agent:{agent_id}:{seq}");
            let bytes = text.into_bytes();
            waves::put_artifact(tx, &artifact_id, source, "text/plain", agent_id, &bytes);
            artifact_id
        }
    };
    let result = TerminalResult {
        seq,
        state: state as i32,
        turn_id,
        turn_generation,
        reason,
        artifact_id,
    };
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.open_results.push(result);
    }
    Ok(())
}

/// A root has no parent to tell, so its thread says how it ended.
fn mark_root_ending(
    tx: &mut Tx,
    agent: &v1::Agent,
    agent_id: &str,
    state: AgentState,
    reason: Option<String>,
) -> Result<(), Rejection> {
    let ending = match state {
        AgentState::Failed => "The agent failed",
        AgentState::Stopped => "The agent was stopped",
        _ => "The agent finished",
    };
    let label = match reason {
        Some(reason) => format!("{ending}: {reason}"),
        None => format!("{ending}."),
    };
    let marker_id = tx.next_id("marker");
    let turn_id = delivery::current_turn(tx, agent_id);
    delivery::put_marker(tx, agent, turn_id, marker_id, label)
}

/// Takes every open result of the wave's members, each with its agent id, and lists the pairs as consumed.
pub(super) fn consume_for_barrier(
    tx: &mut Tx,
    wave_id: &str,
) -> Result<Vec<(String, TerminalResult)>, Rejection> {
    let members: Vec<String> = tx
        .rows::<v1::Agent>()
        .iter()
        .filter(|(_, agent)| agent.wave_id.as_deref() == Some(wave_id))
        .map(|(agent_id, _)| agent_id.clone())
        .collect();
    let mut taken = Vec::new();
    for agent_id in members {
        if let Some(meta) = tx.internal().agents.get_mut(&agent_id) {
            let results = std::mem::take(&mut meta.open_results);
            taken.extend(results.into_iter().map(|result| (agent_id.clone(), result)));
        }
    }
    let pairs = taken.iter().map(|(id, result)| (id.clone(), result.seq));
    let pairs: Vec<(String, u64)> = pairs.collect();
    let wave = tx.internal().wave_meta.entry(wave_id.to_owned());
    wave.or_default().consumed_results.extend(pairs);
    Ok(taken)
}

/// Sends the parent what no barrier will deliver.
pub(super) fn route_direct(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    let Some(parent_id) = rule::parent_of(tx.state(), agent_id) else {
        return Ok(());
    };
    // Each delivery can start the parent, so the next one is read afresh.
    while let Some(result) = take_direct(tx, agent_id) {
        let key = format!("child_result:{agent_id}:{}", result.seq);
        let text = notice::direct(tx, &parent_id, agent_id, &result)?;
        let attachment = (!result.artifact_id.is_empty())
            .then(|| tx.make_ref("artifacts", &result.artifact_id, 1));
        waves::enqueue_system_wake(tx, &parent_id, &key, text, attachment)?;
    }
    Ok(())
}

fn take_direct(tx: &mut Tx, agent_id: &str) -> Option<TerminalResult> {
    let kept = match waves::awaits_barrier(tx, agent_id) {
        true => MAX_OPEN_RESULTS - 1,
        false => 0,
    };
    let open = tx.internal_ref().agents.get(agent_id)?.open_results.len();
    if open <= kept {
        return None;
    }
    let meta = tx.internal().agents.get_mut(agent_id)?;
    Some(meta.open_results.remove(0))
}

/// The redacted closing text kept with a result; empty when the agent left none.
pub(super) fn stored_text(tx: &Tx, result: &TerminalResult) -> String {
    if result.artifact_id.is_empty() {
        return String::new();
    }
    let chunk = tx.get::<v1::Chunk>(&format!("{}/0", result.artifact_id));
    match chunk.map(|chunk| std::str::from_utf8(&chunk.data)) {
        Some(Ok(text)) => text.to_owned(),
        unreadable => {
            tracing::error!(artifact_id = %result.artifact_id, ?unreadable, "a stored child result cannot be read");
            "[The stored text cannot be read.]".to_owned()
        }
    }
}

#[cfg(test)]
mod tests;
