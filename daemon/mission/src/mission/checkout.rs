//! Which folder an agent works in, as the claim gate, the runner and the worktree worker see it.

use std::io::ErrorKind;

use akort_daemon_kernel::session::{
    HandleState, SessionHandle, SessionKey, StoreError, list_for_agent, session_process_id,
};
use akort_proto::v1;
use tokio::sync::Notify;

use super::completion::{Cause, NO_REASON};
use super::start_gate::terminal;
use crate::error::Rejection;
use crate::harness::session_store::resume_fence;
use crate::state::{AgentCheckout, CheckoutState, DaemonState, agent_state};
use crate::storage::Tx;

pub mod notice;

/// Wakes the worktree worker, which reads the state only after the transaction at hand has committed.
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

/// The agent whose checkout `agent_id` works in: itself, or its `checkout_from`; `None` for the mission's folder.
pub fn folder_owner<'s>(state: &'s DaemonState, agent_id: &str) -> Option<&'s str> {
    let (agent_id, meta) = state.internal.agents.get_key_value(agent_id)?;
    match &meta.checkout {
        Some(_) => Some(agent_id.as_str()),
        None => meta.checkout_from.as_deref(),
    }
}

/// `agent_id` owns or shares a checkout, so a settled turn may unblock another Send.
pub fn uses_checkout(state: &DaemonState, agent_id: &str) -> bool {
    folder_owner(state, agent_id).is_some()
}

/// Asked in the claim transaction of every intent that starts a turn. It finds out here that a worktree was deleted.
pub fn claim_gate(tx: &mut Tx, agent_id: &str) -> Result<ClaimGate, Rejection> {
    let Some(owner) = folder_owner(tx.state(), agent_id).map(str::to_owned) else {
        return Ok(ClaimGate::Ready);
    };
    // `check_dispatch` runs next and answers with the exact block; until then nothing changes for this agent.
    if resume_fence(tx, agent_id).is_some() {
        return Ok(ClaimGate::Ready);
    }
    let Some(checkout) = checkout_of(tx.state(), &owner) else {
        let reason =
            format!("agent {owner}, whose worktree this agent works in, is unknown or has none");
        return Ok(ClaimGate::Failed { reason });
    };
    Ok(match checkout.state {
        CheckoutState::Provisioning | CheckoutState::Removing => ClaimGate::Blocked,
        CheckoutState::Removed => {
            WAKE.notify_one();
            ClaimGate::Blocked
        }
        CheckoutState::Failed => ClaimGate::Failed {
            reason: checkout.error.as_deref().unwrap_or(NO_REASON).to_owned(),
        },
        CheckoutState::Ready => {
            forget_moved_sessions(tx, &owner);
            ready_folder(tx, &owner, agent_id)
        }
    })
}

/// A message or restart came: a `Failed` checkout this agent uses goes back to `Provisioning`; a `Removed` one is asked for again.
pub fn ask_again(tx: &mut Tx, agent_id: &str, cause: Cause) {
    let Some(owner) = folder_owner(tx.state(), agent_id).map(str::to_owned) else {
        return;
    };
    match (checkout_of(tx.state(), &owner).map(|it| it.state), cause) {
        (Some(CheckoutState::Failed), Cause::Message) => {
            tracing::info!(code = "checkout_retried", %owner, %agent_id, "a message asks for the failed worktree again");
            provision(tx, &owner);
        }
        (Some(CheckoutState::Removed), _) => WAKE.notify_one(),
        _ => {}
    }
}

/// Whether this session was started in a folder that has been replaced since.
pub fn session_is_stale(state: &DaemonState, key: &SessionKey, session_gen: i64) -> bool {
    let owner = folder_owner(state, &key.agent_id);
    let Some(checkout) = owner.and_then(|owner| checkout_of(state, owner)) else {
        return false;
    };
    let mut stale = checkout.stale_sessions.iter();
    stale.any(|(id, generation)| *generation == session_gen && *id == session_process_id(key))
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

fn checkout_of<'s>(state: &'s DaemonState, owner: &str) -> Option<&'s AgentCheckout> {
    state.internal.agents.get(owner)?.checkout.as_ref()
}

fn checkout_mut<'t>(tx: &'t mut Tx, owner: &str) -> Option<&'t mut AgentCheckout> {
    tx.internal().agents.get_mut(owner)?.checkout.as_mut()
}

