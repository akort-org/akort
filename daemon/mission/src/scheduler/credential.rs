//! Agents held because the provider rejected their account's login, and the ways out of that hold.

use std::collections::BTreeSet;

use akort_proto::v1;
use akort_proto::v1::{AgentState, ErrorClass, IssueCode};

use super::accounts::{pool_error, report_missing_source};
use super::outage::{close_turn, open_turn_account, release_reservation, requeue_refused};
use super::overlay::clear_overlay;
use super::rollover::{account_name, current_account_name, drains, fail_over, wake_interrupted};
use super::waiting::account_label;
use crate::error::{Rejection, issue, not_found};
use crate::harness::ProviderSignal;
use crate::harness::session_store::{OutboxClaim, TurnFence, mint_hold_id, turn_fence};
use crate::mission::start_gate::{ended, fenced, has_ended, has_open_request};
use crate::mission::{
    bump, continue_pending_sends, delivery, mission_of_agent, refresh_mission, set_agent_state,
    unsettled_send_or_restart,
};
use crate::routing::accounts;
use crate::state::{AgentHold, HoldReason, ref_id};
use crate::storage::Tx;
use crate::turns::OutageClose;

const SIGN_IN_REQUIRED: &str = "The provider rejected this login. Sign in again.";

/// What [`retry_held`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeldRetry {
    /// The agent has no credential hold; nothing was written.
    NotHeld,
    /// It is stopped, stopping, finished or paused; nothing was written.
    Fenced,
    /// No other account admits it; the hold stays.
    NobodyAdmits { account: String },
    /// The hold is gone: another account took the agent, or its own account's login works again.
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

/// Whether nothing may start on `account` until somebody signs in; an account that is gone counts as rejected too.
pub(super) fn login_rejected(tx: &Tx, account: &str) -> bool {
    tx.get::<v1::Account>(account)
        .is_none_or(|account| account.sign_in_required.is_some())
}

/// The provider rejected the login of `rejected`. `claim` is the refused claim before acceptance, `None` after it;
/// `false` means that a fence moved before acceptance and nothing was written. The agent moves to another account, or
/// is held for a sign-in. A rejection of an older login than the current one marks and holds nothing.
pub fn credential_rejected(
    tx: &mut Tx,
    rejected: &OutageClose<'_>,
    claim: Option<&OutboxClaim>,
) -> Result<bool, Rejection> {
    let agent_id = rejected.agent_id;
    let account = match claim {
        Some(claim) => match requeue_refused(tx, rejected, claim)? {
            Some(account) => account,
            None => return Ok(false),
        },
        None => open_turn_account(tx, rejected)?,
    };
    // Before the attempt is cleared: that retries whoever waits for this account, and they must see it closed.
    let current = mark_rejected(tx, &account, rejected.signal)?;
    match claim {
        Some(_) => release_reservation(tx, rejected),
        None => close_turn(tx, rejected)?,
    }
    if has_ended(tx, agent_id) {
        tracing::info!(%agent_id, account_id = %account, "the agent has ended; its rejected login neither moves nor holds it");
        return Ok(true);
    }
    let name = account_name(tx, &account);
    let why = if !current {
        tracing::info!(%agent_id, account_id = %account, "an older login was rejected; the current one is tried again");
        format!(
            "Your previous turn was interrupted: the provider rejected an older login of account `{name}`, which has been signed in again since."
        )
    } else if !fenced(tx, agent_id)
        && fail_over(
            tx,
            agent_id,
            &account,
            ErrorClass::FatalConfig,
            "login_rejected",
        )?
    {
        format!(
            "Your previous turn was interrupted: the provider rejected the login of account `{name}`. You now run on account `{}`.",
            current_account_name(tx, agent_id)
        )
    } else {
        hold_for_sign_in(tx, agent_id, &account)?;
        return Ok(true);
    };
    // A refused Send is still pending and delivers itself.
    if claim.is_none() {
        let key = format!("rollover-resumed:{}", rejected.attempt.intent_key);
        wake_interrupted(tx, agent_id, &key, &why)?;
    }
    Ok(true)
}

