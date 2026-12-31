//! Which folder an agent works in, as the claim gate, the runner and the worktree worker see it.

use akort_daemon_kernel::session::SessionKey;
use akort_proto::v1;
use tokio::sync::Notify;

use super::start_gate::terminal;
use crate::error::Rejection;
use crate::state::{DaemonState, agent_state};
use crate::storage::Tx;

pub mod notice;

/// Wakes the worktree worker after a commit that left it something to do; lane N3 waits on it.
pub static WAKE: Notify = Notify::const_new();

/// Whether the folder of an agent lets its next Send or restart be claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimGate {
    Ready,
    /// Not yet; the intent stays pending and the outbox is woken when the folder changes.
    Blocked,
    /// The folder will not become ready by itself.
    Failed {
        reason: String,
    },
}

/// Asked in the claim transaction of every Send and restart. Always ready until lane N4 fills it.
pub fn claim_gate(_tx: &mut Tx, _agent_id: &str) -> Result<ClaimGate, Rejection> {
    Ok(ClaimGate::Ready)
}

/// Whether this session was started in a folder that has been replaced since. Always `false` until lane N4 fills it.
pub fn session_is_stale(_state: &DaemonState, _key: &SessionKey, _session_gen: i64) -> bool {
    false
}

/// Whether the checkout of `owner_id` is still needed: its owner has not ended, or an agent that shares it has not.
pub fn wanted(state: &DaemonState, owner_id: &str) -> bool {
    let live = |agent_id: &str| {
        state
            .get::<v1::Agent>(agent_id)
            .is_some_and(|agent| !terminal(agent_state(agent)))
    };
    live(owner_id)
        || state.internal.agents.iter().any(|(agent_id, meta)| {
            meta.checkout_from.as_deref() == Some(owner_id) && live(agent_id)
        })
}

#[cfg(test)]
mod tests;
