//! C3 · S9 account lock, refresh marker, `RequestAccessToken` brokering and owner transfer.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use prost::Message;
use rusqlite::params;
use sha2::{Digest, Sha256};
use tokio::sync::OwnedMutexGuard;
use zeroize::Zeroizing;

use super::credentials::{
    self, CredentialError, GrantRow, LeaseStore, class2_eligible, detach, load_account,
    load_peer_ed25519, now_ms, read, tombstone_grant, verify_proof, write,
};
use super::{Activation, ConnCtx, CredentialAccountState, TokenEndpointError, TokenGrant};
use crate::daemon::AkortDaemon;
use crate::v1;

/// Bound on each outbound credential RPC; the account lock is never held across one.
const PEER_RPC_DEADLINE: Duration = Duration::from_secs(10);

/// Vault key holding the owner's provider access token for `account_key`.
pub fn access_token_key(account_key: &str) -> String {
    format!("akort/cred/{account_key}/access")
}

/// Vault key holding the owner's provider refresh token for `account_key`.
pub fn refresh_token_key(account_key: &str) -> String {
    format!("akort/cred/{account_key}/refresh")
}

/// Vault record for an access token: big-endian `expires_at_ms` (0 = never) then the token.
pub fn encode_access(expires_at_ms: i64, token: &[u8]) -> Zeroizing<Vec<u8>> {
    let mut out = Zeroizing::new(Vec::with_capacity(8 + token.len()));
    out.extend_from_slice(&expires_at_ms.to_be_bytes());
    out.extend_from_slice(token);
    out
}

pub fn decode_access(stored: &[u8]) -> Result<(i64, Zeroizing<Vec<u8>>), CredentialError> {
    if stored.len() < 8 {
        return Err(CredentialError::AuthRequired);
    }
    let mut expiry = [0u8; 8];
    expiry.copy_from_slice(&stored[..8]);
    Ok((
        i64::from_be_bytes(expiry),
        Zeroizing::new(stored[8..].to_vec()),
    ))
}

/// Serializes refresh, lease issuance and transfer per account (S9; ≤20 accounts).
#[derive(Debug, Default)]
pub struct AccountLocks {
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl AccountLocks {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn lock(&self, account_key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = self
            .locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(account_key.to_owned())
            .or_default()
            .clone();
        lock.lock_owned().await
    }
}

fn kind_sql(kind: v1::CredentialGrantKind) -> &'static str {
    match kind {
        v1::CredentialGrantKind::Static => "static",
        v1::CredentialGrantKind::OauthLease => "oauth_lease",
    }
}

/// Clean interactive (re-)authorization: enrolls a new owned account under an immutable class,
/// or completes `awaiting_reauth` / `disconnected` after activation or `AuthRequired`.
/// Class 1 (`Static`) credentials neither expire nor refresh, so an OAuth bearer cannot be
/// enrolled as static to slip past D8.
pub async fn authorize_account(
    daemon: &Arc<AkortDaemon>,
    account_key: &str,
    kind: v1::CredentialGrantKind,
    grant: TokenGrant,
) -> Result<(), CredentialError> {
    let (daemon, account_key) = (daemon.clone(), account_key.to_owned());
    detach(async move { authorize_inner(&daemon, &account_key, kind, grant).await }).await
}

