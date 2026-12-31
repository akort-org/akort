use akort_proto::v1;
use akort_proto::v1::AgentState;

use super::outage::{RetryAt, retry_at};
use crate::clock::ts;
use crate::mission::bump;
use crate::state::agent_state;
use crate::storage::Tx;

pub(super) fn set_overlay(tx: &mut Tx, agent_id: &str, error: &v1::ProviderError) {
    let Some(mut agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return;
    };
    if !matches!(
        agent_state(&agent),
        Some(AgentState::Running | AgentState::Waiting | AgentState::Queued)
    ) {
        return;
    }
    let attempt = agent.overlay.as_ref().map(|o| o.attempt).unwrap_or(0) + 1;
    let since = agent
        .overlay
        .as_ref()
        .and_then(|o| o.since)
        .unwrap_or_else(|| ts(tx.now));
    let backoff = tx.now + chrono::Duration::milliseconds(1_000 * (1 << attempt.min(6)) as i64);
    let next_probe = match retry_at(tx.now, error.retry_after_ms) {
        RetryAt::At(at) => at,
        RetryAt::Absent | RetryAt::OutOfRange => backoff,
    };
    agent.overlay = Some(v1::ReconnectingOverlay {
        error: Some(error.clone()),
        attempt,
        since: Some(since),
        next_probe_at: Some(ts(next_probe)),
        last_ok: agent.overlay.as_ref().and_then(|o| o.last_ok),
        recovery_id: format!("reconnect-{agent_id}"),
    });
    bump(&mut agent.r#ref);
    tx.put(agent);
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.reconnect_attempts = attempt;
    }
}

pub(crate) fn clear_overlay(tx: &mut Tx, agent_id: &str) {
    let Some(mut agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return;
    };
    if agent.overlay.is_none() {
        return;
    }
    agent.overlay = None;
    bump(&mut agent.r#ref);
    tx.put(agent);
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.reconnect_attempts = 0;
    }
}
