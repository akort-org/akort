// SPDX-License-Identifier: AGPL-3.0-only
//! Reads which login an account home holds, so one login is never added under two names.

use std::path::{Path, PathBuf};

use akort_proto::upstream_identity::{
    IdentityStrength, UpstreamIdentity, claude_account_files, is_placeholder_identity,
    upstream_identity_keys,
};
use rusqlite::Connection;
use tokio::sync::OwnedMutexGuard;

use super::{AccountError, AccountLocks, Binding, NewAccount, list};
use crate::routing::local_import::{StagedCredentials, read_account_file, read_home_credentials};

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

/// `None` when `credentials` name no login. An account file that is missing or unreadable only yields fewer keys.
#[doc(hidden)]
pub fn identify(
    provider: &str,
    credentials: &[u8],
    home: &Path,
    owner_uid: u32,
) -> Option<LoginIdentity> {
    let own = upstream_identity_keys(provider, credentials, None);
    let account_files = match provider {
        "claude" => claude_account_files(home),
        _ => Vec::new(),
    };
    let with_file = account_files.iter().find_map(|path| {
        let bytes = read_account_file(path, owner_uid)
            .inspect_err(
                |error| tracing::warn!(provider, %error, "account file skipped while identifying a login"),
            )
            .ok()??;
        let keys = upstream_identity_keys(provider, credentials, Some(&bytes));
        (keys != own).then_some(keys)
    });
    let keys = with_file.unwrap_or(own);
    (!keys.is_empty()).then_some(LoginIdentity(keys))
}

fn read_login(
    provider: &str,
    home: &Path,
    owner_uid: u32,
) -> Result<Option<LoginIdentity>, AccountError> {
    let credentials = read_home_credentials(provider, home, owner_uid)?;
    Ok(credentials.and_then(|bytes| identify(provider, &bytes, home, owner_uid)))
}

/// Blocking: the login a sign-in left in its new home, `None` when it holds none this host can name.
#[doc(hidden)]
pub fn identify_home(provider: &str, home: &Path, owner_uid: u32) -> Option<LoginIdentity> {
    read_login(provider, home, owner_uid)
        .inspect_err(
            |error| tracing::warn!(provider, %error, "account credentials not readable; its login is unknown"),
        )
        .ok()?
}

/// An enabled Local account, as a new login is compared with it.
#[doc(hidden)]
pub struct ActiveAccount {
    account_id: String,
    stored_key: String,
    home: PathBuf,
}

impl ActiveAccount {
    /// Blocking: a home that cannot be read leaves only the stored key to compare.
    fn holds(&self, login: &LoginIdentity, provider: &str, owner_uid: u32) -> bool {
        login.has_key(&self.stored_key)
            || read_login(provider, &self.home, owner_uid)
                .inspect_err(|error| {
                    tracing::warn!(
                        account_id = %self.account_id,
                        provider,
                        %error,
                        "account home not readable; compared by its stored identity only"
                    );
                })
                .ok()
                .flatten()
                .is_some_and(|held| held.is_same_login(login))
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

/// Blocking: the first of `accounts` that holds the same login.
#[doc(hidden)]
pub fn find_same_login(
    provider: &str,
    login: &LoginIdentity,
    accounts: Vec<ActiveAccount>,
    owner_uid: u32,
) -> Option<String> {
    accounts
        .into_iter()
        .find(|account| account.holds(login, provider, owner_uid))
        .map(|account| account.account_id)
}

#[doc(hidden)]
pub fn already_active(account: &NewAccount, active_account_id: String) -> AccountError {
    AccountError::AliasConflict {
        provider: account.provider.clone(),
        provider_account_id: account.provider_account_id.clone(),
        active_account_id,
    }
}

/// Credentials ready to copy; `_provider` keeps a second copy of the login out until this one is stored.
#[doc(hidden)]
pub struct AdmittedImport {
    #[doc(hidden)]
    pub credentials: StagedCredentials,
    #[doc(hidden)]
    pub _provider: OwnedMutexGuard<()>,
}