async fn authorize_inner(
    daemon: &Arc<AkortDaemon>,
    account_key: &str,
    kind: v1::CredentialGrantKind,
    grant: TokenGrant,
) -> Result<(), CredentialError> {
    if kind == v1::CredentialGrantKind::Static
        && (grant.refresh_token.is_some() || grant.expires_at_ms != 0)
    {
        return Err(CredentialError::Denied(
            "static credentials neither expire nor refresh",
        ));
    }
    let store = credentials::store(daemon)?;
    let vault = store.vault()?.clone();
    let _guard = store.locks().lock(account_key).await;
    let self_env = daemon.environment_id().to_owned();
    let kind = kind_sql(kind);
    let existing = read(daemon, {
        let account_key = account_key.to_owned();
        move |sql| load_account(sql, &account_key)
    })
    .await?;
    if let Some(account) = &existing {
        if account.owner_env_id != self_env {
            return Err(CredentialError::Denied("another host owns this account"));
        }
        if account.kind != kind {
            return Err(CredentialError::Denied(
                "an account's class is fixed at enrollment",
            ));
        }
        if matches!(
            account.state,
            CredentialAccountState::Draining | CredentialAccountState::Purged
        ) {
            return Err(CredentialError::TransferInProgress);
        }
    }
    vault
        .put(
            &access_token_key(account_key),
            &encode_access(grant.expires_at_ms, &grant.access_token),
        )
        .await?;
    match &grant.refresh_token {
        Some(refresh) => vault.put(&refresh_token_key(account_key), refresh).await?,
        None => vault.delete(&refresh_token_key(account_key)).await?,
    }
    let now = now_ms(daemon);
    write(daemon, {
        let account_key = account_key.to_owned();
        move |tx| {
            let sql = tx.sql();
            let updated = sql.execute(
                "UPDATE credential_accounts SET state = 'active', transfer_id = NULL,
                   successor_env_id = NULL, refresh_in_progress = 0, old_token_digest = NULL,
                   purge_proof = NULL, token_revision = token_revision + 1, updated_at_ms = ?3
                 WHERE account_key = ?1 AND owner_env_id = ?2 AND kind = ?4
                   AND state IN ('active', 'awaiting_reauth', 'disconnected')",
                params![account_key, self_env, now, kind],
            )?;
            if updated == 0 {
                if load_account(sql, &account_key)?.is_some() {
                    return Err(CredentialError::TransferInProgress);
                }
                sql.execute(
                    "INSERT INTO credential_accounts
                       (account_key, owner_env_id, owner_epoch, state, kind, token_revision, updated_at_ms)
                     VALUES (?1, ?2, 1, 'active', ?3, 1, ?4)",
                    params![account_key, self_env, kind, now],
                )?;
            }
            Ok(())
        }
    })
    .await
}

/// Refreshes (or settles) the owner's upstream token under the caller's account lock.
///
/// The durable `refresh_in_progress` marker (old refresh-token digest) commits before the
/// provider call. A marker left by a crash never reaches here: boot disconnects that account
/// (`AuthRequired`) without probing (`credentials::settle_interrupted_refreshes`). At runtime a
/// marker survives only an `Unavailable` provider answer; the next call then settles it — a
/// vault token that no longer matches the digest proves the keystore commit landed, otherwise
/// one probe decides and `invalid_grant` disconnects instead of looping.
pub async fn refresh_locked(
    daemon: &Arc<AkortDaemon>,
    store: &LeaseStore,
    account_key: &str,
    _guard: &OwnedMutexGuard<()>,
) -> Result<(), CredentialError> {
    let vault = store.vault()?.clone();
    let self_env = daemon.environment_id().to_owned();
    let account = read(daemon, {
        let account_key = account_key.to_owned();
        move |sql| {
            let account = load_account(sql, &account_key)?.ok_or(CredentialError::NotFound)?;
            check_account_pool_fence(sql, &account_key)?;
            Ok(account)
        }
    })
    .await?;
    if account.owner_env_id != self_env {
        return Err(CredentialError::Denied("only the owner refreshes"));
    }
    match account.state {
        CredentialAccountState::Active => {}
        CredentialAccountState::Draining | CredentialAccountState::Purged => {
            return Err(CredentialError::TransferInProgress);
        }
        CredentialAccountState::AwaitingReauth | CredentialAccountState::Disconnected => {
            return Err(CredentialError::AuthRequired);
        }
    }
    if account.kind == "static" {
        return Err(CredentialError::AuthRequired);
    }
    if !class2_eligible(account_key) {
        return Err(CredentialError::OpaqueCli);
    }
    let Some(refresh_token) = vault.get(&refresh_token_key(account_key)).await? else {
        return Err(CredentialError::AuthRequired);
    };
    let digest = Sha256::digest(refresh_token.as_slice()).to_vec();
    if account.refresh_in_progress && account.old_token_digest.as_deref() != Some(&digest[..]) {
        return commit_refresh(daemon, account_key).await;
    }
    let endpoint = store.endpoint()?.clone();
    if !account.refresh_in_progress {
        set_marker(daemon, account_key, digest).await?;
    }
    let grant = match endpoint.refresh(account_key, &refresh_token).await {
        Ok(grant) => grant,
        Err(TokenEndpointError::InvalidGrant) => {
            disconnect(daemon, account_key).await?;
            return Err(CredentialError::AuthRequired);
        }
        // Redacted: provider text never reaches an RPC status. The marker stays, since the
        // provider may have rotated; the next attempt probes once.
        Err(TokenEndpointError::Unavailable(_)) => {
            return Err(CredentialError::Unavailable(
                "token endpoint unavailable".into(),
            ));
        }
    };
    crate::failpoint_async!(
        daemon.mesh(),
        super::failpoint::Point::RefreshAfterProviderRotate
    )?;
    vault
        .put(
            &access_token_key(account_key),
            &encode_access(grant.expires_at_ms, &grant.access_token),
        )
        .await?;
    if let Some(rotated) = &grant.refresh_token {
        vault.put(&refresh_token_key(account_key), rotated).await?;
    }
    commit_refresh(daemon, account_key).await
}

