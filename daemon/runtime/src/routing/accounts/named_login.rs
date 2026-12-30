// SPDX-License-Identifier: AGPL-3.0-only
//! A first sign-in that carries a name: its home exists while the login runs, its account source only once that succeeded.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::Duration;

use akort_accounts::account_name::{NamedAccount, named_account};
use akort_daemon_mission::mission::blockers::AccountReach;
use rusqlite::{Connection, params};
use tokio::sync::OwnedMutexGuard;

use super::endpoint::ensure_flag_fits;
use super::identity::{self, LoginIdentity, UnreadLogin};
use super::login_process::offers_login;
use super::login_receipt::{LoginEnd, LoginReceipt, refused};
use super::{
    AccountError, AccountPool, AccountSource, Binding, LocalLoginOutcome, NewAccount, ProxyReads,
    account_admission_locks, atomic, get, load, login_pending, open_login_database, rejection,
    relogin_row, renewal, sync_routable_account_in_tx, write_label, writer_read,
};
use crate::bound::login_code;
use crate::daemon::{Actor, AkortDaemon, Command, admitted_while_draining};
use crate::error::{Rejection, conflict_with, gate_blocked, invalid, issue};
use crate::routing::cliproxy::cache_dir_key;
use crate::storage::{Tx, lookup_receipt};
use crate::v1;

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
    let (state_dir, account_id) = ensure_name_usable(tx, provider, name)?;
    if login_pending(&state_dir, &account_id) {
        return Err(sign_in_running(&account_id));
    }
    Ok(())
}

/// The canonical state dir of a host that has a sign-in for `provider`.
pub(crate) fn ensure_login_offered(tx: &Tx, provider: &str) -> Result<PathBuf, Rejection> {
    let state_dir = crate::scheduler::tx_state_dir(tx)
        .map(cache_dir_key)
        .ok_or_else(invalid)?;
    match offers_login(&state_dir, &tx.state().providers, provider) {
        true => Ok(state_dir),
        false => Err(issue(v1::IssueCode::Unsupported)),
    }
}

/// Everything a named sign-in needs besides that none is running under its name.
fn ensure_name_usable(tx: &Tx, provider: &str, name: &str) -> Result<(PathBuf, String), Rejection> {
    let account = named_account(provider, name).map_err(|_| invalid())?;
    let state_dir = ensure_login_offered(tx, provider)?;
    ensure_id_free(tx, &account.account_id)?;
    Ok((state_dir, account.account_id))
}

const METHOD: &str = <v1::LaunchLocalAccountLoginRequest as Command>::METHOD;

/// How long a new sign-in waits for the one it replaces; the writer refuses it if that one still runs.
const REPLACE_LIMIT: Duration = Duration::from_secs(15);

/// Keeps other launches and adds of the same account out until the writer has decided on this one.
#[derive(Default)]
pub(crate) struct LoginAdmission {
    _account: Option<OwnedMutexGuard<()>>,
}

/// Ends the pasted-code sign-in that `actor` left waiting under the same name or for the same account, so this one can take its place.
/// A launch the writer would refuse ends nothing. Only what changes while the old one ends can still refuse it:
/// an update that starts to drain, a revoked caller, a changed login override, or a shutdown.
pub(crate) async fn admit_login(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::LaunchLocalAccountLoginRequest,
) -> LoginAdmission {
    let account_id = match request.account_name.as_deref() {
        Some(name) => named_account(&request.provider_key, name).map(|account| account.account_id),
        None => Ok(request.source_id.clone()),
    };
    let Some(account_id) = account_id.ok().filter(|id| !id.is_empty()) else {
        return LoginAdmission::default();
    };
    let guard = account_admission_locks().lock(&account_id).await;
    let meta = request.meta.as_ref();
    let request_id = meta.map_or_else(String::new, |meta| meta.client_request_id.clone());
    let (actor, request) = (actor.clone(), request.clone());
    let draining = daemon.draining_flag();
    let replace = move |tx: &mut Tx| {
        let (principal, device) = (&actor.principal, &actor.device);
        let known = lookup_receipt(tx.sql, principal, device, tx.env, &request_id)
            .map_err(|error| rejection(error.into()))?;
        let refused = draining.load(Ordering::Acquire) && !admitted_while_draining(METHOD, &actor);
        // A replay starts nothing, so it must not end anything either.
        if known.is_some() || refused {
            return Ok(None);
        }
        let usable = match request.account_name.as_deref() {
            Some(name) => ensure_name_usable(tx, &request.provider_key, name),
            None => renewal::ensure_renewable(tx, &request),
        };
        let Ok((state_dir, _)) = usable else {
            return Ok(None);
        };
        if request.account_name.is_none() && relogin_row(tx.sql, &account_id).is_err() {
            return Ok(None);
        }
        Ok(login_code::replace(&state_dir, &actor, &account_id))
    };
    // On the writer thread, so that a launch decided before this one has its session open already.
    match daemon.host(replace).await {
        Ok(Ok(Some(outgoing))) => {
            let ended = tokio::time::timeout(REPLACE_LIMIT, outgoing.ended()).await;
            if ended.is_err() {
                tracing::warn!(
                    code = "login_replace_timeout",
                    "the replaced sign-in did not end in time"
                );
            }
        }
        Ok(Ok(None)) => {}
        Ok(Err(refused)) => {
            tracing::warn!(code = "login_replace_failed", issue = ?refused.issue(), "no earlier sign-in was replaced");
        }
        Err(status) => {
            tracing::warn!(code = "login_replace_failed", %status, "no earlier sign-in was replaced");
        }
    }
    LoginAdmission {
        _account: Some(guard),
    }
}

