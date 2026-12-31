//! What a reconnect needs from outside the transaction: proof that a Disconnected or rejected account has a login that works.

use std::path::PathBuf;
use std::sync::Arc;

use akort_daemon_routing::routing::client_key_check::{CHECK_LIMIT, KeyAnswer, check_client_key};
use akort_daemon_routing::routing::login_store::read_home_login;
use tokio::sync::OwnedMutexGuard;

use crate::bound::accounts::keyless::is_keyless;
use crate::bound::accounts::{daemon_pool, daemon_reader, writer_read};
use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::routing::accounts::{
    AccountError, AccountPool, AccountSource, Binding, account_admission_locks, admit_enabling,
    as_new, credential_state, get, identity::UnreadLogin, provider_sign_ins, read_client_key,
};
use crate::routing::cliproxy::cache_dir_key;
use crate::scheduler::{CredentialCheck, ReconnectEvidence, SignIn};
use crate::state::account_status;
use crate::v1::{self, AccountLifecycleStatus as Status};

/// The evidence, and the locks that keep sign-ins into this account's home and adds and enables of its provider out until the
/// command is decided. A sign-in into another home of the provider takes neither before it writes; the transaction sees it by its claim.
pub(crate) struct AdmittedReconnect {
    /// `None` when the account has no source that is on, so nothing was looked at.
    pub(crate) evidence: Option<ReconnectEvidence>,
    _admission: OwnedMutexGuard<()>,
    _provider: Option<OwnedMutexGuard<()>>,
}

/// Whether `request` turns on an account that is Disconnected or marked as rejected now; only that needs evidence.
pub(crate) fn needs_evidence(daemon: &AkortDaemon, request: &v1::SetAccountStatusRequest) -> bool {
    request.status == Some(Status::AccountStatusActive as i32)
        && daemon.read(|state| {
            state
                .get::<v1::Account>(&request.account_id)
                .is_some_and(|row| {
                    row.sign_in_required.is_some()
                        || account_status(row) == Some(Status::AccountStatusDisconnected)
                })
        })
}

pub(crate) async fn admit(daemon: &AkortDaemon, account_id: &str) -> AdmittedReconnect {
    let admission = account_admission_locks().lock(account_id).await;
    let collected = match daemon_pool(daemon, daemon_reader(daemon), false) {
        Ok(pool) => collect(daemon, pool, account_id).await,
        Err(error) => Err(error),
    };
    let (evidence, provider) = collected.unwrap_or_else(|error| {
        tracing::error!(
            code = "reconnect_evidence_unreadable",
            account_id,
            %error,
            "whether an account has a login that works could not be read; that proves nothing for its reconnect"
        );
        (Some(ReconnectEvidence::Unreadable), None)
    });
    AdmittedReconnect {
        evidence,
        _admission: admission,
        _provider: provider,
    }
}

type Collected = (Option<ReconnectEvidence>, Option<OwnedMutexGuard<()>>);

/// The caller holds the account's admission lock. The provider's sign-ins are read before any home is, and on the writer thread,
/// so every login written later belongs to a sign-in the transaction can tell. An error is a failed read and proves nothing.
async fn collect(
    daemon: &AkortDaemon,
    pool: AccountPool,
    account_id: &str,
) -> Result<Collected, AccountError> {
    let pool = Arc::new(pool);
    let (checker, id) = (Arc::clone(&pool), account_id.to_owned());
    let state_dir = cache_dir_key(daemon.state_dir());
    let stored = writer_read(daemon, move |sql| {
        let Some(row) = get(sql, &id)?.filter(|row| row.enabled) else {
            return Ok(None);
        };
        let sign_ins = provider_sign_ins(&state_dir, &row.provider);
        let login = credential_state(sql, &id)?.ok_or(AccountError::NotFound(id.clone()))?;
        let rejected = login.is_rejected();
        let home = match row.binding {
            Binding::Local { .. } if !rejected => Some(checker.verify_local_home(sql, &id)),
            _ => None,
        };
        Ok(Some((row, home, sign_ins, rejected)))
    })
    .await?;
    let Some((row, home, sign_ins, rejected)) = stored else {
        return Ok((None, None));
    };
    if sign_ins.running && matches!(row.binding, Binding::Local { .. }) {
        let account = sign_ins.account;
        return Ok((Some(ReconnectEvidence::SigningIn { account }), None));
    }
    let (sign_in, provider) = match &row.binding {
        // A stored login proves nothing here: it is the one the provider rejected.
        Binding::Local { .. } if rejected => (SignIn::Missing, None),
        Binding::Local { .. } => match home {
            Some(Ok(home)) => local_sign_in(daemon, pool.owner_uid(), &row, home).await?,
            Some(Err(error)) if is_read_failure(&error) => return Err(error),
            Some(Err(error)) => (missing(&row, &error.to_string()), None),
            None => (missing(&row, "the account has no home folder"), None),
        },
        Binding::Cliproxy {
            base_url,
            secret_ref,
        } => {
            let target = (row.account_id.clone(), base_url.clone(), secret_ref.clone());
            let now_ms = daemon.clock.now().timestamp_millis();
            let reads = pool.read_targets(vec![target], now_ms).await?;
            let Some(snapshot) = reads.snapshots().next() else {
                return Err(AccountError::RemoteNotEnabled {
                    account_id: row.account_id.clone(),
                    reason: "the CLIProxy auth-files read failed",
                });
            };
            let sign_in = match snapshot.auth_index_disabled(&row.provider, &row.account_id) {
                Some(false) => SignIn::Found,
                Some(true) => missing(&row, "CLIProxy shows its auth_index disabled"),
                None => missing(&row, "CLIProxy does not list its auth_index exactly once"),
            };
            (sign_in, None)
        }
        Binding::Custom { .. } => {
            let resolves = daemon.read(|state| {
                let meta = state.internal.accounts.get(account_id);
                meta.is_some_and(|meta| meta.endpoint.is_some())
            });
            let sign_in = match resolves {
                true => SignIn::Found,
                false => missing(&row, "its endpoint does not resolve"),
            };
            (sign_in, None)
        }
    };
    let credential = match &row.binding {
        _ if !rejected => CredentialCheck::NotRejected,
        Binding::Cliproxy { .. } if sign_in == SignIn::Found => {
            check_rejected_key(daemon, account_id).await?
        }
        _ => CredentialCheck::Rejected,
    };
    let evidence = ReconnectEvidence::Read {
        generation: row.generation,
        sign_ins: sign_ins.claimed,
        sign_in,
        credential,
    };
    Ok((Some(evidence), provider))
}

