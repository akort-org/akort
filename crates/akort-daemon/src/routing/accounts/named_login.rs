// SPDX-License-Identifier: AGPL-3.0-only
//! A first sign-in that carries a name: its home exists while the login runs, its account source only once that succeeded.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use akort_proto::account_name::{NamedAccount, named_account};
use rusqlite::{Connection, params};

use super::identity::{self, LoginIdentity};
use super::login_receipt::{LoginEnd, LoginReceipt, refused};
use super::{
    AccountError, AccountPool, AccountSource, Binding, LocalLoginOutcome, NewAccount, ProxyReads,
    atomic, cache_dir_key, get, load, local_logins, login_config, open_login_database, rejection,
    sync_routable_account_in_tx, verify_isolated_cli_home, write_label, writer_read,
};
use crate::daemon::AkortDaemon;
use crate::error::{Rejection, conflict_with, gate_blocked, invalid, issue};
use crate::storage::Tx;
use crate::v1;

/// Where every account home lives, as `ListAccountSources` reports it.
pub(crate) fn accounts_root(state_dir: &Path) -> Option<String> {
    let root = cache_dir_key(state_dir).join("accounts");
    let shown = root.to_str().map(str::to_owned);
    if shown.is_none() {
        tracing::warn!(root = %root.display(), "the accounts folder is not UTF-8, so clients cannot show it");
    }
    shown
}

fn source_ref(account_id: &str) -> v1::Ref {
    v1::Ref {
        kind: "account_sources".into(),
        id: account_id.to_owned(),
        ..Default::default()
    }
}

/// Refuses a named sign-in the host cannot run, one whose id any account has, and one already signing in.
/// The writer runs this and claims each login right after its commit, so two sign-ins never pass together.
pub(crate) fn admit_named_login(tx: &Tx, provider: &str, name: &str) -> Result<(), Rejection> {
    let account = named_account(provider, name).map_err(|_| invalid())?;
    let state_dir = crate::scheduler::tx_state_dir(tx)
        .map(cache_dir_key)
        .ok_or_else(invalid)?;
    if !login_config(&state_dir).commands.contains_key(provider) {
        return Err(issue(v1::IssueCode::Unsupported));
    }
    ensure_id_free(tx, &account.account_id)?;
    if login_pending(&state_dir, &account.account_id) {
        return Err(sign_in_running(&account.account_id));
    }
    Ok(())
}

pub(super) fn sign_in_running(account_id: &str) -> Rejection {
    gate_blocked(source_ref(account_id), 1)
}

/// Whether a login that is still running owns `account_id`. `state_dir` is canonical.
pub(super) fn login_pending(state_dir: &Path, account_id: &str) -> bool {
    let logins = local_logins().0.lock();
    logins.statuses.iter().any(|((dir, _), status)| {
        dir == state_dir
            && status.outcome == LocalLoginOutcome::Running
            && status.source_id.eq_ignore_ascii_case(account_id)
    })
}

/// Ids are compared without case, because their homes share one folder on a case-insensitive disk.
fn source_exists(sql: &Connection, account_id: &str) -> rusqlite::Result<bool> {
    sql.query_row(
        "SELECT EXISTS (SELECT 1 FROM account_sources WHERE account_id = ?1 COLLATE NOCASE)",
        params![account_id],
        |row| row.get(0),
    )
}

fn ensure_id_free(tx: &Tx, account_id: &str) -> Result<(), Rejection> {
    let source = source_exists(tx.sql, account_id).map_err(|error| rejection(error.into()))?;
    let mut accounts = tx.rows::<v1::Account>().keys();
    if source || accounts.any(|id| id.eq_ignore_ascii_case(account_id)) {
        return Err(conflict_with(
            v1::IssueCode::RevisionConflict,
            source_ref(account_id),
        ));
    }
    Ok(())
}

/// The account a login adds, and the daemon that will add it.
pub(super) struct NamedLogin {
    account: NamedAccount,
    daemon: Weak<AkortDaemon>,
}

