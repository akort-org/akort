// SPDX-License-Identifier: AGPL-3.0-only
//! Admission checks for adding a provider's keyless Local account without a login.

use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;

use akort_daemon_routing::routing::accounts::{AccountError, AccountPool, Binding, NewAccount};
use akort_daemon_routing::routing::login_store::read_home_login;
use akort_daemon_routing::routing::provider_port::AccountProviders;

use crate::error::DaemonError;
use crate::v1;

/// Validates a `keyless = true` add (refusing missing hooks or logged-in homes) and returns `true` when `admit_add` should skip `admit_enabling`.
pub(crate) async fn admit_keyless_add(
    providers: &Arc<dyn AccountProviders>,
    pool: &AccountPool,
    request: &v1::AddAccountSourceRequest,
    account: &mut NewAccount,
    label: &mut String,
) -> Result<bool, AccountError> {
    if !request.keyless {
        return Ok(false);
    }
    let Some(entry) = providers.keyless(&account.provider) else {
        tracing::warn!(
            code = "keyless_account_unsupported",
            provider = %account.provider,
            "keyless account source refused: provider has no keyless hook"
        );
        return Err(AccountError::Invalid {
            field: "keyless",
            reason: format!("{} offers no keyless account", account.provider),
        });
    };
    if request
        .import_source_path
        .as_deref()
        .is_some_and(|path| !path.is_empty())
    {
        return Err(AccountError::Invalid {
            field: "import_source_path",
            reason: "a keyless account cannot import a login".into(),
        });
    }
    if !matches!(account.binding, Binding::Local { .. }) {
        return Err(AccountError::Invalid {
            field: "kind",
            reason: "a keyless account must be a Local source".into(),
        });
    }
    let explicit_id = request
        .source
        .as_ref()
        .and_then(|source| source.r#ref.as_ref())
        .map_or("", |r| r.id.as_str());
    if explicit_id.is_empty() {
        account.account_id = entry.account_id.to_owned();
        if request
            .source
            .as_ref()
            .and_then(|source| source.home_path.as_deref())
            .is_none_or(str::is_empty)
        {
            account.binding = Binding::Local {
                home_path: pool.local_home(&account.provider, &account.account_id),
            };
        }
    } else if explicit_id != entry.account_id {
        return Err(AccountError::Invalid {
            field: "account_id",
            reason: format!(
                "keyless account for {} must use id {}",
                account.provider, entry.account_id
            ),
        });
    }
    if account.provider_account_id.is_empty() {
        account.provider_account_id = entry.account_id.to_owned();
    }
    if label.is_empty() {
        *label = entry.label.to_owned();
    }
    let Binding::Local { home_path } = &account.binding else {
        unreachable!("checked Local binding above");
    };
    ensure_no_login(providers, pool.owner_uid(), account, home_path).await?;
    Ok(true)
}

/// Whether this account is the one its provider offers without a login.
pub(crate) fn is_keyless(
    providers: &dyn AccountProviders,
    provider: &str,
    account_id: &str,
) -> bool {
    providers
        .keyless(provider)
        .is_some_and(|entry| entry.account_id == account_id)
}

/// Whether `account` is a keyless one that may be turned on: there is no login to compare, and its home must still hold none.
pub(crate) async fn admit_keyless_enable(
    providers: &Arc<dyn AccountProviders>,
    owner_uid: u32,
    account: &NewAccount,
) -> Result<bool, AccountError> {
    let Binding::Local { home_path } = &account.binding else {
        return Ok(false);
    };
    if !is_keyless(&**providers, &account.provider, &account.account_id) {
        return Ok(false);
    }
    ensure_no_login(providers, owner_uid, account, home_path).await?;
    Ok(true)
}

/// The caller holds the account's admission lock, so no login is written behind this check.
async fn ensure_no_login(
    providers: &Arc<dyn AccountProviders>,
    owner_uid: u32,
    account: &NewAccount,
    home: &Path,
) -> Result<(), AccountError> {
    let found = tokio::fs::symlink_metadata(home).await;
    if found.is_err_and(|error| error.kind() == ErrorKind::NotFound) {
        return Ok(());
    }
    let (reader, provider) = (Arc::clone(providers), account.provider.clone());
    let home = home.to_path_buf();
    let login =
        tokio::task::spawn_blocking(move || read_home_login(&*reader, &provider, &home, owner_uid))
            .await
            .map_err(|error| {
                AccountError::Daemon(DaemonError::Invalid(format!(
                    "keyless home check did not finish: {error}"
                )))
            })??;
    if login.is_none() {
        return Ok(());
    }
    tracing::warn!(
        code = "keyless_home_has_login",
        provider = %account.provider,
        account_id = %account.account_id,
        "keyless account source refused: home already holds a login"
    );
    Err(AccountError::Invalid {
        field: "home_path",
        reason: format!(
            "keyless account {} must have no login, but its home already holds one",
            account.account_id
        ),
    })
}

#[cfg(all(test, unix))]
mod enable_tests;
#[cfg(all(test, unix))]
mod tests;
