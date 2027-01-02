// SPDX-License-Identifier: AGPL-3.0-only
//! A sign-in into the home of an account that exists already. That home stays, whatever the sign-in leaves in it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use akort_daemon_kernel::mesh::credential_row::ACCOUNT_HOLD;
use akort_daemon_mission::mission::blockers::AccountReach;
use rusqlite::{OptionalExtension, params};

use super::identity::{self, UnreadLogin};
use super::login_receipt::{LoginEnd, LoginReceipt, refused};
use super::named_login::{account_name, ensure_login_offered, same_login, sign_in_running};
use super::{
    AccountError, LocalLoginOutcome, advance_credential_epoch, disable, get, rejection,
    sync_routable_account_in_tx,
};
use crate::bound::login_code;
use crate::daemon::AkortDaemon;
use crate::error::{Rejection, invalid, issue, not_found};
use crate::scheduler::credential::credential_restored_in_tx;
use crate::storage::Tx;
use crate::v1;

const NOT_DISABLED: &str =
    "the renewed login belongs to another account, and this one could not be turned off";

/// How long a refused renewal waits for a token refresh before it gives up on disabling the account.
pub(crate) const FENCE_LIMIT: Duration = Duration::from_secs(30);

const NOT_SETTLED: &str = "the renewed login could not be checked";

/// The canonical state dir of a host that can renew the Local account `request` names, and its provider.
pub(crate) fn ensure_renewable(
    tx: &Tx,
    request: &v1::LaunchLocalAccountLoginRequest,
) -> Result<(PathBuf, String), Rejection> {
    let row: Option<(String, String)> = tx
        .sql
        .query_row(
            "SELECT provider, source_kind FROM account_sources WHERE account_id = ?1",
            params![request.source_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| {
            tracing::warn!(%error, "the account to sign in to again was not read");
            issue(v1::IssueCode::Unsupported)
        })?;
    let (provider, kind) = row.ok_or_else(not_found)?;
    if kind != "local" || !(request.provider_key.is_empty() || request.provider_key == provider) {
        return Err(invalid());
    }
    Ok((ensure_login_offered(tx, &provider)?, provider))
}

/// Refuses a renewal while a pasted-code one of the same account runs: both would write into one home.
pub(crate) fn admit_renewal(
    tx: &Tx,
    request: &v1::LaunchLocalAccountLoginRequest,
) -> Result<(), Rejection> {
    let (state_dir, _) = ensure_renewable(tx, request)?;
    match login_code::is_running(&state_dir, &request.source_id) {
        true => Err(sign_in_running(&request.source_id)),
        false => Ok(()),
    }
}

/// The renewed account and the login its CLI just wrote, which `check_saved` found to be a new one.
pub(crate) struct Renewed<'a> {
    pub(crate) account_id: &'a str,
    pub(crate) provider: &'a str,
    pub(crate) home: &'a Path,
    pub(crate) owner_uid: u32,
    pub(crate) fence_limit: Duration,
}