/// Marks the login the signal belongs to, in its source and on the account; `false` when a newer login replaced it.
fn mark_rejected(tx: &mut Tx, account: &str, signal: &ProviderSignal) -> Result<bool, Rejection> {
    let epoch = signal.credential_epoch;
    if !accounts::reject_credential(tx.sql, account, epoch).map_err(pool_error)? {
        return Ok(false);
    }
    tracing::warn!(
        code = "login_rejected",
        account_id = %account,
        ?epoch,
        http_status = ?signal.http_status,
        reason_code = %signal.reason_code,
        "the provider rejected an account's login; nothing starts on it until somebody signs in"
    );
    let mut row = tx
        .get::<v1::Account>(account)
        .cloned()
        .ok_or_else(not_found)?;
    if row.sign_in_required.is_none() {
        row.sign_in_required = Some(SIGN_IN_REQUIRED.to_owned());
        bump(&mut row.r#ref);
        let harness_key = row.harness_key.clone();
        tx.put(row);
        accounts::usable::sync_account_count(tx, &harness_key);
    }
    Ok(true)
}

/// Nobody else admits the agent: it waits for a sign-in or a free account, with its Send still pending.
fn hold_for_sign_in(tx: &mut Tx, agent_id: &str, account: &str) -> Result<(), Rejection> {
    let since_ms = tx.now.timestamp_millis();
    let Some(meta) = tx.internal().agents.get_mut(agent_id) else {
        return Err(not_found());
    };
    if matches!(
        meta.hold.as_ref().map(|hold| &hold.reason),
        Some(HoldReason::SettleFailed { .. })
    ) {
        tracing::warn!(%agent_id, account_id = %account, "a settle-failed hold stays; the rejected login adds none");
        return Ok(());
    }
    meta.agent_hold_id = mint_hold_id(meta);
    meta.hold = Some(AgentHold {
        reason: HoldReason::Credential {
            account: account.to_owned(),
        },
        since_ms,
    });
    let label = format!("Paused: the provider {}", rejected_and_stuck(tx, account));
    mark_held(tx, agent_id, label)?;
    set_agent_state(tx, agent_id, AgentState::NeedsYou)?;
    if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
        refresh_mission(tx, &mission_id);
    }
    Ok(())
}

fn mark_held(tx: &mut Tx, agent_id: &str, label: String) -> Result<(), Rejection> {
    let agent = tx
        .get::<v1::Agent>(agent_id)
        .cloned()
        .ok_or_else(not_found)?;
    let turn_id = delivery::current_turn(tx, agent_id);
    let marker_id = tx.next_id("marker");
    delivery::put_marker(tx, &agent, turn_id, marker_id, label)
}

/// Tries to end the agent's credential hold: its account works again, it was pinned to a usable one since, or another
/// one admits it. A pending Send follows in this transaction; without one the agent gets one wake.
pub fn retry_held(tx: &mut Tx, agent_id: &str) -> Result<HeldRetry, Rejection> {
    let Some(account) = held_account(tx, agent_id).map(str::to_owned) else {
        return Ok(HeldRetry::NotHeld);
    };
    if fenced(tx, agent_id) {
        tracing::debug!(%agent_id, %account, "a credential hold is not retried behind a fence");
        return Ok(HeldRetry::Fenced);
    }
    let pin = tx.get::<v1::Pin>(agent_id);
    let current = pin.map_or_else(|| account.clone(), |pin| pin.account_key.clone());
    let hold_id = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .map(|meta| meta.agent_hold_id);
    if !login_rejected(tx, &current) {
        if current == account {
            release_restored(tx, agent_id, &account)?;
            return Ok(HeldRetry::Moved);
        }
        restamp_older_sends(tx, agent_id)?;
        leave_hold(tx, agent_id)?;
        tx.wake_outbox();
    } else if !fail_over(
        tx,
        agent_id,
        &current,
        ErrorClass::FatalConfig,
        "login_rejected",
    )? {
        tracing::info!(%agent_id, %account, "no other account admits the agent; its credential hold stays");
        return Ok(HeldRetry::NobodyAdmits { account });
    }
    if !unsettled_send_or_restart(tx, agent_id)? {
        let why = format!(
            "Your previous turn was interrupted: the provider rejected the login of account `{}`. You now run on account `{}`.",
            account_name(tx, &account),
            current_account_name(tx, agent_id),
        );
        let key = format!("credential-moved:{}", hold_id.unwrap_or_default());
        wake_interrupted(tx, agent_id, &key, &why)?;
    }
    Ok(HeldRetry::Moved)
}

