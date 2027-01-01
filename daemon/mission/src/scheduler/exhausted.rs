//! A Send of an agent whose account has closed since its last turn: the agent moves before the Send runs.

use akort_proto::v1;
use akort_proto::v1::{AccountLifecycleStatus as Status, ErrorClass, IssueCode};

use super::accounts::{source_enabled, used_fraction};
use super::credential::login_rejected;
use super::overlay::clear_overlay;
use super::rollover::{drains, move_with_sends};
use super::waiting::account_label;
use crate::capacity::account_health_admits;
use crate::error::{DaemonError, Rejection, issue};
use crate::harness::session_store::{OutboxClaim, resume_fence};
use crate::mission::requeue_claim;
use crate::restart_keys::release_attempt_in_tx;
use crate::routing::governance::RejectReason;
use crate::state::account_status;
use crate::storage::Tx;

/// Why the savepoint of a move unwound: the agent, its Send and its attempt are as they were.
enum Unmoved {
    ClaimMoved,
    /// Nobody else admits the agent, or other work binds it to its pin; `move_with_sends` logged which.
    Stays,
    Failed(DaemonError),
}

impl From<DaemonError> for Unmoved {
    fn from(error: DaemonError) -> Self {
        Self::Failed(error)
    }
}

/// Why dispatch starts nothing on an account. A slot limit or a short retry time closes none.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Closed {
    /// The owner stopped it for new work and kept its agents there: they never leave by themselves.
    Draining,
    /// Its row or its source is gone.
    Missing,
    Disconnected,
    /// It or its source is off; `SetAccountStatus` can activate an account whose source stays off.
    Disabled,
    LoginRejected,
    /// It cools down until its reset, or a window is fully used.
    OutOfQuota,
    Unhealthy,
}

impl Closed {
    /// The first reason that holds, in the order of the variants; `None` while the account is open.
    fn of(tx: &Tx, account_key: &str) -> Result<Option<Self>, Rejection> {
        if drains(tx, account_key) {
            return Ok(Some(Self::Draining));
        }
        let Some(account) = tx.get::<v1::Account>(account_key) else {
            return Ok(Some(Self::Missing));
        };
        let Some(source_on) = source_enabled(tx, account_key)? else {
            return Ok(Some(Self::Missing));
        };
        let status = account_status(account);
        let checks = [
            (
                status == Some(Status::AccountStatusDisconnected),
                Self::Disconnected,
            ),
            (
                !source_on || status == Some(Status::AccountStatusDisabled),
                Self::Disabled,
            ),
            (login_rejected(tx, account_key), Self::LoginRejected),
            (
                status == Some(Status::AccountStatusCooldown)
                    || used_fraction(tx.state(), account_key) >= 1.0,
                Self::OutOfQuota,
            ),
            (!account_health_admits(account), Self::Unhealthy),
        ];
        let first = checks.into_iter().find(|(holds, _)| *holds);
        Ok(first.map(|(_, closed)| closed))
    }

    /// The cause and the reason of the route event, or `None` when the agent stays.
    fn departure(self) -> Option<(ErrorClass, &'static str)> {
        Some(match self {
            Self::Draining => return None,
            Self::Missing => (ErrorClass::FatalConfig, "account_missing"),
            Self::Disconnected => (ErrorClass::FatalConfig, "account_disconnected"),
            Self::Disabled => (ErrorClass::FatalConfig, "account_disabled"),
            Self::LoginRejected => (ErrorClass::FatalConfig, "login_rejected"),
            Self::OutOfQuota => (ErrorClass::MacroQuotaExhausted, "account_exhausted"),
            Self::Unhealthy => (ErrorClass::ProviderOutage, "account_unhealthy"),
        })
    }

    /// What the owner reads when the agent's message is refused; `None` leaves a quota refusal in the gate's words.
    pub fn refusal(self, tx: &Tx, account_key: &str) -> Option<String> {
        let label = account_label(tx, account_key);
        let why = match self {
            Self::OutOfQuota => return None,
            Self::Draining => format!(
                "Account {label} takes no new work but keeps its agents. Resume the account"
            ),
            Self::Missing => {
                return Some(format!(
                    "Account {label} no longer exists. Choose another account for this agent."
                ));
            }
            Self::Disconnected => {
                format!("Account {label} is disconnected. Reconnect it")
            }
            Self::Disabled => format!("Account {label} is disabled. Turn it on again"),
            Self::LoginRejected => format!(
                "The provider rejected the login of account {label}. Sign in to {label} again"
            ),
            Self::Unhealthy => format!(
                "Account {label} is unhealthy: its last requests failed. Try again when it has recovered"
            ),
        };
        Some(format!("{why}, or choose another account for this agent."))
    }
}