impl NamedLogin {
    /// `None` runs no login at all, never an unnamed one.
    pub(super) fn new(daemon: &AkortDaemon, provider: &str, name: &str) -> Option<Self> {
        let account = named_account(provider, name)
            .inspect_err(|reason| tracing::warn!(%reason, "named sign-in not started"))
            .ok()?;
        let Some(daemon) = daemon.self_weak() else {
            tracing::warn!("named sign-in not started: the daemon has no shared handle");
            return None;
        };
        Some(Self { account, daemon })
    }

    pub(super) fn account_id(&self) -> &str {
        &self.account.account_id
    }

    pub(super) fn daemon(&self) -> Weak<AkortDaemon> {
        self.daemon.clone()
    }

    /// Blocking: checks the id again, as a replayed request can outlive the account it added, then makes the home.
    pub(super) fn prepare_home(
        &self,
        pool: AccountPool,
        database: &Path,
        provider: &str,
    ) -> Result<NamedHome, LocalLoginOutcome> {
        let refused = |reason: &'static str| LocalLoginOutcome::Refused {
            reason: reason.into(),
        };
        let taken = open_login_database(database)
            .and_then(|sql| source_exists(&sql, self.account_id()))
            .map_err(|error| {
                tracing::warn!(%error, "named sign-in lookup failed");
                refused("account lookup failed")
            })?;
        if taken {
            return Err(refused("account already exists"));
        }
        let (home, created) = pool
            .create_local_home(provider, self.account_id())
            .map_err(|error| {
                tracing::warn!(%error, "named sign-in has no isolated home");
                refused("isolated home unavailable")
            })?;
        if !created {
            tracing::warn!(home = %home.display(), "signing in to a folder an unfinished sign-in left behind");
        }
        let home = NamedHome {
            pool: Arc::new(pool),
            account: self.account.clone(),
            daemon: self.daemon.clone(),
            provider: provider.to_owned(),
            home,
            remove_on_drop: created,
        };
        verify_isolated_cli_home(home.path(), &[])
            .map_err(|_| refused("isolated home overlaps a live CLI home"))?;
        Ok(home)
    }
}

/// The home of a running named login. Dropping it before the account was added removes a home this login created.
pub(super) struct NamedHome {
    pool: Arc<AccountPool>,
    account: NamedAccount,
    daemon: Weak<AkortDaemon>,
    provider: String,
    home: PathBuf,
    remove_on_drop: bool,
}

impl NamedHome {
    pub(super) fn path(&self) -> &Path {
        &self.home
    }

    /// Adds the account once its login succeeded; on any other end the home is gone before the outcome shows.
    pub(super) async fn settle(
        mut self,
        outcome: LocalLoginOutcome,
        receipt: LoginReceipt,
    ) -> (LocalLoginOutcome, LoginEnd) {
        let ended = match outcome {
            LocalLoginOutcome::Succeeded => self.add_account(receipt).await,
            other => (other, LoginEnd::failed()),
        };
        if let Err(error) = tokio::task::spawn_blocking(move || drop(self)).await {
            tracing::warn!(%error, "sign-in cleanup did not finish");
        }
        ended
    }

    async fn add_account(&mut self, receipt: LoginReceipt) -> (LocalLoginOutcome, LoginEnd) {
        const NOT_ADDED: &str = "account could not be added";
        let Some(daemon) = self.daemon.upgrade() else {
            return refused(NOT_ADDED, LoginEnd::failed());
        };
        let mut new = NewAccount {
            account_id: self.account.account_id.clone(),
            provider: self.provider.clone(),
            provider_account_id: self.account.upstream_identity.clone(),
            priority: 0,
            binding: Binding::Local {
                home_path: self.home.clone(),
            },
        };
        let _provider = identity::lock_provider(&self.provider).await;
        let active = match self.identify(&daemon, &mut new).await {
            Ok(active) => active,
            Err(error) => {
                tracing::warn!(account_id = %new.account_id, %error, "signed-in account not checked for a duplicate; not added");
                return refused(NOT_ADDED, LoginEnd::failed());
            }
        };
        let (pool, label) = (Arc::clone(&self.pool), self.account.label.clone());
        // Kept while the commit is in flight: this future may be dropped after the account was stored.
        let created = std::mem::take(&mut self.remove_on_drop);
        let added = daemon
            .host(move |tx| add_in_tx(tx, &pool, new, &label, active, &receipt))
            .await;
        match added {
            Ok(Ok(())) => (LocalLoginOutcome::Succeeded, LoginEnd::Settled),
            Ok(Err(rejection)) => {
                self.remove_on_drop = created;
                tracing::warn!(account_id = %self.account.account_id, issue = ?rejection.issue(), "signed-in account refused");
                let reason = match &rejection.issue().blockers {
                    Some(active) => {
                        let name = account_name(&daemon, active.id.clone()).await;
                        Cow::from(format!("Already connected as {name}"))
                    }
                    None => NOT_ADDED.into(),
                };
                refused(reason, LoginEnd::Refused(rejection))
            }
            Err(status) => {
                tracing::warn!(account_id = %self.account.account_id, %status, "signed-in account not confirmed; its home is kept");
                refused(NOT_ADDED, LoginEnd::failed())
            }
        }
    }