/// A route change pins a held agent anew and leaves its pending Sends behind: they follow to the live pin.
fn restamp_older_sends(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    let live = turn_fence(tx, agent_id);
    let events = tx.rows::<v1::RouteEvent>().values();
    let older: BTreeSet<u64> = events
        .filter(|event| event.agent_id == agent_id && event.pin_generation < live.pin_gen)
        .map(|event| event.pin_generation)
        .collect();
    for pin_gen in older {
        continue_pending_sends(tx, agent_id, TurnFence { pin_gen, ..live })?;
    }
    Ok(())
}

/// The refusal a person gets when nothing admits the held agent.
pub(crate) fn nobody_admits(tx: &Tx, account: &str) -> Rejection {
    issue(IssueCode::GateBlocked)
        .with_reason(&format!("The provider {}", rejected_and_stuck(tx, account)))
}

/// Why an agent held for the login of `account` goes nowhere else; follows "the provider".
fn rejected_and_stuck(tx: &Tx, account: &str) -> String {
    let label = account_label(tx, account);
    if drains(tx, account) {
        return format!(
            "rejected the login of account {label}, which takes no new work but keeps its agents. Sign in to {label} again and resume the account, or choose another account for this agent."
        );
    }
    format!(
        "rejected the login of account {label}, and no other account can run this agent now. Sign in to {label} again."
    )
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

/// The login of `account` works again, as the caller recorded in its source: clears the mark on the account and every
/// hold on it, and wakes each agent once. An agent that ended only loses its hold; one in a paused mission keeps it
/// until [`retry_held`] runs on resume. Retrying whoever else waits for the account is the caller's part.
pub fn credential_restored_in_tx(tx: &mut Tx, account: &str) -> Result<(), Rejection> {
    let mut row = tx
        .get::<v1::Account>(account)
        .cloned()
        .ok_or_else(not_found)?;
    if row.sign_in_required.take().is_some() {
        bump(&mut row.r#ref);
        let harness_key = row.harness_key.clone();
        tx.put(row);
        accounts::usable::sync_account_count(tx, &harness_key);
    }
    let held: Vec<String> = tx
        .rows::<v1::Agent>()
        .values()
        .map(|agent| ref_id(&agent.r#ref))
        .filter(|agent_id| held_account(tx, agent_id) == Some(account))
        .collect();
    for agent_id in held {
        if has_ended(tx, &agent_id) {
            leave_hold(tx, &agent_id)?;
        } else if fenced(tx, &agent_id) {
            tracing::info!(%agent_id, account_id = %account, "the login works again; the agent's hold ends when its mission resumes");
        } else {
            release_restored(tx, &agent_id, account)?;
        }
    }
    Ok(())
}

/// Ends a hold whose account works again. The notice joins the pending Send if there is one, else it starts a turn.
fn release_restored(tx: &mut Tx, agent_id: &str, account: &str) -> Result<(), Rejection> {
    let Some(source) = accounts::get(tx.sql, account).map_err(pool_error)? else {
        report_missing_source(account);
        return Err(not_found());
    };
    restamp_older_sends(tx, agent_id)?;
    leave_hold(tx, agent_id)?;
    tx.wake_outbox();
    let why = format!(
        "Account `{}` is signed in again after the provider had rejected its login.",
        account_name(tx, account)
    );
    let key = format!("credential-restored:{account}:{}", source.generation);
    wake_interrupted(tx, agent_id, &key, &why)
}

#[cfg(test)]
mod tests;