/// Asks the proxy of a rejected account about the client key its agents use now. The epoch is that of the key which was
/// asked about, so the transaction refuses the answer when another key was stored meanwhile.
async fn check_rejected_key(
    daemon: &AkortDaemon,
    account_id: &str,
) -> Result<CredentialCheck, AccountError> {
    let unproven = |reason| AccountError::RemoteNotEnabled {
        account_id: account_id.to_owned(),
        reason,
    };
    let credentials = daemon.mesh().credentials();
    let vault = credentials
        .and_then(|store| store.vault().ok().cloned())
        .ok_or_else(|| unproven("this host has no secret store"))?;
    let grant = read_client_key(daemon.state_dir(), &*vault, account_id)
        .await?
        .ok_or_else(|| unproven("the account no longer runs through a CLIProxy"))?;
    let answer = check_client_key(&grant.base_url, &grant.key, CHECK_LIMIT).await;
    Ok(match answer.map_err(unproven)? {
        KeyAnswer::Accepted => CredentialCheck::Confirmed { epoch: grant.epoch },
        KeyAnswer::Refused => {
            tracing::warn!(
                code = "client_key_still_rejected",
                account_id,
                "the CLIProxy refuses the client key of this account; store a working one"
            );
            CredentialCheck::Rejected
        }
    })
}

/// A well-formed login in the account's own home that no other enabled account holds; for a keyless account, no login at all.
async fn local_sign_in(
    daemon: &AkortDaemon,
    owner_uid: u32,
    row: &AccountSource,
    home: PathBuf,
) -> Result<(SignIn, Option<OwnedMutexGuard<()>>), AccountError> {
    let (providers, of) = (Arc::clone(daemon.account_providers()), row.provider.clone());
    let keyless = is_keyless(&*providers, &of, &row.account_id);
    let check = move || {
        let login = read_home_login(&*providers, &of, &home, owner_uid)?;
        Ok::<_, AccountError>(match login {
            Some(_) if keyless => {
                Err("a keyless account must have no login, but its home holds one")
            }
            None if keyless => Ok(()),
            Some(login) => providers.check_login(&of, login.files()),
            None => Err("no login file"),
        })
    };
    let checked = tokio::task::spawn_blocking(check).await.map_err(|error| {
        AccountError::Daemon(DaemonError::Invalid(format!("login check failed: {error}")))
    })??;
    if let Err(reason) = checked {
        return Ok((missing(row, reason), None));
    }
    if keyless {
        // There is no login that another account could hold too.
        return Ok((SignIn::Found, None));
    }
    match admit_enabling(daemon, owner_uid, &as_new(row), UnreadLogin::Refused).await {
        Ok(provider) => Ok((SignIn::Found, Some(provider))),
        Err(AccountError::AliasConflict {
            active_account_id, ..
        }) => {
            missing(row, "another account that is on holds the same login");
            Ok((SignIn::HeldBy(active_account_id), None))
        }
        Err(AccountError::LoginConflict { reason, .. }) => Ok((missing(row, reason), None)),
        Err(error) => Err(error),
    }
}

/// Whether `error` failed to look, unlike one that saw a home no login can be trusted in.
fn is_read_failure(error: &AccountError) -> bool {
    matches!(
        error,
        AccountError::Sql(_)
            | AccountError::Daemon(_)
            | AccountError::Session(_)
            | AccountError::Credential(_)
    )
}

fn missing(row: &AccountSource, reason: &str) -> SignIn {
    tracing::warn!(
        code = "reconnect_without_login",
        account_id = %row.account_id,
        provider = %row.provider,
        reason,
        "an account has no usable login to reconnect with"
    );
    SignIn::Missing
}

#[cfg(all(test, unix))]
mod tests;
