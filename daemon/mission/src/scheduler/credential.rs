//! Agents held because the provider rejected their account's login, and the ways out of that hold.

use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};

use super::overlay::clear_overlay;
use super::waiting::account_label;
use crate::error::{Rejection, issue, not_found};
use crate::harness::session_store::OutboxClaim;
use crate::mission::start_gate::{ended, fenced, has_open_request};
use crate::mission::{
    mission_of_agent, refresh_mission, set_agent_state, unsettled_send_or_restart,
};
use crate::state::HoldReason;
use crate::storage::Tx;
use crate::turns::OutageClose;

/// What [`retry_held`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldRetry {
    /// The agent has no credential hold; nothing was written.
    NotHeld,
    /// It is stopped, stopping, finished or paused; nothing was written.
    Fenced,
    /// No other account admits it; the hold stays.
    NobodyAdmits { account: String },
    /// Another account took it and the hold is gone.
    Moved,
}

impl HeldRetry {
    /// The credential hold is still there, so nothing of the agent may start.
    pub fn stays(&self) -> bool {
        matches!(self, Self::Fenced | Self::NobodyAdmits { .. })
    }
}

/// The account whose login was rejected, while the agent is held for it. The one test for a credential hold.
pub(crate) fn held_account<'t>(tx: &'t Tx<'_>, agent_id: &str) -> Option<&'t str> {
    let meta = tx.internal_ref().agents.get(agent_id)?;
    match &meta.hold.as_ref()?.reason {
        HoldReason::Credential { account } => Some(account),
        HoldReason::Outage { .. } | HoldReason::SettleFailed { .. } => None,
    }
}

/// The provider rejected the login of `rejected`. `claim` is the refused claim before acceptance, `None` after it;
/// `false` means that a fence moved and nothing was written. Refused until lane N9a fills it.
pub fn credential_rejected(
    _tx: &mut Tx,
    rejected: &OutageClose<'_>,
    claim: Option<&OutboxClaim>,
) -> Result<bool, Rejection> {
    let (agent_id, before_acceptance) = (rejected.agent_id, claim.is_some());
    tracing::error!(%agent_id, before_acceptance, "a rejected login cannot be recorded yet");
    Err(unavailable("a rejected login cannot be recorded yet"))
}

/// Tries to move an agent with a credential hold to another account. Lane N9a adds the rollover. An agent that was
/// stopped has no pin: the account to leave out is the one the hold names.
pub fn retry_held(tx: &mut Tx, agent_id: &str) -> Result<HeldRetry, Rejection> {
    let Some(account) = held_account(tx, agent_id).map(str::to_owned) else {
        return Ok(HeldRetry::NotHeld);
    };
    if fenced(tx, agent_id) {
        tracing::debug!(%agent_id, %account, "a credential hold is not retried behind a fence");
        return Ok(HeldRetry::Fenced);
    }
    tracing::info!(%agent_id, %account, "no other account admits the agent; its credential hold stays");
    Ok(HeldRetry::NobodyAdmits { account })
}

/// The refusal a person gets when nothing admits the held agent.
pub(crate) fn nobody_admits(tx: &Tx, account: &str) -> Rejection {
    let label = account_label(tx, account);
    issue(IssueCode::GateBlocked).with_reason(&format!(
        "The provider rejected the login of account {label}, and no other account can run this agent. Sign in to {label} again."
    ))
}

/// A restart and a credential hold never stay open together: the hold keeps the restart from being claimed, and the
/// restart closes the handoff gate to any other account. `true` when the agent is already pinned to another account,
/// so the restart must end the hold in its own transaction; refused while no other account has it.
pub(crate) fn restart_leaves_hold(tx: &Tx, agent_id: &str) -> Result<bool, Rejection> {
    let Some(account) = held_account(tx, agent_id) else {
        return Ok(false);
    };
    let pin = tx.get::<v1::Pin>(agent_id);
    if pin.is_some_and(|pin| pin.account_key != account) {
        return Ok(true);
    }
    let label = account_label(tx, account);
    Err(issue(IssueCode::GateBlocked).with_reason(&format!(
        "The provider rejected the login of account {label}. Resume the agent to run it on another account, or sign in to {label} again; then restart it."
    )))
}

/// Ends a credential or outage hold, in the transaction that made the agent's Send runnable. A `SettleFailed` hold
/// and a held session stay; an agent that ended or is stopping keeps its state.
pub fn leave_hold(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    let (Some(agent), Some(meta)) = (
        tx.get::<v1::Agent>(agent_id),
        tx.internal_ref().agents.get(agent_id),
    ) else {
        return Err(not_found());
    };
    let keeps_state = ended(agent, meta);
    let leaves = matches!(
        meta.hold.as_ref().map(|hold| &hold.reason),
        Some(HoldReason::Credential { .. } | HoldReason::Outage { .. })
    );
    if leaves && let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.hold = None;
    }
    clear_overlay(tx, agent_id);
    if !keeps_state {
        let state = if has_open_request(tx, agent_id) {
            AgentState::NeedsYou
        } else if unsettled_send_or_restart(tx, agent_id)?
            || crate::handoff::restart_open(tx, agent_id)?
        {
            AgentState::Running
        } else {
            AgentState::Waiting
        };
        set_agent_state(tx, agent_id, state)?;
    }
    if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
        refresh_mission(tx, &mission_id);
    }
    Ok(())
}

/// The login of `account` works again: clears its mark and every hold on it, and wakes each agent once.
/// Refused until lane N9a fills it.
pub fn credential_restored_in_tx(_tx: &mut Tx, account: &str) -> Result<(), Rejection> {
    tracing::error!(%account, "a restored login cannot release its agents yet");
    Err(unavailable(
        "a restored login cannot release its agents yet",
    ))
}

fn unavailable(reason: &str) -> Rejection {
    issue(IssueCode::Unsupported).with_reason(reason)
}

#[cfg(test)]
mod tests;