pub(crate) fn sign_in_running(account_id: &str) -> Rejection {
    gate_blocked(source_ref(account_id), 1)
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
pub(crate) struct NamedLogin {
    account: NamedAccount,
    daemon: Weak<AkortDaemon>,
}

impl NamedLogin {
    /// `None` runs no login at all, never an unnamed one.
    pub(crate) fn new(daemon: &AkortDaemon, provider: &str, name: &str) -> Option<Self> {
        let account = named_account(provider, name)
            .inspect_err(|reason| tracing::warn!(%reason, "named sign-in not started"))
            .ok()?;
        let Some(daemon) = daemon.self_weak() else {
            tracing::warn!("named sign-in not started: the daemon has no shared handle");
            return None;
        };
        Some(Self { account, daemon })
    }

    pub(crate) fn account_id(&self) -> &str {
        &self.account.account_id
    }

    /// Blocking: checks the id again, as a replayed request can outlive the account it added, then makes the home.
    pub(crate) fn prepare_home(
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
        Ok(NamedHome {
            pool: Arc::new(pool),
            account: self.account.clone(),
            daemon: self.daemon.clone(),
            provider: provider.to_owned(),
            home,
            remove_on_drop: created,
        })
    }
}

/// The home of a running named login. Dropping it before the account was added removes a home this login created.
pub(crate) struct NamedHome {
    pool: Arc<AccountPool>,
    account: NamedAccount,
    daemon: Weak<AkortDaemon>,
    provider: String,
    home: PathBuf,
    remove_on_drop: bool,
}

impl NamedHome {
    pub(crate) fn path(&self) -> &Path {
        &self.home
    }

    /// Adds the account once its login succeeded; on any other end the home is gone before the outcome shows.
    pub(crate) async fn settle(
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
            Err(error @ AccountError::LoginConflict { .. }) => {
                tracing::warn!(account_id = %new.account_id, %error, "signed-in account refused");
                self.forget_conflicting_home(&daemon).await;
                return refused(error.to_string(), LoginEnd::Refused(rejection(error)));
            }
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

    /// Removes the home even when an earlier sign-in left it, or every retry would meet the same files; never one that an account uses.
    async fn forget_conflicting_home(&mut self, daemon: &AkortDaemon) {
        let account_id = self.account.account_id.clone();
        let home = self.home.to_string_lossy().into_owned();
        // The pending sign-in keeps its id from being added until the home is gone.
        let used = move |sql: &Connection| {
            sql.query_row(
                "SELECT EXISTS (SELECT 1 FROM account_sources
                 WHERE account_id = ?1 COLLATE NOCASE OR home_path = ?2)",
                params![account_id, home],
                |row| row.get::<_, bool>(0),
            )
            .map_err(AccountError::from)
        };
        match writer_read(daemon, used).await {
            Ok(used) => self.remove_on_drop = !used,
            Err(error) => {
                self.remove_on_drop = false;
                tracing::warn!(home = %self.home.display(), %error, "not known whether an account uses this home; it is kept");
            }
        }
    }

    /// Gives `account` the identity its new home proves, and finds the account that already holds that login.
    async fn identify(
        &self,
        daemon: &AkortDaemon,
        account: &mut NewAccount,
    ) -> Result<Option<String>, AccountError> {
        let uid = self.pool.owner_uid();
        let unread = UnreadLogin::ByStoredKey;
        let (login, active) =
            same_login(daemon, &self.provider, &self.home, uid, None, unread).await?;
        LoginIdentity::apply(login.as_deref(), account);
        Ok(active)
    }

    fn remove(&self) -> Result<(), AccountError> {
        self.pool
            .remove_unfinished_home(&self.provider, &self.account.account_id)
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

/// The login in `home`, and the enabled account other than `except` that already holds it.
pub(super) async fn same_login(
    daemon: &AkortDaemon,
    provider: &str,
    home: &Path,
    owner_uid: u32,
    except: Option<&str>,
    unread: UnreadLogin,
) -> Result<(Option<Arc<LoginIdentity>>, Option<String>), AccountError> {
    let failed = |error: tokio::task::JoinError| AccountError::Invalid {
        field: "home_path",
        reason: format!("reading the signed-in home failed: {error}"),
    };
    let (of, home) = (provider.to_owned(), home.to_path_buf());
    let providers = Arc::clone(daemon.account_providers());
    let read = move || identity::identify_home(&*providers, &of, &home, owner_uid, unread);
    let login = tokio::task::spawn_blocking(read).await.map_err(failed)??;
    let Some(login) = login.map(Arc::new) else {
        return Ok((None, None));
    };
    let of = provider.to_owned();
    let mut accounts = writer_read(daemon, move |sql| identity::active_accounts(sql, &of)).await?;
    accounts.retain(|account| !except.is_some_and(|id| account.is(id)));
    let (of, held) = (provider.to_owned(), Arc::clone(&login));
    let providers = Arc::clone(daemon.account_providers());
    let find =
        move || identity::find_same_login(&*providers, &of, &held, accounts, owner_uid, unread);
    let active = tokio::task::spawn_blocking(find).await.map_err(failed)??;
    Ok((Some(login), active))
}

/// Keeps every other sign-in, add and enable of this provider out until the caller has committed, and refuses `account` when
/// another enabled account holds the login in its home. What a home without a readable login does is up to `unread`.
pub(crate) async fn admit_enabling(
    daemon: &AkortDaemon,
    owner_uid: u32,
    account: &NewAccount,
    unread: UnreadLogin,
) -> Result<OwnedMutexGuard<()>, AccountError> {
    let guard = identity::lock_provider(&account.provider).await;
    let Binding::Local { home_path } = &account.binding else {
        return Ok(guard);
    };
    let found = tokio::fs::symlink_metadata(home_path).await;
    if found.is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) {
        return Ok(guard);
    }
    let own = Some(account.account_id.as_str());
    let provider = &account.provider;
    match same_login(daemon, provider, home_path, owner_uid, own, unread).await? {
        (_, Some(active)) => Err(identity::already_active(account, active)),
        (_, None) => Ok(guard),
    }
}

/// The label of an account, or its id when it has none.
pub(super) async fn account_name(daemon: &AkortDaemon, account_id: String) -> String {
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
    ensure_flag_fits(tx, &account.account_id, &account.provider).map_err(rejection)?;
    let before = AccountReach::read(tx, &account.account_id)?;
    let (sql, now_ms) = (tx.sql, tx.now.timestamp_millis());
    let row = atomic(sql, || -> Result<AccountSource, AccountError> {
        account.priority = sql.query_row(
            "SELECT COALESCE(MIN(MAX(priority) + 1, ?2), 0) FROM account_sources WHERE provider = ?1",
            params![account.provider, u32::MAX],
            |row| row.get(0),
        )?;
        pool.insert_checked(sql, &account, true, &ProxyReads::none(), now_ms)?;
        write_label(sql, &account.account_id, label, false, now_ms)?;
        load(sql, &account.account_id)
    })
    .map_err(rejection)?;
    receipt.complete_in_tx(tx, &row)?;
    sync_routable_account_in_tx(tx, &row);
    before.retry_if_opened(tx, &row.account_id)?;
    Ok(())
}
