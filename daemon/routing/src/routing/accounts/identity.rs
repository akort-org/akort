// SPDX-License-Identifier: AGPL-3.0-only
//! Reads which login an account home holds, so one login is never added under two names.

use std::path::{Path, PathBuf};

use akort_accounts::upstream_identity::{
    IdentityStrength, UpstreamIdentity, is_placeholder_identity,
};
use akort_daemon_kernel::login_files::LoginConflict;
use rusqlite::Connection;
use tokio::sync::OwnedMutexGuard;

use super::{AccountError, AccountLocks, Binding, NewAccount, list};
use crate::routing::login_store::{FoundLogin, read_home_login};
use crate::routing::provider_port::AccountProviders;

/// One add per provider runs from its duplicate check through the writer's commit.
#[doc(hidden)]
pub async fn lock_provider(provider: &str) -> OwnedMutexGuard<()> {
    static LOCKS: std::sync::OnceLock<AccountLocks> = std::sync::OnceLock::new();
    LOCKS.get_or_init(AccountLocks::new).lock(provider).await
}

/// The login found in a CLI home: every key it yields, strongest first and never empty.
#[doc(hidden)]
pub struct LoginIdentity(Vec<UpstreamIdentity>);

impl LoginIdentity {
    fn has_key(&self, key: &str) -> bool {
        self.0.iter().any(|own| own.key == key)
    }

    fn is_same_login(&self, other: &Self) -> bool {
        other.0.iter().any(|identity| self.has_key(&identity.key))
    }

    /// The key `account` is stored under: a token changes over time, so it only ever replaces a placeholder.
    #[doc(hidden)]
    pub fn apply(found: Option<&Self>, account: &mut NewAccount) {
        let best = found.and_then(|login| login.0.first());
        let strength = best.map(|best| best.strength);
        if let Some(best) = best
            && (strength != Some(IdentityStrength::Token)
                || is_placeholder_identity(&account.provider_account_id))
        {
            account.provider_account_id = best.key.clone();
        }
        if matches!(strength, None | Some(IdentityStrength::Token)) {
            tracing::warn!(
                account_id = %account.account_id,
                provider = %account.provider,
                ?strength,
                "the login names no account; a later copy of it may not be recognised"
            );
        }
    }
}

/// Blocking: `None` when `login` names no account; an error only when its files name two.
#[doc(hidden)]
pub fn identify(
    providers: &dyn AccountProviders,
    login: &FoundLogin,
) -> Result<Option<LoginIdentity>, AccountError> {
    let keys =
        login
            .identify(providers)
            .map_err(|LoginConflict(reason)| AccountError::LoginConflict {
                provider: login.provider().to_owned(),
                reason,
            })?;
    Ok((!keys.is_empty()).then_some(LoginIdentity(keys)))
}

fn read_login(
    providers: &dyn AccountProviders,
    provider: &str,
    home: &Path,
    owner_uid: u32,
) -> Result<Option<LoginIdentity>, AccountError> {
    match read_home_login(providers, provider, home, owner_uid)? {
        Some(login) => identify(providers, &login),
        None => Ok(None),
    }
}

/// What a duplicate check makes of a home whose login it cannot read.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnreadLogin {
    /// Only its stored key is compared, so one broken home blocks no other account.
    ByStoredKey,
    /// An error: whether the login is a duplicate stays unknown.
    Refused,
}

/// Blocking: the login in an account's home, `None` when it holds none this host can name. An error when its files name two, and
/// for a home that cannot be read when `unread` says so.
#[doc(hidden)]
pub fn identify_home(
    providers: &dyn AccountProviders,
    provider: &str,
    home: &Path,
    owner_uid: u32,
    unread: UnreadLogin,
) -> Result<Option<LoginIdentity>, AccountError> {
    match read_login(providers, provider, home, owner_uid) {
        Err(error)
            if unread == UnreadLogin::ByStoredKey
                && !matches!(error, AccountError::LoginConflict { .. }) =>
        {
            tracing::warn!(provider, %error, "account credentials not readable; its login is unknown");
            Ok(None)
        }
        known => known,
    }
}

/// An enabled Local account, as a new login is compared with it.
#[doc(hidden)]
pub struct ActiveAccount {
    account_id: String,
    stored_key: String,
    home: PathBuf,
}

impl ActiveAccount {
    #[doc(hidden)]
    pub fn is(&self, account_id: &str) -> bool {
        self.account_id == account_id
    }

    /// Blocking: an error when its home cannot be read or its files name two accounts, unless the stored key already matches.
    /// A home that is gone holds no login.
    fn holds(
        &self,
        providers: &dyn AccountProviders,
        login: &LoginIdentity,
        provider: &str,
        owner_uid: u32,
    ) -> Result<bool, AccountError> {
        if login.has_key(&self.stored_key) {
            return Ok(true);
        }
        let found = std::fs::symlink_metadata(&self.home);
        if found.is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) {
            return Ok(false);
        }
        let held = read_login(providers, provider, &self.home, owner_uid)?;
        Ok(held.is_some_and(|held| held.is_same_login(login)))
    }
}

#[doc(hidden)]
pub fn active_accounts(
    sql: &Connection,
    provider: &str,
) -> Result<Vec<ActiveAccount>, AccountError> {
    let enabled = list(sql, provider)?.into_iter().filter(|row| row.enabled);
    Ok(enabled
        .filter_map(|row| match row.binding {
            Binding::Local { home_path } => Some(ActiveAccount {
                account_id: row.account_id,
                stored_key: row.provider_account_id,
                home: home_path,
            }),
            _ => None,
        })
        .collect())
}

/// Blocking: the first of `accounts` that holds the same login; when none does, an unread one is an error if `unread` says so.
#[doc(hidden)]
pub fn find_same_login(
    providers: &dyn AccountProviders,
    provider: &str,
    login: &LoginIdentity,
    accounts: Vec<ActiveAccount>,
    owner_uid: u32,
    unread: UnreadLogin,
) -> Result<Option<String>, AccountError> {
    let mut unknown = None;
    for account in accounts {
        match account.holds(providers, login, provider, owner_uid) {
            Ok(true) => return Ok(Some(account.account_id)),
            Ok(false) => {}
            Err(error) if unread == UnreadLogin::Refused => {
                tracing::error!(
                    code = "duplicate_login_unknown",
                    account_id = %account.account_id,
                    provider,
                    %error,
                    "login of an account home unknown; another account's login cannot be compared with it"
                );
                unknown.get_or_insert(AccountError::Invalid {
                    field: "home_path",
                    reason: format!(
                        "the login of account {} could not be compared",
                        account.account_id
                    ),
                });
            }
            Err(error) => tracing::warn!(
                account_id = %account.account_id,
                provider,
                %error,
                "login of an account home unknown; compared by its stored identity only"
            ),
        }
    }
    unknown.map_or(Ok(None), Err)
}

#[doc(hidden)]
pub fn already_active(account: &NewAccount, active_account_id: String) -> AccountError {
    AccountError::AliasConflict {
        provider: account.provider.clone(),
        provider_account_id: account.provider_account_id.clone(),
        active_account_id,
    }
}

/// A login ready to copy; `_provider` keeps a second copy of the login out until this one is stored.
#[doc(hidden)]
pub struct AdmittedImport {
    #[doc(hidden)]
    pub login: FoundLogin,
    #[doc(hidden)]
    pub _provider: OwnedMutexGuard<()>,
}

#[cfg(all(test, unix))]
mod tests;