impl Renewed<'_> {
    /// Completes the receipt, unless the new login is one an enabled account holds or names two people: then the account is disabled
    /// with the refusal, because its home already holds that login.
    pub(crate) async fn settle(self, receipt: LoginReceipt) -> (LocalLoginOutcome, LoginEnd) {
        let Some(daemon) = receipt.daemon() else {
            return refused(NOT_SETTLED, LoginEnd::failed());
        };
        let provider_lock = identity::lock_provider(self.provider).await;
        let own = Some(self.account_id);
        let unread = UnreadLogin::ByStoredKey;
        let same = same_login(
            &daemon,
            self.provider,
            self.home,
            self.owner_uid,
            own,
            unread,
        )
        .await;
        let conflict = match same {
            Ok((_, None)) => return self.complete(&daemon, receipt).await,
            Ok((_, Some(active))) => AccountError::AliasConflict {
                provider: self.provider.to_owned(),
                provider_account_id: String::new(),
                active_account_id: active,
            },
            Err(error @ AccountError::LoginConflict { .. }) => error,
            Err(error) => {
                tracing::warn!(account_id = self.account_id, %error, "renewed login not compared with the other accounts");
                return refused(NOT_SETTLED, LoginEnd::failed());
            }
        };
        let reason = match &conflict {
            AccountError::AliasConflict {
                active_account_id, ..
            } => {
                let name = account_name(&daemon, active_account_id.clone()).await;
                format!("Already connected as {name}")
            }
            other => other.to_string(),
        };
        // Only an enable needs the lock, and waiting for a refresh would hold up the provider's other accounts.
        drop(provider_lock);
        self.disable(&daemon, receipt, conflict, reason).await
    }

    /// A new login ends the rejection of the old one in the transaction that tells the client so.
    async fn complete(
        &self,
        daemon: &AkortDaemon,
        receipt: LoginReceipt,
    ) -> (LocalLoginOutcome, LoginEnd) {
        let id = self.account_id.to_owned();
        let completed = daemon
            .host(move |tx| {
                let row = get(tx.sql, &id).map_err(rejection)?.ok_or_else(not_found)?;
                receipt.complete_in_tx(tx, &row)?;
                let before = AccountReach::read(tx, &id)?;
                advance_credential_epoch(tx.sql, &id).map_err(rejection)?;
                credential_restored_in_tx(tx, &id)?;
                before.retry_if_opened(tx, &id)
            })
            .await;
        match completed {
            Ok(Ok(())) => (LocalLoginOutcome::Succeeded, LoginEnd::Settled),
            Ok(Err(rejection)) if rejection.code() == Some(v1::IssueCode::NotFound) => {
                tracing::warn!(account_id = self.account_id, issue = ?rejection.issue(), "renewed account is gone");
                refused("the account was removed meanwhile", LoginEnd::failed())
            }
            Ok(Err(rejection)) => {
                tracing::error!(
                    code = "renewed_login_not_recorded",
                    account_id = self.account_id,
                    issue = ?rejection.issue(),
                    "the renewed login was saved, but the account could not be opened again"
                );
                refused(NOT_SETTLED, LoginEnd::failed())
            }
            Err(status) => {
                tracing::warn!(account_id = self.account_id, %status, "renewed login not confirmed");
                refused(NOT_SETTLED, LoginEnd::failed())
            }
        }
    }

    /// Disables the account together with the refusal; the receipt never says so when that did not happen.
    async fn disable(
        &self,
        daemon: &AkortDaemon,
        receipt: LoginReceipt,
        conflict: AccountError,
        reason: String,
    ) -> (LocalLoginOutcome, LoginEnd) {
        let refusal = rejection(conflict);
        let deadline = tokio::time::Instant::now() + self.fence_limit;
        let mut shutdown = daemon.shutdown_receiver();
        let hold_ended = daemon.wakes().on(&[ACCOUNT_HOLD]);
        loop {
            let id = self.account_id.to_owned();
            let (receipt, refusal) = (receipt.clone(), refusal.clone());
            let settled = daemon
                .host(move |tx| {
                    disable_in_tx(tx, &id)?;
                    receipt.refuse_in_tx(tx, refusal)
                })
                .await;
            let error = match settled {
                Ok(Ok(())) => {
                    tracing::warn!(
                        code = "renewed_login_conflict",
                        account_id = self.account_id,
                        "the renewed login belongs elsewhere; the account is disabled"
                    );
                    return refused(reason, LoginEnd::Settled);
                }
                // A token refresh, a transfer or a move holds the account; it can be disabled once that is over.
                Ok(Err(error))
                    if error.code() == Some(v1::IssueCode::GateBlocked)
                        && tokio::time::Instant::now() < deadline
                        && !*shutdown.borrow() =>
                {
                    tokio::select! {
                        _ = shutdown.wait_for(|stopped| *stopped) => {}
                        () = hold_ended.notified() => {}
                        () = tokio::time::sleep_until(deadline) => {}
                    }
                    continue;
                }
                Ok(Err(error)) => format!("{:?}", error.issue()),
                Err(status) => status.to_string(),
            };
            tracing::error!(
                code = "renewed_login_conflict",
                account_id = self.account_id,
                %error,
                "the renewed login belongs elsewhere, but the account could not be disabled"
            );
            return refused(NOT_DISABLED, LoginEnd::failed());
        }
    }
}

/// As when the owner disables it. One that is disabled or gone already stays so.
fn disable_in_tx(tx: &mut Tx, account_id: &str) -> Result<(), Rejection> {
    let row = get(tx.sql, account_id).map_err(rejection)?;
    if row.is_some_and(|row| row.enabled) {
        let now_ms = tx.now.timestamp_millis();
        let row = disable(tx.sql, account_id, now_ms).map_err(rejection)?;
        sync_routable_account_in_tx(tx, &row);
    }
    Ok(())
}
