//! `StoreAccountSecret`: the two keys of a CLIProxy account. The daemon reads the management key, agents get the client key, and the two never match.

use std::sync::Arc;

use akort_daemon_kernel::mesh::SecretVault;
use akort_daemon_mission::mission::blockers::AccountReach;
use tonic::Status;
use zeroize::Zeroizing;

use super::writer_read;
use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::routing::accounts::{
    AccountError, AccountSource, Binding, ClientSlot, NewAccount, SecretScheme,
    account_admission_locks, account_secret_ref, active_slot, as_new, client_secret_ref,
    ensure_client_ref_fits, ensure_proxied, ensure_takes_client_key, get, issued_secret_ref,
    publish_client_key, rejection, secret_key, single_component, sync_routable_account_in_tx,
    validate_secret,
};
use crate::scheduler::credential::credential_restored_in_tx;
use crate::v1::{self, AccountSecretKind as Kind};

/// The caller has checked that the owner asks over local IPC. No answer and no log line quotes a key.
pub async fn store(
    daemon: &Arc<AkortDaemon>,
    request: v1::StoreAccountSecretRequest,
) -> Result<v1::StoreAccountSecretResponse, Status> {
    let v1::StoreAccountSecretRequest {
        provider_key,
        source_id,
        kind,
        secret,
    } = request;
    let secret = Zeroizing::new(secret);
    let daemon = Arc::clone(daemon);
    let account = source_id.clone();
    // Its own task: a caller that hangs up must not leave a vault write running outside the admission lock.
    let stored = tokio::spawn(async move {
        store_secret(&daemon, &provider_key, &source_id, kind, &secret).await
    });
    let stored = stored.await.map_err(|error| {
        tracing::error!(
            code = "account_secret_store_stopped",
            panicked = error.is_panic(),
            "storing an account key stopped unexpectedly"
        );
        Status::internal("storing the key stopped unexpectedly; try again")
    })?;
    stored
        .map(|secret_ref| v1::StoreAccountSecretResponse { secret_ref })
        .map_err(|error| {
            tracing::warn!(
                code = "account_secret_refused",
                account_id = account,
                %error,
                "an account key was not stored"
            );
            status(&error)
        })
}

async fn store_secret(
    daemon: &AkortDaemon,
    provider: &str,
    account_id: &str,
    kind: Option<i32>,
    secret: &[u8],
) -> Result<String, AccountError> {
    let kind = kind
        .and_then(|kind| Kind::try_from(kind).ok())
        .ok_or_else(|| invalid("kind", "must name the management or the client key"))?;
    if !takes_cliproxy(daemon, provider) {
        return Err(invalid(
            "provider_key",
            "its accounts cannot run through a CLIProxy",
        ));
    }
    single_component("source_id", account_id)?;
    validate_secret(secret)?;

    let _admission = account_admission_locks().lock(account_id).await;
    let id = account_id.to_owned();
    let stored = writer_read(daemon, move |sql| {
        let row = get(sql, &id)?;
        match (&row, kind) {
            (Some(row), Kind::Client) => ensure_takes_client_key(sql, row)?,
            // A pending move may need a corrected management key to settle.
            (Some(row), Kind::Management) => ensure_proxied(row)?,
            (None, _) => {}
        }
        Ok(row)
    })
    .await?;
    if stored.as_ref().is_some_and(|row| row.provider != provider) {
        return Err(invalid("source_id", "names an account of another provider"));
    }
    let vault = vault(daemon)?;
    ensure_other_kind_differs(&*vault, provider, account_id, kind, secret).await?;
    match (kind, &stored) {
        (Kind::Management, stored) => {
            let secret_ref = match stored.as_ref().map(|row| &row.binding) {
                Some(Binding::Cliproxy { secret_ref, .. }) => secret_ref.clone(),
                _ => account_secret_ref(SecretScheme::Vault, provider, account_id),
            };
            put(&*vault, &secret_ref, secret).await?;
            Ok(secret_ref)
        }
        (Kind::Client, None) => {
            let slot = ClientSlot::A;
            let secret_ref = client_secret_ref(SecretScheme::Vault, provider, account_id, slot);
            put(&*vault, &secret_ref, secret).await?;
            Ok(secret_ref)
        }
        (Kind::Client, Some(row)) => publish(daemon, &*vault, row, secret).await,
    }
}

/// Writes the unused slot, switches the account to it in one transaction and drops the old entry.
/// The caller holds the account's admission lock. Until the switch, the old key stays valid and untouched.
async fn publish(
    daemon: &AkortDaemon,
    vault: &dyn SecretVault,
    row: &AccountSource,
    secret: &[u8],
) -> Result<String, AccountError> {
    let active = row.client_secret_ref.clone();
    if let Some(active) = &active
        && read(vault, active).await?.is_some_and(|key| *key == secret)
    {
        return Ok(active.clone());
    }
    let slot = active_slot(row)?.map_or(ClientSlot::A, ClientSlot::other);
    let fresh = client_secret_ref(SecretScheme::Vault, &row.provider, &row.account_id, slot);
    put(vault, &fresh, secret).await?;

    let (id, replaces, client_ref) = (row.account_id.clone(), active.clone(), fresh.clone());
    let switched = daemon.host(move |tx| {
        let before = AccountReach::read(tx, &id)?;
        let now_ms = tx.now.timestamp_millis();
        let row = publish_client_key(tx.sql, &id, replaces.as_deref(), &client_ref, now_ms)
            .map_err(rejection)?;
        sync_routable_account_in_tx(tx, &row);
        credential_restored_in_tx(tx, &id)?;
        before.retry_if_opened(tx, &id)
    });
    let failed = |reason: String| AccountError::Daemon(DaemonError::Invalid(reason));
    switched
        .await
        .map_err(|status| failed(format!("the new key was not switched on: {status}")))?
        .map_err(|refused| {
            let code = refused.code().map_or("unknown", |code| code.as_str_name());
            failed(format!("the new key was not switched on: {code}"))
        })?;

    if let Some(retired) = active
        && let Err(error) = vault.delete(entry(&retired)?).await
    {
        tracing::warn!(
            code = "retired_client_key_kept",
            account_id = %row.account_id,
            %error,
            "the replaced client key is still in the secret store; the next change overwrites it"
        );
    }
    Ok(fresh)
}