    /// Gives `account` the identity its new home proves, and finds the unproven account that already holds that login.
    async fn identify(
        &self,
        daemon: &AkortDaemon,
        account: &mut NewAccount,
    ) -> Result<Option<String>, AccountError> {
        let failed = |error: tokio::task::JoinError| AccountError::Invalid {
            field: "home_path",
            reason: format!("reading the signed-in home failed: {error}"),
        };
        let owner_uid = self.pool.owner_uid;
        let (provider, home) = (self.provider.clone(), self.home.clone());
        let read = move || identity::identify_home(&provider, &home, owner_uid);
        let login = tokio::task::spawn_blocking(read).await.map_err(failed)?;
        LoginIdentity::apply(login.as_ref(), account);
        let Some(login) = login else {
            return Ok(None);
        };
        let provider = self.provider.clone();
        let homes =
            writer_read(daemon, move |sql| identity::unproven_homes(sql, &provider)).await?;
        let provider = self.provider.clone();
        let find = move || identity::find_same_login(&provider, &login, homes, owner_uid);
        tokio::task::spawn_blocking(find).await.map_err(failed)
    }

    fn remove(&self) -> Result<(), AccountError> {
        self.pool
            .dir_chain(&[&self.provider, &self.account.account_id], false)?;
        std::fs::remove_dir_all(&self.home).map_err(super::io_error)?;
        self.pool.pins().remove(&self.home);
        Ok(())
    }
}

impl Drop for NamedHome {
    fn drop(&mut self) {
        if self.remove_on_drop
            && let Err(error) = self.remove()
        {
            tracing::warn!(home = %self.home.display(), %error, "failed to remove the home of an unfinished sign-in");
        }
    }
}

/// The label of an account, or its id when it has none.
async fn account_name(daemon: &AkortDaemon, account_id: String) -> String {
    let id = account_id.clone();
    match writer_read(daemon, move |sql| get(sql, &id)).await {
        Ok(Some(row)) if !row.label.is_empty() => row.label,
        Ok(_) => account_id,
        Err(error) => {
            tracing::warn!(%error, "label lookup failed; the account is named by its id");
            account_id
        }
    }
}

/// Adds the account last in its provider's sign-in order and completes the sign-in's receipt with it.
fn add_in_tx(
    tx: &mut Tx,
    pool: &AccountPool,
    mut account: NewAccount,
    label: &str,
    active: Option<String>,
    receipt: &LoginReceipt,
) -> Result<(), Rejection> {
    if let Some(active) = active {
        return Err(rejection(identity::already_active(&account, active)));
    }
    ensure_id_free(tx, &account.account_id)?;
    let (sql, now_ms) = (tx.sql, tx.now.timestamp_millis());
    let row = atomic(sql, || -> Result<AccountSource, AccountError> {
        account.priority = sql.query_row(
            "SELECT COALESCE(MIN(MAX(priority) + 1, ?2), 0) FROM account_sources WHERE provider = ?1",
            params![account.provider, u32::MAX],
            |row| row.get(0),
        )?;
        pool.insert_checked(sql, &account, true, &ProxyReads::new(), now_ms)?;
        write_label(sql, &account.account_id, label, false, now_ms)?;
        load(sql, &account.account_id)
    })
    .map_err(rejection)?;
    receipt.complete_in_tx(tx, &row)?;
    sync_routable_account_in_tx(tx, &row);
    Ok(())
}