/// Why `account_key` is closed, when that is what governance refused it for.
#[doc(hidden)]
pub fn refused_as_closed(
    tx: &Tx,
    account_key: &str,
    reason: &RejectReason,
) -> Result<Option<Closed>, Rejection> {
    match reason {
        RejectReason::HardCap
        | RejectReason::AccountIneligible
        | RejectReason::AccountNotRegistered => Closed::of(tx, account_key),
        RejectReason::FallbackOnly
        | RejectReason::EndpointChanged
        | RejectReason::UnsupportedBinding { .. } => Ok(None),
    }
}

/// The claim of a Send that was refused before its delivery, and the pin it was authorized on.
struct Refused {
    claim_generation: u64,
    pin_generation: u64,
}

/// Call it before the pending Send `intent_key` is claimed. `true` when the agent left its closed account; the
/// Send's row then names the new pin. `false` leaves everything as it was, and dispatch refuses the Send by name.
pub(crate) fn leave_before_claim(
    tx: &mut Tx,
    agent_id: &str,
    intent_key: &str,
) -> Result<bool, Rejection> {
    leave(tx, agent_id, intent_key, None)
}

/// The account closed after the claim. Call it in the transaction whose gate refused the Send for that, with that
/// reservation rolled back. `true` when the agent left the authorized pin with the Send pending again; `false`
/// leaves the claim as it was, also when the live pin is another one.
#[doc(hidden)]
pub fn requeue_off_closed_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    claim: &OutboxClaim,
    pin_generation: u64,
) -> Result<bool, Rejection> {
    let refused = Refused {
        claim_generation: claim.claim_generation,
        pin_generation,
    };
    let moved = leave(tx, agent_id, &claim.intent_key, Some(refused))?;
    if moved {
        tx.wake_outbox();
    }
    Ok(moved)
}

fn leave(
    tx: &mut Tx,
    agent_id: &str,
    intent_key: &str,
    refused: Option<Refused>,
) -> Result<bool, Rejection> {
    let Some(pin) = tx.get::<v1::Pin>(agent_id) else {
        return Ok(false);
    };
    let (account, live) = (pin.account_key.clone(), pin.generation);
    if refused
        .as_ref()
        .is_some_and(|refused| refused.pin_generation != live)
    {
        tracing::info!(%agent_id, account_id = %account, "no failover: the refused Send was authorized on an earlier pin");
        return Ok(false);
    }
    let closed = match Closed::of(tx, &account) {
        Ok(Some(closed)) => closed,
        Ok(None) => return Ok(false),
        // The gate refuses this agent's Send by name; the drain goes on for all others.
        Err(refusal) => {
            tracing::error!(%agent_id, account_id = %account, ?refusal, "the agent's account cannot be judged; the agent stays on it");
            return Ok(false);
        }
    };
    if resume_fence(tx, agent_id).is_some() {
        return Ok(false);
    }
    let Some((cause, reason)) = closed.departure() else {
        tracing::info!(code = "draining_account_kept", %agent_id, account_id = %account, "the account keeps its agents while it drains; dispatch refuses the message");
        return Ok(false);
    };
    let outcome = tx.savepoint(|tx| -> Result<(), Unmoved> {
        if let Some(refused) = &refused
            && !requeue_claim(tx, intent_key, refused.claim_generation)
                .map_err(DaemonError::from)?
        {
            return Err(Unmoved::ClaimMoved);
        }
        release_attempt_in_tx(tx, agent_id, intent_key);
        let moved =
            move_with_sends(tx, agent_id, &account, cause, reason).map_err(DaemonError::from)?;
        if !moved {
            return Err(Unmoved::Stays);
        }
        clear_overlay(tx, agent_id);
        Ok(())
    });
    let failed = |error: DaemonError| {
        tracing::error!(%agent_id, account_id = %account, ?closed, %error, "leaving a closed account failed");
        issue(IssueCode::Unsupported)
    };
    match outcome.map_err(failed)? {
        Ok(()) => {
            tracing::info!(%agent_id, account_id = %account, ?closed, "the agent left a closed account before its next turn");
            Ok(true)
        }
        Err(Unmoved::ClaimMoved) => Ok(false),
        Err(Unmoved::Stays) => {
            tracing::warn!(code = "closed_account_kept", %agent_id, account_id = %account, ?closed, "the agent stays on its closed account; dispatch refuses its message");
            Ok(false)
        }
        // One agent's refusal must not stop the drain for all others.
        Err(Unmoved::Failed(DaemonError::Rejected(refusal))) => {
            tracing::error!(code = "closed_account_kept", %agent_id, account_id = %account, ?closed, ?refusal, "the agent could not leave its closed account");
            Ok(false)
        }
        Err(Unmoved::Failed(error)) => Err(failed(error)),
    }
}