/// Back to `Provisioning` under a new generation; the branch and the base stay, so the worker finds the same work.
fn provision(tx: &mut Tx, owner: &str) {
    if let Some(checkout) = checkout_mut(tx, owner) {
        checkout.state = CheckoutState::Provisioning;
        checkout.generation += 1;
        checkout.error = None;
    }
    WAKE.notify_one();
}

/// Everyone who works in the checkout of `owner`, itself included.
fn users(state: &DaemonState, owner: &str) -> Vec<String> {
    let agents = state.internal.agents.keys();
    agents
        .filter(|agent_id| folder_owner(state, agent_id) == Some(owner))
        .cloned()
        .collect()
}

/// Every session of the folder's users that is not `Closed`.
fn open_sessions(tx: &Tx, owner: &str) -> Result<Vec<SessionHandle>, StoreError> {
    let mut open = Vec::new();
    for agent_id in users(tx.state(), owner) {
        let sessions = list_for_agent(tx.sql, &agent_id)?;
        open.extend(
            sessions
                .into_iter()
                .filter(|it| it.state != HandleState::Closed),
        );
    }
    Ok(open)
}

/// Drops the entries whose session is gone, closed or launched again since.
fn forget_moved_sessions(tx: &mut Tx, owner: &str) {
    if checkout_of(tx.state(), owner).is_none_or(|it| it.stale_sessions.is_empty()) {
        return;
    }
    let open = match open_sessions(tx, owner) {
        Ok(open) => open,
        Err(error) => {
            tracing::warn!(code = "checkout_sessions_unreadable", %owner, %error, "the stale sessions of a worktree stay listed");
            return;
        }
    };
    let still_there = |id: &str, generation: i64| {
        open.iter()
            .any(|it| it.session_gen <= generation && session_process_id(&it.key) == id)
    };
    if let Some(checkout) = checkout_mut(tx, owner) {
        checkout
            .stale_sessions
            .retain(|(id, generation)| still_there(id, *generation));
    }
}

/// Looks once at our own worktree. An adopted one is not ours to create and may be on a network disk; its launch checks it.
fn ready_folder(tx: &mut Tx, owner: &str, agent_id: &str) -> ClaimGate {
    let Some(checkout) = checkout_of(tx.state(), owner).filter(|it| !it.adopted) else {
        return ClaimGate::Ready;
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "the claim looks once whether the worktree was deleted, and then has it created again"
    )]
    let found = std::fs::symlink_metadata(&checkout.path);
    match found {
        Ok(_) => ClaimGate::Ready,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            replace_folder(tx, owner, agent_id);
            ClaimGate::Blocked
        }
        Err(error) => {
            tracing::warn!(code = "checkout_unreadable", %owner, path = %checkout.path, %error, "a worktree cannot be looked at; its agents wait");
            ClaimGate::Blocked
        }
    }
}

/// `Ready -> Provisioning` for a deleted folder, once no other user of it has a turn open.
fn replace_folder(tx: &mut Tx, owner: &str, agent_id: &str) {
    // An open attempt, not an unsettled turn: two pending restarts would otherwise wait for each other for good.
    let works = |id: &String| {
        let meta = tx.internal_ref().agents.get(id);
        id != agent_id && meta.is_some_and(|meta| meta.active_attempt.is_some())
    };
    if let Some(busy) = users(tx.state(), owner).into_iter().find(works) {
        tracing::debug!(code = "checkout_folder_gone_in_use", %owner, %busy, "a deleted worktree is replaced after this agent's turn");
        return;
    }
    let sessions = match open_sessions(tx, owner) {
        Ok(sessions) => sessions,
        Err(error) => {
            tracing::warn!(code = "checkout_sessions_unreadable", %owner, %error, "a deleted worktree is not replaced yet");
            return;
        }
    };
    if let Some(checkout) = checkout_mut(tx, owner) {
        tracing::warn!(code = "checkout_folder_gone", %owner, path = %checkout.path, sessions = sessions.len(), "a worktree was deleted; it is created again");
        for session in sessions {
            let entry = (session_process_id(&session.key), session.session_gen);
            if !checkout.stale_sessions.contains(&entry) {
                checkout.stale_sessions.push(entry);
            }
        }
    }
    provision(tx, owner);
}

#[cfg(test)]
mod tests;
