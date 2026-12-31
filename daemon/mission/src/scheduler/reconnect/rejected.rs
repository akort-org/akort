//! `SetAccountStatus(ACTIVE)` on an account whose login the provider rejected: only a confirmed login lifts that mark.

use super::*;
use crate::mission::revision;
use crate::scheduler::credential::credential_restored_in_tx;

const LOGIN_REJECTED_REASON: &str = "the provider rejected this login; sign in again";

/// Decides `ACTIVE` for a marked account that is Active, Cooldown or Disconnected: without a confirmed login it is refused.
pub(in crate::scheduler) fn activate_rejected(
    tx: &mut Tx,
    account_id: &str,
    account: v1::Account,
    current: Status,
    evidence: Option<ReconnectEvidence>,
) -> Decision {
    let source = usable_source(tx, account_id, &account)?;
    let evidence = sign_ins_since(tx, &source, evidence);
    let (_, credential) = current_read(account_id, source.generation, evidence.clone())?;
    let CredentialCheck::Confirmed { epoch } = credential else {
        tracing::warn!(
            code = "reconnect_login_rejected",
            account_id,
            ?credential,
            "a reconnect is refused: the provider rejected this login"
        );
        return Err(issue(IssueCode::GateBlocked).with_reason(LOGIN_REJECTED_REASON));
    };
    let restored = lift(tx, account_id, source.generation, epoch)?;
    if current == Status::AccountStatusDisconnected {
        return reconnect(tx, account_id, restored, evidence);
    }
    if current == Status::AccountStatusActive {
        blockers::account_freed(tx, account_id, None);
    }
    let result = restored.r#ref.clone();
    Ok(Accepted::completed(revision(&result), result))
}

/// Lifts the mark of a turned off account if `evidence` confirms its login, and returns the account as it is then.
/// Anything else keeps the mark: turning an account on does not depend on its provider being reachable.
pub(in crate::scheduler) fn lift_if_confirmed(
    tx: &mut Tx,
    account_id: &str,
    evidence: Option<&ReconnectEvidence>,
) -> Result<v1::Account, Rejection> {
    let evidence = match accounts::get(tx.sql, account_id).map_err(pool_error)? {
        Some(source) => sign_ins_since(tx, &source, evidence.cloned()),
        None => {
            report_missing_source(account_id);
            None
        }
    };
    if let Some(ReconnectEvidence::Read {
        generation,
        credential: CredentialCheck::Confirmed { epoch },
        ..
    }) = evidence
    {
        return lift(tx, account_id, generation, epoch);
    }
    tracing::warn!(
        code = "rejected_account_turned_on",
        account_id,
        ?evidence,
        "an account is turned on although its login is still rejected; nothing starts on it"
    );
    stored(tx, account_id)
}

/// Clears the mark and wakes the held agents, unless the source or its login changed since it was confirmed.
fn lift(
    tx: &mut Tx,
    account_id: &str,
    generation: u64,
    epoch: u64,
) -> Result<v1::Account, Rejection> {
    if !accounts::confirm_credential(tx.sql, account_id, generation, epoch).map_err(pool_error)? {
        tracing::warn!(
            code = "confirmed_login_stale",
            account_id,
            generation,
            epoch,
            "a reconnect is refused: the account changed after its login was confirmed"
        );
        return Err(issue(IssueCode::RevisionConflict));
    }
    credential_restored_in_tx(tx, account_id)?;
    stored(tx, account_id)
}

fn stored(tx: &Tx, account_id: &str) -> Result<v1::Account, Rejection> {
    tx.get::<v1::Account>(account_id)
        .cloned()
        .ok_or_else(not_found)
}

#[cfg(test)]
mod tests;