/// Refuses bytes that any stored entry of the other kind holds, a retired or unpublished client key included.
async fn ensure_other_kind_differs(
    vault: &dyn SecretVault,
    provider: &str,
    account_id: &str,
    kind: Kind,
    secret: &[u8],
) -> Result<(), AccountError> {
    let scheme = SecretScheme::Vault;
    let others = match kind {
        Kind::Client => vec![account_secret_ref(scheme, provider, account_id)],
        Kind::Management => ClientSlot::ALL
            .map(|slot| client_secret_ref(scheme, provider, account_id, slot))
            .to_vec(),
    };
    for other in others {
        if read(vault, &other).await?.is_some_and(|key| *key == secret) {
            return Err(keys_match());
        }
    }
    Ok(())
}

/// What add, update and enable ask of a CLIProxy account: both references are its own, and both keys are stored and differ.
/// Only a provider that runs through a CLIProxy needs a client key; no agent of another one uses such an account.
pub(super) async fn ensure_stored_keys(
    daemon: &AkortDaemon,
    account: &NewAccount,
    client_ref: Option<&str>,
) -> Result<(), AccountError> {
    ensure_client_ref_fits(account, client_ref)?;
    let Binding::Cliproxy { secret_ref, .. } = &account.binding else {
        return Ok(());
    };
    let (provider, account_id) = (account.provider.as_str(), account.account_id.as_str());
    issued_secret_ref(secret_ref, provider, account_id)?;
    let Some(client_ref) = client_ref else {
        return match takes_cliproxy(daemon, provider) {
            true => Err(invalid(
                "client_key_ref",
                "missing; store the account's client key first",
            )),
            false => Ok(()),
        };
    };
    let vault = vault(daemon)?;
    let management = read(&*vault, secret_ref)
        .await?
        .ok_or_else(|| invalid("secret_ref", "names no stored key; store it first"))?;
    let client = read(&*vault, client_ref)
        .await?
        .ok_or_else(|| invalid("client_key_ref", "names no stored key; store it first"))?;
    if *management == *client {
        return Err(keys_match());
    }
    Ok(())
}

/// Only [`store`] switches the client key: an update keeps it. Turning an account off works without its keys.
pub(super) async fn ensure_updatable(
    daemon: &AkortDaemon,
    source: &v1::AccountSource,
    wanted: &NewAccount,
    current: &AccountSource,
) -> Result<(), AccountError> {
    if source.generation != current.generation {
        return Err(AccountError::MoveTokenMismatch("stale account generation"));
    }
    if source.client_key_ref.is_some() && source.client_key_ref != current.client_secret_ref {
        return Err(invalid(
            "client_key_ref",
            "an update cannot switch the client key; store the new key instead",
        ));
    }
    if !source.enabled && wanted.binding == current.binding {
        return Ok(());
    }
    let account = NewAccount {
        binding: wanted.binding.clone(),
        ..as_new(current)
    };
    ensure_stored_keys(daemon, &account, current.client_secret_ref.as_deref()).await
}

fn takes_cliproxy(daemon: &AkortDaemon, provider: &str) -> bool {
    let entry = daemon.account_providers().catalog().by_account(provider);
    entry
        .and_then(|entry| entry.endpoint.as_ref())
        .is_some_and(|rules| rules.cliproxy)
}

fn vault(daemon: &AkortDaemon) -> Result<Arc<dyn SecretVault>, AccountError> {
    let vault = daemon
        .mesh()
        .credentials()
        .and_then(|store| store.vault().ok().cloned());
    vault.ok_or_else(|| {
        let reason = "this machine has no secret store for account keys";
        AccountError::Daemon(DaemonError::VaultUnavailable(reason.into()))
    })
}

fn entry(secret_ref: &str) -> Result<&str, AccountError> {
    secret_key(secret_ref).ok_or_else(|| invalid("secret_ref", "names no secret store entry"))
}

async fn read(
    vault: &dyn SecretVault,
    secret_ref: &str,
) -> Result<Option<Zeroizing<Vec<u8>>>, AccountError> {
    Ok(vault.get(entry(secret_ref)?).await?)
}

async fn put(vault: &dyn SecretVault, secret_ref: &str, secret: &[u8]) -> Result<(), AccountError> {
    Ok(vault.put(entry(secret_ref)?, secret).await?)
}

fn keys_match() -> AccountError {
    invalid(
        "secret",
        "the client key must differ from the management key",
    )
}

fn invalid(field: &'static str, reason: &str) -> AccountError {
    AccountError::Invalid {
        field,
        reason: reason.into(),
    }
}

fn status(error: &AccountError) -> Status {
    let text = error.to_string();
    match error {
        AccountError::Invalid { .. } => Status::invalid_argument(text),
        AccountError::MoveInProgress { .. } => Status::failed_precondition(text),
        AccountError::Daemon(DaemonError::VaultUnavailable(_)) => Status::unavailable(text),
        _ => Status::internal(text),
    }
}

#[cfg(all(test, unix))]
mod tests;
