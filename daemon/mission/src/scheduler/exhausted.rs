//! A Send of an agent whose account has run out of quota since its last turn: the agent moves before the Send runs.

use akort_proto::v1;
use akort_proto::v1::{AccountLifecycleStatus as Status, ErrorClass, IssueCode};
use rusqlite::params;

use super::accounts::used_fraction;
use super::overlay::clear_overlay;
use super::rollover::move_with_sends;
use crate::error::{DaemonError, Rejection, issue};
use crate::harness::session_store::{OutboxClaim, resume_fence};
use crate::mission::{OUTBOX_KIND_SEND, requeue_claim};
use crate::restart_keys::release_attempt_in_tx;
use crate::state::{DaemonState, account_status};
use crate::storage::Tx;

/// Why the savepoint of a move unwound: the agent, its Send and its attempt are as they were.
enum Unmoved {
    ClaimMoved,
    NobodyAdmits,
    Failed(DaemonError),
}

impl From<DaemonError> for Unmoved {
    fn from(error: DaemonError) -> Self {
        Self::Failed(error)
    }
}

/// Whether dispatch refuses the account for its quota: it cools down until its reset, or a window is fully used.
fn out_of_quota(state: &DaemonState, account_key: &str) -> bool {
    let account = state.get::<v1::Account>(account_key);
    account.and_then(account_status) == Some(Status::AccountStatusCooldown)
        || used_fraction(state, account_key) >= 1.0
}

/// Call it before the pending Send `intent_key` is claimed. `true` when the agent left its exhausted account; the
/// Send's row then names the new pin. `false` leaves everything as it was, and dispatch refuses the Send by name.
pub(crate) fn leave_before_claim(
    tx: &mut Tx,
    agent_id: &str,
    intent_key: &str,
) -> Result<bool, Rejection> {
    leave(tx, agent_id, intent_key, None)
}

/// The account ran out between the claim and the delivery, so the gate refused a Send no provider has seen. `true`
/// when the agent left that account with the Send pending again; `false` leaves the claim and its attempt as they were.
#[doc(hidden)]
pub fn requeue_off_exhausted_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    claim: &OutboxClaim,
) -> Result<bool, Rejection> {
    let generation = Some(claim.claim_generation);
    let moved = leave(tx, agent_id, &claim.intent_key, generation)?;
    if moved {
        tx.wake_outbox();
    }
    Ok(moved)
}

fn leave(
    tx: &mut Tx,
    agent_id: &str,
    intent_key: &str,
    claimed: Option<u64>,
) -> Result<bool, Rejection> {
    let pin = tx.get::<v1::Pin>(agent_id);
    let Some(account) = pin.map(|pin| pin.account_key.clone()) else {
        return Ok(false);
    };
    if !out_of_quota(tx.state(), &account) || resume_fence(tx, agent_id).is_some() {
        return Ok(false);
    }
    if other_delivery_open(tx, agent_id, intent_key)? {
        tracing::info!(%agent_id, account_id = %account, "no failover: another delivery belongs to the current pin");
        return Ok(false);
    }
    let outcome = tx.savepoint(|tx| -> Result<(), Unmoved> {
        if let Some(generation) = claimed
            && !requeue_claim(tx, intent_key, generation).map_err(DaemonError::from)?
        {
            return Err(Unmoved::ClaimMoved);
        }
        release_attempt_in_tx(tx, agent_id, intent_key);
        let cause = ErrorClass::MacroQuotaExhausted;
        let moved = move_with_sends(tx, agent_id, &account, cause, "account_exhausted")
            .map_err(DaemonError::from)?;
        if !moved {
            return Err(Unmoved::NobodyAdmits);
        }
        clear_overlay(tx, agent_id);
        Ok(())
    });
    let failed = |error: DaemonError| {
        tracing::error!(%agent_id, account_id = %account, %error, "leaving an exhausted account failed");
        issue(IssueCode::Unsupported)
    };
    match outcome.map_err(failed)? {
        Ok(()) => {
            tracing::info!(%agent_id, account_id = %account, "the agent left an exhausted account before its next turn");
            Ok(true)
        }
        Err(Unmoved::ClaimMoved) => Ok(false),
        Err(Unmoved::NobodyAdmits) => {
            tracing::warn!(code = "exhausted_account_kept", %agent_id, account_id = %account, "no other account admits the agent; dispatch refuses its message");
            Ok(false)
        }
        // One agent's refusal must not stop the drain for all others.
        Err(Unmoved::Failed(DaemonError::Rejected(refusal))) => {
            tracing::error!(code = "exhausted_account_kept", %agent_id, account_id = %account, ?refusal, "the agent could not leave its exhausted account");
            Ok(false)
        }
        Err(Unmoved::Failed(error)) => Err(failed(error)),
    }
}

/// Another attempt or claimed Send of the agent is bound to the current pin and would be lost on a new one.
fn other_delivery_open(tx: &Tx, agent_id: &str, intent_key: &str) -> Result<bool, Rejection> {
    let meta = tx.internal_ref().agents.get(agent_id);
    let attempt = meta.and_then(|meta| meta.active_attempt.as_ref());
    if attempt.is_some_and(|attempt| attempt.intent_key != intent_key) {
        return Ok(true);
    }
    tx.sql
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM outbox WHERE kind = ?1 AND target_kind = 'agents' AND target_id = ?2
             AND state = 'claimed' AND intent_key != ?3)",
            params![OUTBOX_KIND_SEND, agent_id, intent_key],
            |row| row.get(0),
        )
        .map_err(|error| {
            tracing::error!(%agent_id, %error, "the agent's claimed Sends cannot be read");
            issue(IssueCode::Unsupported)
        })
}