async fn set_marker(
    daemon: &Arc<AkortDaemon>,
    account_key: &str,
    digest: Vec<u8>,
) -> Result<(), CredentialError> {
    let now = now_ms(daemon);
    let account_key = account_key.to_owned();
    write(daemon, move |tx| {
        let sql = tx.sql();
        check_account_pool_fence(sql, &account_key)?;
        sql.execute(
            "UPDATE credential_accounts SET refresh_in_progress = 1, old_token_digest = ?2,
               updated_at_ms = ?3
             WHERE account_key = ?1 AND state = 'active'",
            params![account_key, digest, now],
        )?;
        Ok(())
    })
    .await
}

/// Fences mesh refresh: a pending move or zero enabled account-pool owner blocks it, and a
/// non-local enabled owner (CLIProxy / Custom) keeps refresh out of the mesh's hands.
fn check_account_pool_fence(
    sql: &rusqlite::Connection,
    account_key: &str,
) -> Result<(), CredentialError> {
    use crate::routing::accounts::{self, AccountError, Binding};
    let Some((provider, provider_account_id)) = account_key.split_once(':') else {
        return Ok(());
    };
    let map_error = |error: AccountError| match error {
        AccountError::MoveInProgress { .. } => CredentialError::TransferInProgress,
        other => CredentialError::Daemon(crate::error::DaemonError::Invalid(other.to_string())),
    };
    match accounts::refresh_owner(sql, provider, provider_account_id) {
        Ok(Some(owner)) => match owner.binding {
            Binding::Local { .. } => Ok(()),
            Binding::Cliproxy { .. } | Binding::Custom { .. } => Err(CredentialError::Denied(
                "account refresh is not locally owned",
            )),
        },
        Ok(None) => {
            let managed = accounts::list(sql, provider)
                .map_err(map_error)?
                .iter()
                .any(|row| row.provider_account_id == provider_account_id);
            if managed {
                Err(CredentialError::TransferInProgress)
            } else {
                Ok(())
            }
        }
        Err(error) => Err(map_error(error)),
    }
}

/// The new upstream token is in the vault: clear the marker and bump `token_revision`.
async fn commit_refresh(
    daemon: &Arc<AkortDaemon>,
    account_key: &str,
) -> Result<(), CredentialError> {
    let now = now_ms(daemon);
    let account_key = account_key.to_owned();
    write(daemon, move |tx| {
        tx.sql().execute(
            "UPDATE credential_accounts SET refresh_in_progress = 0, old_token_digest = NULL,
               token_revision = token_revision + 1, updated_at_ms = ?2
             WHERE account_key = ?1 AND state = 'active'",
            params![account_key, now],
        )?;
        Ok(())
    })
    .await
}

async fn disconnect(daemon: &Arc<AkortDaemon>, account_key: &str) -> Result<(), CredentialError> {
    let now = now_ms(daemon);
    let account_key = account_key.to_owned();
    write(daemon, move |tx| {
        tx.sql().execute(
            "UPDATE credential_accounts SET state = 'disconnected', refresh_in_progress = 0,
               old_token_digest = NULL, updated_at_ms = ?2
             WHERE account_key = ?1 AND state = 'active'",
            params![account_key, now],
        )?;
        Ok(())
    })
    .await
}

pub async fn refresh_account(
    daemon: &Arc<AkortDaemon>,
    account_key: &str,
) -> Result<(), CredentialError> {
    let (daemon, account_key) = (daemon.clone(), account_key.to_owned());
    detach(async move {
        let store = credentials::store(&daemon)?;
        let guard = store.locks().lock(&account_key).await;
        refresh_locked(&daemon, &store, &account_key, &guard).await
    })
    .await
}

