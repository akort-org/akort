// SPDX-License-Identifier: AGPL-3.0-only
//! Reads which login an account home holds, so one login is never added under two names.

use std::path::{Path, PathBuf};

use akort_proto::upstream_identity::{
    IdentityStrength, UpstreamIdentity, claude_account_files, is_placeholder_identity,
    upstream_identity,
};
use rusqlite::Connection;
use tokio::sync::OwnedMutexGuard;

use super::{
    AccountError, AccountLocks, AccountPool, AccountSource, Binding, NewAccount, list, writer_read,
};
use crate::daemon::AkortDaemon;
use crate::routing::local_import::{
    StagedCredentials, read_account_file, read_home_credentials, stage_detected_credentials,
};

/// One add per provider runs from its duplicate check through the writer's commit.
pub(super) async fn lock_provider(provider: &str) -> OwnedMutexGuard<()> {
    static LOCKS: std::sync::OnceLock<AccountLocks> = std::sync::OnceLock::new();
    LOCKS.get_or_init(AccountLocks::new).lock(provider).await
}

/// The login found in a CLI home.
#[derive(Clone)]
pub(super) struct LoginIdentity {
    best: UpstreamIdentity,
    /// From the credentials alone: a copy without the account file is still the same login.
    credentials_only: Option<UpstreamIdentity>,
}

impl LoginIdentity {
    fn is_same_login(&self, other: &Self) -> bool {
        let keys = |login: &Self| {
            let only = login.credentials_only.as_ref().map(|only| only.key.clone());
            [Some(login.best.key.clone()), only]
        };
        let others = keys(other);
        keys(self)
            .iter()
            .flatten()
            .any(|key| others.iter().flatten().any(|other| other == key))
    }

    /// The key `account` is stored under: a token changes over time, so it only ever replaces a placeholder.
    pub(super) fn apply(found: Option<&Self>, account: &mut NewAccount) {
        let strength = found.map(|login| login.best.strength);
        if let Some(login) = found
            && (strength != Some(IdentityStrength::Token)
                || is_placeholder_identity(&account.provider_account_id))
        {
            account.provider_account_id = login.best.key.clone();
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

/// `None` when `credentials` name no login. An account file that is missing or unreadable only lowers the strength.
fn identify(
    provider: &str,
    credentials: &[u8],
    home: &Path,
    owner_uid: u32,
) -> Option<LoginIdentity> {
    let credentials_only = upstream_identity(provider, credentials, None);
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
        upstream_identity(provider, credentials, Some(&bytes))
            .filter(|found| credentials_only.as_ref() != Some(found))
    });
    let best = with_file.or_else(|| credentials_only.clone())?;
    Some(LoginIdentity {
        best,
        credentials_only,
    })
}

/// Blocking: the login in an account home, `None` when it holds none this host can name.
pub(super) fn identify_home(provider: &str, home: &Path, owner_uid: u32) -> Option<LoginIdentity> {
    let credentials = read_home_credentials(provider, home, owner_uid)
        .inspect_err(
            |error| tracing::warn!(provider, %error, "account credentials not readable; its login is unknown"),
        )
        .ok()??;
    identify(provider, &credentials, home, owner_uid)
}

/// The enabled accounts whose stored key does not say which login they hold, with their homes.
pub(super) fn unproven_homes(
    sql: &Connection,
    provider: &str,
) -> Result<Vec<(String, PathBuf)>, AccountError> {
    let token_key = format!("{provider}-token:");
    let unproven = |row: &AccountSource| {
        let key = &row.provider_account_id;
        row.enabled && (is_placeholder_identity(key) || key.starts_with(&token_key))
    };
    Ok(list(sql, provider)?
        .into_iter()
        .filter(unproven)
        .filter_map(|row| match row.binding {
            Binding::Local { home_path } => Some((row.account_id, home_path)),
            _ => None,
        })
        .collect())
}

/// Blocking: the first of `homes` that holds the same login.
pub(super) fn find_same_login(
    provider: &str,
    login: &LoginIdentity,
    homes: Vec<(String, PathBuf)>,
    owner_uid: u32,
) -> Option<String> {
    homes.into_iter().find_map(|(account_id, home)| {
        identify_home(provider, &home, owner_uid)
            .is_some_and(|existing| existing.is_same_login(login))
            .then_some(account_id)
    })
}

pub(super) fn already_active(account: &NewAccount, active_account_id: String) -> AccountError {
    AccountError::AliasConflict {
        provider: account.provider.clone(),
        provider_account_id: account.provider_account_id.clone(),
        active_account_id,
    }
}

/// Credentials ready to copy; `_provider` keeps a second copy of the login out until this one is stored.
pub(super) struct AdmittedImport {
    pub(super) credentials: StagedCredentials,
    _provider: OwnedMutexGuard<()>,
}

/// Stages the credentials at `path`, gives `account` the identity they prove and refuses a login another enabled account holds.
pub(super) async fn admit_import(
    daemon: &AkortDaemon,
    pool: &AccountPool,
    account: &mut NewAccount,
    path: &str,
    enabled: bool,
) -> Result<AdmittedImport, AccountError> {
    if !matches!(account.binding, Binding::Local { .. }) {
        return Err(AccountError::Invalid {
            field: "import_source_path",
            reason: "only supported for Local account sources".into(),
        });
    }
    let failed = |error: tokio::task::JoinError| AccountError::Invalid {
        field: "import_source_path",
        reason: format!("credential staging failed: {error}"),
    };
    let owner_uid = pool.owner_uid;
    let (state_dir, provider) = (pool.state_dir.clone(), account.provider.clone());
    let source_home = PathBuf::from(path);
    let (credentials, login) = tokio::task::spawn_blocking(move || {
        let staged = stage_detected_credentials(&state_dir, &provider, &source_home, owner_uid)?;
        let login = staged
            .credentials()
            .and_then(|bytes| identify(&provider, bytes, &source_home, owner_uid));
        Ok::<_, AccountError>((staged, login))
    })
    .await
    .map_err(failed)??;
    LoginIdentity::apply(login.as_ref(), account);

    let provider = account.provider.clone();
    let lock = lock_provider(&provider).await;
    if let Some(login) = login.filter(|_| enabled) {
        let of = provider.clone();
        let homes = writer_read(daemon, move |sql| unproven_homes(sql, &of)).await?;
        let same = tokio::task::spawn_blocking(move || {
            find_same_login(&provider, &login, homes, owner_uid)
        });
        if let Some(active) = same.await.map_err(failed)? {
            return Err(already_active(account, active));
        }
    }
    Ok(AdmittedImport {
        credentials,
        _provider: lock,
    })
}
