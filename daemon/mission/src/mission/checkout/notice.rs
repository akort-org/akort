//! What the worktree worker says to agents, without bringing an ended one back and without starting a turn.

use akort_daemon_kernel::redact::redact_bearers;
use akort_proto::v1;

use crate::error::Rejection;
use crate::handoff::queued_work;
use crate::mission::completion::{NO_REASON, clean_reason};
use crate::mission::start_gate::has_ended;
use crate::mission::{delivery, waves};
use crate::storage::Tx;

/// Leaves `text` for a live agent's next turn, once per `key`; a marker if no turn would carry it, since a retry would start one.
pub fn tell(tx: &mut Tx, agent_id: &str, key: &str, text: &str) -> Result<(), Rejection> {
    if has_ended(tx, agent_id) {
        tracing::info!(code = "checkout_notice_skipped", %agent_id, %key, "the agent has ended, so it is not told");
        return Ok(());
    }
    let text = redact_bearers(text).into_owned();
    if !has_run_or_will(tx, agent_id)? {
        tracing::info!(code = "checkout_notice_as_marker", %agent_id, %key, "the agent has no turn that would carry the notice");
        return mark_once(tx, agent_id, key, text);
    }
    if waves::push_system_notice(tx, agent_id, key, text, None)? {
        waves::owe_inbox_a_retry(tx, agent_id)?;
    }
    Ok(())
}

/// Writes one marker row into the agent's thread, whatever state the agent is in.
pub fn mark(tx: &mut Tx, agent_id: &str, label: &str) -> Result<(), Rejection> {
    let marker_id = tx.next_id("marker");
    put(tx, agent_id, marker_id, redact_bearers(label).into_owned())
}

/// A reason as it may be stored on a checkout and shown; idempotent, so a stored one compares equal to a new one.
pub fn clean(reason: &str) -> String {
    clean_reason(Some(reason.to_owned())).unwrap_or_else(|| NO_REASON.to_owned())
}

fn has_run_or_will(tx: &Tx, agent_id: &str) -> Result<bool, Rejection> {
    let meta = tx.internal_ref().agents.get(agent_id);
    let ran = meta.is_some_and(|meta| {
        meta.last_turn_end.is_some() || !meta.turn_settled || meta.active_attempt.is_some()
    });
    Ok(ran || delivery::has_waiting_items(tx, agent_id) || queued_work(tx, agent_id)?)
}

fn mark_once(tx: &mut Tx, agent_id: &str, key: &str, label: String) -> Result<(), Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id) else {
        return Ok(());
    };
    let marked = tx.transcripts().has_marker(&agent.thread_id, key);
    match marked.map_err(crate::transcript::unreadable)? {
        true => Ok(()),
        false => put(tx, agent_id, key.to_owned(), label),
    }
}

fn put(tx: &mut Tx, agent_id: &str, marker_id: String, label: String) -> Result<(), Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        tracing::warn!(code = "checkout_marker_skipped", %agent_id, %label, "the agent of a worktree is unknown");
        return Ok(());
    };
    let turn_id = delivery::current_turn(tx, agent_id);
    delivery::put_marker(tx, &agent, turn_id, marker_id, label)
}