/// Eagerly settles every owned account a crash left mid-refresh (serve paths settle lazily too).
pub async fn recover_refreshes(
    daemon: &Arc<AkortDaemon>,
) -> Vec<(String, Result<(), CredentialError>)> {
    let self_env = daemon.environment_id().to_owned();
    let pending = read(daemon, move |sql| {
        let mut stmt = sql.prepare(
            "SELECT account_key FROM credential_accounts
             WHERE refresh_in_progress = 1 AND owner_env_id = ?1 ORDER BY account_key",
        )?;
        let rows = stmt
            .query_map(params![self_env], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    })
    .await;
    let pending = match pending {
        Ok(pending) => pending,
        Err(error) => return vec![(String::new(), Err(error))],
    };
    let mut outcomes = Vec::with_capacity(pending.len());
    for account_key in pending {
        let outcome = refresh_account(daemon, &account_key).await;
        outcomes.push((account_key, outcome));
    }
    outcomes
}

/// A transfer's result: `activated` only once the successor acknowledged the proof.
#[derive(Debug, Clone, PartialEq)]
pub struct TransferOutcome {
    pub proof: v1::PurgeProof,
    pub activated: bool,
}

/// Old owner: S9 transfer. Durably selects the successor, drains under the lock, tombstones every
/// grant, purges and confirms the vault, sets `purged`, and only then signs one `PurgeProof`.
/// A restart resumes only the recorded `(transfer_id, successor_env_id)`. Peer RPCs (revokes,
/// activation, owner_changed) run after the lock is released, each under a deadline.
pub async fn transfer(
    daemon: &Arc<AkortDaemon>,
    account_key: &str,
    successor_env_id: &str,
    expected_owner_epoch: u64,
) -> Result<TransferOutcome, CredentialError> {
    let (daemon, account_key, successor) = (
        daemon.clone(),
        account_key.to_owned(),
        successor_env_id.to_owned(),
    );
    detach(async move {
        transfer_inner(&daemon, &account_key, &successor, expected_owner_epoch).await
    })
    .await
}

async fn transfer_inner(
    daemon: &Arc<AkortDaemon>,
    account_key: &str,
    successor_env_id: &str,
    expected_owner_epoch: u64,
) -> Result<TransferOutcome, CredentialError> {
    let store = credentials::store(daemon)?;
    let vault = store.vault()?.clone();
    let host = store.host(daemon)?;
    let self_env = daemon.environment_id().to_owned();
    if successor_env_id == self_env {
        return Err(CredentialError::Denied("successor must be another host"));
    }
    let guard = store.locks().lock(account_key).await;
    let now = now_ms(daemon);
    let transfer_id = write(daemon, {
        let (account_key, successor) = (account_key.to_owned(), successor_env_id.to_owned());
        let fresh_id = uuid::Uuid::now_v7().to_string();
        let self_env = self_env.clone();
        move |tx| {
            let sql = tx.sql();
            if load_peer_ed25519(sql, &successor)?.is_none() {
                return Err(CredentialError::Denied(
                    "successor is not a linked, unrevoked peer",
                ));
            }
            let selected = sql.execute(
                "UPDATE credential_accounts SET state = 'draining', transfer_id = ?4,
                   successor_env_id = ?5, updated_at_ms = ?6
                 WHERE account_key = ?1 AND owner_env_id = ?2 AND owner_epoch = ?3
                   AND state = 'active' AND transfer_id IS NULL AND refresh_in_progress = 0
                   AND kind = 'oauth_lease'",
                params![
                    account_key,
                    self_env,
                    expected_owner_epoch as i64,
                    fresh_id,
                    successor,
                    now
                ],
            )?;
            if selected == 1 {
                return Ok(fresh_id);
            }
            let account = load_account(sql, &account_key)?.ok_or(CredentialError::NotFound)?;
            // Same transaction as the CAS: static keys are not single-owner, so nothing drains.
            if account.kind == "static" {
                return Err(CredentialError::StaticNotTransferable);
            }
            if account.owner_env_id != self_env || account.owner_epoch != expected_owner_epoch {
                return Err(CredentialError::Stale("owner epoch does not match"));
            }
            match (account.state, account.transfer_id, account.successor_env_id) {
                (
                    CredentialAccountState::Draining | CredentialAccountState::Purged,
                    Some(recorded),
                    Some(recorded_successor),
                ) if recorded_successor == successor => Ok(recorded),
                (CredentialAccountState::Draining | CredentialAccountState::Purged, ..) => {
                    Err(CredentialError::TransferInProgress)
                }
                _ => Err(CredentialError::AuthRequired),
            }
        }
    })
    .await?;

    let tombstoned_peers = write(daemon, {
        let (account_key, self_env) = (account_key.to_owned(), self_env.clone());
        let now = now_ms(daemon);
        move |tx| {
            let sql = tx.sql();
            let mut stmt = sql.prepare(
                "SELECT peer_env_id FROM credential_grants
                 WHERE account_key = ?1 AND owner_env_id = ?2 ORDER BY peer_env_id",
            )?;
            let peers = stmt
                .query_map(params![account_key, self_env], |row| {
                    row.get::<_, String>(0)
                })?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            let mut revoked = Vec::with_capacity(peers.len());
            for peer in peers {
                let grant = credentials::load_grant(sql, &account_key, &peer)?
                    .ok_or(CredentialError::NotFound)?;
                tombstone_grant(sql, &account_key, &peer, &grant, now)?;
                sql.execute(
                    "UPDATE credential_grants SET sharing_state = 'draining'
                     WHERE account_key = ?1 AND peer_env_id = ?2 AND sharing_state = 'active'",
                    params![account_key, peer],
                )?;
                revoked.push((peer, grant));
            }
            Ok(revoked)
        }
    })
    .await?;

    for key in [
        access_token_key(account_key),
        refresh_token_key(account_key),
    ] {
        vault.delete(&key).await?;
        if vault.get(&key).await?.is_some() {
            return Err(CredentialError::Daemon(
                crate::error::DaemonError::VaultUnavailable("purge was not confirmed".into()),
            ));
        }
    }

    let now = now_ms(daemon);
    write(daemon, {
        let (account_key, transfer_id) = (account_key.to_owned(), transfer_id.clone());
        move |tx| {
            let sql = tx.sql();
            sql.execute(
                "UPDATE credential_accounts SET state = 'purged', updated_at_ms = ?3
                 WHERE account_key = ?1 AND transfer_id = ?2 AND state = 'draining'",
                params![account_key, transfer_id, now],
            )?;
            sql.execute(
                "UPDATE credential_grants SET sharing_state = 'purged'
                 WHERE account_key = ?1 AND sharing_state = 'draining'",
                params![account_key],
            )?;
            Ok(())
        }
    })
    .await?;
    crate::failpoint_async!(daemon.mesh(), super::failpoint::Point::TransferAfterPurge)?;

    let (proof, acked) = write(daemon, {
        let (account_key, transfer_id) = (account_key.to_owned(), transfer_id.clone());
        move |tx| {
            let sql = tx.sql();
            let account = load_account(sql, &account_key)?.ok_or(CredentialError::NotFound)?;
            if account.state != CredentialAccountState::Purged
                || account.transfer_id.as_deref() != Some(transfer_id.as_str())
            {
                return Err(CredentialError::TransferInProgress);
            }
            let acked = account.activation_acked_at_ms.is_some();
            if let Some(stored) = &account.purge_proof {
                let proof = v1::PurgeProof::decode(stored.as_slice())
                    .map_err(|_| CredentialError::BadProof("stored proof is corrupt"))?;
                return Ok((proof, acked));
            }
            let successor = account
                .successor_env_id
                .clone()
                .ok_or(CredentialError::TransferInProgress)?;
            let digest = tombstone_digest(sql, &account_key, account.owner_epoch)?;
            let mut proof = v1::PurgeProof {
                version: akort_mesh::canon::PURGE_PROOF_VERSION as u32,
                transfer_id,
                account: account_key.clone(),
                old_owner_env: host.env_id.clone(),
                successor_env: successor,
                old_epoch: account.owner_epoch,
                new_epoch: account.owner_epoch + 1,
                purged_at_ms: account.updated_at_ms as u64,
                tombstone_digest: digest.to_vec(),
                signature: Vec::new(),
            };
            let canonical = akort_mesh::canon::purge_proof(&akort_mesh::canon::PurgeProofFields {
                version: u64::from(proof.version),
                transfer_id: &proof.transfer_id,
                account: &proof.account,
                old_owner_env: &proof.old_owner_env,
                successor_env: &proof.successor_env,
                old_epoch: proof.old_epoch,
                new_epoch: proof.new_epoch,
                purged_at_ms: proof.purged_at_ms,
                tombstone_digest: &digest,
            })
            .map_err(|_| CredentialError::BadProof("unsupported version"))?;
            proof.signature = ed25519_dalek::Signer::sign(&host.signing, canonical.as_bytes())
                .to_bytes()
                .to_vec();
            sql.execute(
                "UPDATE credential_accounts SET purge_proof = ?3
                 WHERE account_key = ?1 AND transfer_id = ?2 AND purge_proof IS NULL",
                params![account_key, proof.transfer_id, proof.encode_to_vec()],
            )?;
            Ok((proof, acked))
        }
    })
    .await?;
    drop(guard);

    revoke_peers(daemon, &store, account_key, &tombstoned_peers).await;
    let activated = acked || deliver_activation(daemon, &store, &proof).await?;
    if let Some(peers) = store.peers() {
        for (peer, _) in tombstoned_peers
            .iter()
            .filter(|(p, _)| *p != proof.successor_env)
        {
            let changed = v1::CredentialOwnerChanged {
                account: proof.account.clone(),
                new_epoch: proof.new_epoch,
                new_owner_env: proof.successor_env.clone(),
                proof: Some(proof.clone()),
            };
            let _ = tokio::time::timeout(
                PEER_RPC_DEADLINE,
                peers.owner_changed(daemon, peer, changed),
            )
            .await;
        }
    }
    Ok(TransferOutcome { proof, activated })
}

/// Best effort: the tombstones are already durable, so an unreachable peer only keeps a bearer
/// until it expires upstream (the honest revocation bound).
async fn revoke_peers(
    daemon: &Arc<AkortDaemon>,
    store: &LeaseStore,
    account_key: &str,
    tombstoned: &[(String, GrantRow)],
) {
    let Some(peers) = store.peers() else {
        return;
    };
    for (peer, grant) in tombstoned {
        let request = v1::RevokeTokenLeaseRequest {
            meta: None,
            account_key: account_key.to_owned(),
            peer_env_id: peer.clone(),
            owner_epoch: grant.owner_epoch,
            grant_generation: grant.grant_generation,
            reason: Some("owner transfer".into()),
        };
        let _ = tokio::time::timeout(PEER_RPC_DEADLINE, peers.revoke_lease(daemon, peer, request))
            .await;
    }
}

/// Delivers the stored proof to the successor; a durable ack ends the transfer.
async fn deliver_activation(
    daemon: &Arc<AkortDaemon>,
    store: &LeaseStore,
    proof: &v1::PurgeProof,
) -> Result<bool, CredentialError> {
    let Some(peers) = store.peers() else {
        return Ok(false);
    };
    let request = v1::ActivateCredentialOwnerRequest {
        meta: None,
        proof: Some(proof.clone()),
    };
    let delivered = tokio::time::timeout(
        PEER_RPC_DEADLINE,
        peers.activate_owner(daemon, &proof.successor_env, request),
    )
    .await;
    if !matches!(delivered, Ok(Ok(_))) {
        return Ok(false);
    }
    let now = now_ms(daemon);
    write(daemon, {
        let (account_key, transfer_id) = (proof.account.clone(), proof.transfer_id.clone());
        move |tx| {
            tx.sql().execute(
                "UPDATE credential_accounts
                 SET activation_acked_at_ms = COALESCE(activation_acked_at_ms, ?3)
                 WHERE account_key = ?1 AND transfer_id = ?2 AND state = 'purged'",
                params![account_key, transfer_id, now],
            )?;
            Ok(())
        }
    })
    .await?;
    Ok(true)
}

/// Boot/periodic: redeliver every minted proof the successor has not yet acknowledged.
pub async fn resume_pending_activations(daemon: &Arc<AkortDaemon>) -> Vec<(String, bool)> {
    resume_activations(daemon, None).await
}

/// Redelivers unacknowledged proofs, optionally only those naming `successor`.
pub async fn resume_activations(
    daemon: &Arc<AkortDaemon>,
    successor: Option<&str>,
) -> Vec<(String, bool)> {
    let self_env = daemon.environment_id().to_owned();
    let successor = successor.map(str::to_owned);
    let pending = read(daemon, move |sql| {
        let mut stmt = sql.prepare(
            "SELECT account_key, purge_proof FROM credential_accounts
             WHERE owner_env_id = ?1 AND state = 'purged' AND purge_proof IS NOT NULL
               AND activation_acked_at_ms IS NULL
               AND (?2 IS NULL OR successor_env_id = ?2)
             ORDER BY account_key",
        )?;
        let rows = stmt
            .query_map(params![self_env, successor], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    })
    .await
    .unwrap_or_default();
    let Ok(store) = credentials::store(daemon) else {
        return Vec::new();
    };
    let mut outcomes = Vec::with_capacity(pending.len());
    for (account_key, stored) in pending {
        let activated = match v1::PurgeProof::decode(stored.as_slice()) {
            Ok(proof) => deliver_activation(daemon, &store, &proof)
                .await
                .unwrap_or(false),
            Err(_) => false,
        };
        outcomes.push((account_key, activated));
    }
    outcomes
}

/// SHA-256 over the old epoch's tombstones, sorted: what the proof attests was revoked.
fn tombstone_digest(
    sql: &rusqlite::Connection,
    account_key: &str,
    owner_epoch: u64,
) -> Result<[u8; 32], CredentialError> {
    let mut stmt = sql.prepare(
        "SELECT peer_env_id, grant_generation FROM credential_revocations
         WHERE account_key = ?1 AND owner_epoch = ?2 ORDER BY peer_env_id, grant_generation",
    )?;
    let mut hasher = Sha256::new();
    hasher.update(b"akort-tombstones-v1");
    let rows = stmt.query_map(params![account_key, owner_epoch as i64], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (peer, generation) = row?;
        hasher.update((peer.len() as u32).to_be_bytes());
        hasher.update(peer.as_bytes());
        hasher.update(generation.to_be_bytes());
    }
    Ok(hasher.finalize().into())
}

/// Successor: verify the proof against the pinned old owner, then the old-owner-bound
/// expected-epoch CAS moves the account to `awaiting_reauth`. One proof activates exactly one
/// host, once; redelivering an applied proof answers `AlreadyActivated` (the old owner's ack).
pub async fn activate(
    daemon: &Arc<AkortDaemon>,
    from_peer: &str,
    proof: &v1::PurgeProof,
) -> Result<(), CredentialError> {
    let (daemon, from_peer, proof) = (daemon.clone(), from_peer.to_owned(), proof.clone());
    detach(async move { activate_inner(&daemon, &from_peer, &proof).await }).await
}

async fn activate_inner(
    daemon: &Arc<AkortDaemon>,
    from_peer: &str,
    proof: &v1::PurgeProof,
) -> Result<(), CredentialError> {
    let store = credentials::store(daemon)?;
    let self_env = daemon.environment_id().to_owned();
    if proof.old_owner_env != from_peer {
        return Err(CredentialError::Denied(
            "only the pinned old owner may activate",
        ));
    }
    if proof.successor_env != self_env {
        return Err(CredentialError::Denied(
            "this host is not the recorded successor",
        ));
    }
    let _guard = store.locks().lock(&proof.account).await;
    let now = now_ms(daemon);
    write(daemon, {
        let proof = proof.clone();
        move |tx| {
            let sql = tx.sql();
            let pin = load_peer_ed25519(sql, &proof.old_owner_env)?
                .ok_or(CredentialError::BadProof("old owner is not pinned"))?;
            verify_proof(&proof, &pin)?;
            if load_account(sql, &proof.account)?.is_some_and(|account| {
                account.owner_env_id == self_env
                    && account.activated_transfer_id.as_deref() == Some(proof.transfer_id.as_str())
            }) {
                return Err(CredentialError::AlreadyActivated);
            }
            sql.execute(
                "INSERT OR IGNORE INTO credential_accounts
                   (account_key, owner_env_id, owner_epoch, state, updated_at_ms)
                 VALUES (?1, ?2, ?3, 'active', ?4)",
                params![
                    proof.account,
                    proof.old_owner_env,
                    proof.old_epoch as i64,
                    now
                ],
            )?;
            let activated = super::activate_credential_owner(
                sql,
                &Activation {
                    account_key: &proof.account,
                    self_env_id: &self_env,
                    old_owner_env_id: &proof.old_owner_env,
                    transfer_id: &proof.transfer_id,
                    old_epoch: proof.old_epoch,
                    updated_at_ms: now,
                },
            )?;
            if !activated {
                return Err(CredentialError::Stale("proof was replayed or is stale"));
            }
            Ok(())
        }
    })
    .await?;
    store.forget_consumer_secret(&proof.account).await
}

fn receipt(meta: Option<&v1::CommandMeta>, phase: v1::ReceiptPhase) -> v1::Receipt {
    v1::Receipt {
        client_request_id: meta
            .map(|m| m.client_request_id.clone())
            .unwrap_or_default(),
        target: meta.and_then(|m| m.target.clone()),
        phase: Some(phase as i32),
        ..Default::default()
    }
}

/// `Completed` only once the successor acknowledged activation; until then `Accepted`
/// (transferring), and a repeat call or `resume_pending_activations` redelivers.
pub async fn transfer_credential_owner(
    daemon: &Arc<AkortDaemon>,
    request: v1::TransferCredentialOwnerRequest,
) -> Result<v1::Receipt, CredentialError> {
    if !request.old_owner_purge_proof.is_empty() {
        return Err(CredentialError::BadProof(
            "the old owner mints the proof itself",
        ));
    }
    let outcome = transfer(
        daemon,
        &request.account_key,
        &request.new_owner_env_id,
        request.expected_owner_epoch,
    )
    .await?;
    let phase = match outcome.activated {
        true => v1::ReceiptPhase::Completed,
        false => v1::ReceiptPhase::Accepted,
    };
    Ok(receipt(request.meta.as_ref(), phase))
}

pub async fn activate_credential_owner(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    request: v1::ActivateCredentialOwnerRequest,
) -> Result<v1::Receipt, CredentialError> {
    let peer = ctx.mesh_peer.as_ref().ok_or(CredentialError::Denied(
        "activation arrives from the old owner",
    ))?;
    let proof = request
        .proof
        .as_ref()
        .ok_or(CredentialError::BadProof("missing proof"))?;
    activate(daemon, &peer.env_id, proof).await?;
    Ok(receipt(request.meta.as_ref(), v1::ReceiptPhase::Completed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_record_roundtrip() {
        let stored = encode_access(1_700_000_000_000, b"tok");
        let (expires, token) = decode_access(&stored).unwrap();
        assert_eq!(expires, 1_700_000_000_000);
        assert_eq!(&**token, b"tok");
        assert!(matches!(
            decode_access(b"short"),
            Err(CredentialError::AuthRequired)
        ));
    }

    #[tokio::test]
    async fn account_lock_serializes_per_account_only() {
        let locks = Arc::new(AccountLocks::new());
        let held = locks.lock("a").await;
        let other =
            tokio::time::timeout(std::time::Duration::from_millis(50), locks.lock("b")).await;
        assert!(other.is_ok(), "distinct accounts must not contend");
        let contended = {
            let locks = locks.clone();
            tokio::spawn(async move { drop(locks.lock("a").await) })
        };
        tokio::task::yield_now().await;
        assert!(!contended.is_finished());
        drop(held);
        contended.await.unwrap();
    }

    fn pool_db() -> rusqlite::Connection {
        let mut conn = rusqlite::Connection::open_in_memory().expect("open");
        crate::storage::migrate_through(&mut conn, i64::MAX).expect("migrate");
        conn
    }

    fn insert_source(
        conn: &rusqlite::Connection,
        account_id: &str,
        provider_account_id: &str,
        kind: &str,
        enabled: bool,
    ) {
        let (owner, home, base_url, secret_ref) = match kind {
            "local" => ("local_harness", Some("/tmp/akort-home"), None, None),
            "cliproxy" => (
                "cliproxy",
                None,
                Some("https://proxy.test"),
                Some("keychain:p"),
            ),
            "custom" => ("none", None, Some("https://custom.test"), None),
            other => panic!("kind {other}"),
        };
        conn.execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, base_url, secret_ref,
               created_at_ms, updated_at_ms)
             VALUES (?1, 'claude', ?2, ?3, 0, ?4, ?5, ?6, ?7, ?8, 1, 1)",
            params![
                account_id,
                provider_account_id,
                kind,
                enabled,
                owner,
                home,
                base_url,
                secret_ref
            ],
        )
        .expect("insert source");
    }

    #[test]
    fn fence_allows_unmanaged_credential_account_key() {
        let conn = pool_db();
        assert!(check_account_pool_fence(&conn, "claude:org-unmanaged").is_ok());
        assert!(check_account_pool_fence(&conn, "no-colon").is_ok());
    }

    #[test]
    fn fence_allows_enabled_local_source() {
        let conn = pool_db();
        insert_source(&conn, "local-1", "org-1", "local", true);
        assert!(check_account_pool_fence(&conn, "claude:org-1").is_ok());
    }

    #[test]
    fn fence_refuses_pending_move_even_with_enabled_source() {
        let conn = pool_db();
        insert_source(&conn, "local-1", "org-1", "local", false);
        insert_source(&conn, "proxy-1", "org-1", "cliproxy", false);
        conn.execute(
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               to_account_id, reason, outcome, started_at_ms)
             VALUES ('attempt-1', ?1, 'claude', 'local-1', 'proxy-1', ?2, 'pending', 1)",
            params![
                crate::routing::accounts::MOVE_AGENT_ID,
                crate::routing::accounts::MOVE_REASON
            ],
        )
        .expect("insert pending move");
        // Even a source row enabled outside the move (e.g. stale state) cannot bypass the pending fence.
        conn.execute(
            "UPDATE account_sources SET enabled = 1 WHERE account_id = 'proxy-1'",
            [],
        )
        .expect("enable");
        assert!(matches!(
            check_account_pool_fence(&conn, "claude:org-1"),
            Err(CredentialError::TransferInProgress)
        ));
    }

    #[test]
    fn fence_refuses_quiesced_account_with_no_enabled_owner() {
        let conn = pool_db();
        insert_source(&conn, "local-1", "org-1", "local", false);
        assert!(matches!(
            check_account_pool_fence(&conn, "claude:org-1"),
            Err(CredentialError::TransferInProgress)
        ));
    }

    #[test]
    fn fence_refuses_non_local_owners() {
        for kind in ["cliproxy", "custom"] {
            let conn = pool_db();
            insert_source(&conn, "acct-1", "org-1", kind, true);
            assert!(
                matches!(
                    check_account_pool_fence(&conn, "claude:org-1"),
                    Err(CredentialError::Denied(_))
                ),
                "{kind} owner must be refused"
            );
        }
    }
}
