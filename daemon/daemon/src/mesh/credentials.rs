//! C2 · S9 leases and fences: `LeaseStore::checkout` is the only API that returns token bytes.
//!
//! The owner keeps the provider tokens in its vault and pushes sealed, fenced leases; a consumer
//! keeps the lease in RAM only and re-validates `(owner_epoch, grant_generation, token_generation)`
//! and tombstones against durable rows at every checkout.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use ed25519_dalek::SigningKey;
use rusqlite::{OptionalExtension, params};
use zeroize::Zeroizing;

use super::refresh::{self, AccountLocks};
use super::vault::VaultGate;
use super::{BrokeredTokenSource, ConnCtx, CredentialAccountState, SecretVault, TokenEndpoint};
use crate::Io;
use crate::daemon::AkortDaemon;
use crate::error::{DaemonError, Rejection, invalid};
use crate::storage::Tx;
use crate::v1;

/// D8: Class 2 (rotating OAuth) sharing is limited to adapters whose refresh Akort brokers.
/// Host-pinned opaque CLIs refresh their own token files and are refused.
pub const BROKERED_HARNESSES: &[&str] = &["akort-http", "opencode"];

/// `account_key` is `<harness_key>:<account>`.
pub fn harness_of(account_key: &str) -> &str {
    account_key
        .split_once(':')
        .map_or("", |(harness, _)| harness)
}

pub fn class2_eligible(account_key: &str) -> bool {
    BROKERED_HARNESSES.contains(&harness_of(account_key))
}

#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error("credential sharing needs a secret vault on this host")]
    NoVault,
    #[error("host keys are not installed")]
    NoHostKeys,
    #[error("host-pinned opaque CLI accounts cannot share refresh (D8)")]
    OpaqueCli,
    #[error("credential account or grant not found")]
    NotFound,
    #[error("permission denied: {0}")]
    Denied(&'static str),
    #[error("stale credential fence: {0}")]
    Stale(&'static str),
    #[error("credential grant is tombstoned")]
    Tombstoned,
    #[error("lease expired")]
    Expired,
    #[error("account needs interactive re-authorization")]
    AuthRequired,
    #[error("an owner transfer is in progress")]
    TransferInProgress,
    #[error("purge proof rejected: {0}")]
    BadProof(&'static str),
    /// Class 1 keys are not single-owner; there is nothing to transfer.
    #[error("static (Class 1) credentials cannot change owner")]
    StaticNotTransferable,
    /// The successor already applied this exact transfer; the old owner counts it as the ack.
    #[error("this transfer is already activated")]
    AlreadyActivated,
    #[error("sealed lease rejected")]
    Seal,
    #[error("token endpoint unavailable: {0}")]
    Unavailable(String),
    #[error(transparent)]
    Daemon(#[from] DaemonError),
    #[error("writer: {0}")]
    Status(#[from] tonic::Status),
    #[error("writer rejected the transaction")]
    Rejected(Rejection),
}

impl From<CredentialError> for tonic::Status {
    fn from(error: CredentialError) -> Self {
        use tonic::Status;
        let message = error.to_string();
        match error {
            CredentialError::NoVault | CredentialError::NoHostKeys => Status::unavailable(message),
            CredentialError::OpaqueCli
            | CredentialError::Denied(_)
            | CredentialError::BadProof(_)
            | CredentialError::Seal => Status::permission_denied(message),
            CredentialError::NotFound => Status::not_found(message),
            CredentialError::Stale(_)
            | CredentialError::Tombstoned
            | CredentialError::Expired
            | CredentialError::TransferInProgress
            | CredentialError::StaticNotTransferable => Status::failed_precondition(message),
            CredentialError::AuthRequired => Status::unauthenticated(message),
            CredentialError::AlreadyActivated => Status::already_exists(message),
            CredentialError::Unavailable(_) => Status::unavailable(message),
            CredentialError::Daemon(error) => error.into(),
            CredentialError::Status(status) => status,
            CredentialError::Rejected(rejection) => crate::error::issue_status(rejection),
        }
    }
}

/// The host identity the credential lane signs and opens with (taken from T4's `HostKeys`).
pub struct CredentialHost {
    pub env_id: String,
    pub signing: SigningKey,
    pub sealing: Zeroizing<[u8; 32]>,
}

pub trait HostKeySource: Send + Sync {
    fn credential_host(&self) -> Option<CredentialHost>;
}

/// Owner → peer delivery over authenticated mesh sessions; the dialer lane provides the real one.
/// Each call carries the sending daemon so a boot-installed sender needs no back-reference.
pub trait CredentialPeers: Send + Sync {
    fn push_lease<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        peer: &'a str,
        request: v1::PushCredentialLeaseRequest,
    ) -> Io<'a, Result<v1::Receipt, DaemonError>>;
    fn revoke_lease<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        peer: &'a str,
        request: v1::RevokeTokenLeaseRequest,
    ) -> Io<'a, Result<v1::Receipt, DaemonError>>;
    fn request_access_token<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        owner: &'a str,
        request: v1::RequestAccessTokenRequest,
    ) -> Io<'a, Result<v1::RequestAccessTokenResponse, DaemonError>>;
    /// `Ok` is the successor's ack; an `ALREADY_EXISTS` answer counts as an ack too.
    fn activate_owner<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        successor: &'a str,
        request: v1::ActivateCredentialOwnerRequest,
    ) -> Io<'a, Result<v1::Receipt, DaemonError>>;
    fn owner_changed<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        peer: &'a str,
        message: v1::CredentialOwnerChanged,
    ) -> Io<'a, Result<(), DaemonError>>;
}

/// Token bytes valid for one use; produced only by `LeaseStore::checkout` after the fence re-check.
#[derive(Debug)]
pub struct LeaseGuard {
    token: Zeroizing<Vec<u8>>,
    token_generation: u64,
}

impl LeaseGuard {
    pub fn token(&self) -> &[u8] {
        &self.token
    }

    /// The generation to report as `failed_generation` when the provider answers 401.
    pub fn token_generation(&self) -> u64 {
        self.token_generation
    }
}

/// A consumer's installed lease: RAM only, never persisted.
#[derive(Debug)]
struct InstalledLease {
    owner_epoch: u64,
    grant_generation: u64,
    token_generation: u64,
    expires_at_ms: i64,
    token: Zeroizing<Vec<u8>>,
}

pub struct LeaseStore {
    host: Option<Arc<dyn HostKeySource>>,
    vault: Option<Arc<dyn SecretVault>>,
    endpoint: Option<Arc<dyn TokenEndpoint>>,
    peers: Option<Arc<dyn CredentialPeers>>,
    locks: Arc<AccountLocks>,
    leases: Mutex<HashMap<String, InstalledLease>>,
    gate: Arc<VaultGate>,
}

impl std::fmt::Debug for LeaseStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeaseStore")
            .field("vault", &self.vault.is_some())
            .field("endpoint", &self.endpoint.is_some())
            .field("peers", &self.peers.is_some())
            .finish_non_exhaustive()
    }
}

impl LeaseStore {
    /// `vault: None` refuses every share (D9); host keys come from `MeshHost::host_keys`.
    /// `vault` must complete each operation within one poll (in-memory vaults); a blocking
    /// vault uses `with_self_gated_vault`. `None` refuses every share (D9).
    pub fn new(vault: Option<Arc<dyn SecretVault>>) -> Self {
        let gate = Arc::new(VaultGate::default());
        let vault = vault.map(|inner| {
            Arc::new(GatedVault {
                inner,
                gate: gate.clone(),
            }) as Arc<dyn SecretVault>
        });
        Self::build(vault, gate)
    }

    /// A vault that takes `gate` tickets inside its own blocking operations (the keyring).
    pub fn with_self_gated_vault(vault: Arc<dyn SecretVault>, gate: Arc<VaultGate>) -> Self {
        Self::build(Some(vault), gate)
    }

    fn build(vault: Option<Arc<dyn SecretVault>>, gate: Arc<VaultGate>) -> Self {
        Self {
            gate,
            host: None,
            vault,
            endpoint: None,
            peers: None,
            locks: Arc::new(AccountLocks::new()),
            leases: Mutex::default(),
        }
    }

    pub fn with_token_endpoint(mut self, endpoint: Arc<dyn TokenEndpoint>) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    /// Overrides the runtime's `HostKeys` (tests that run without `mesh::start`).
    pub fn with_host_keys(mut self, host: Arc<dyn HostKeySource>) -> Self {
        self.host = Some(host);
        self
    }

    pub fn with_peers(mut self, peers: Arc<dyn CredentialPeers>) -> Self {
        self.peers = Some(peers);
        self
    }

    /// Shutdown: refuse new vault mutations, then wait for the ones already running, so none
    /// outlives the writer or the state-dir lock. Running writes sit on blocking threads, so
    /// this cannot deadlock a single-threaded runtime.
    pub fn drain(&self) {
        self.gate.close_and_wait();
    }

    pub fn locks(&self) -> &AccountLocks {
        &self.locks
    }

    pub(crate) fn vault(&self) -> Result<&Arc<dyn SecretVault>, CredentialError> {
        self.vault.as_ref().ok_or(CredentialError::NoVault)
    }

    pub(crate) fn endpoint(&self) -> Result<&Arc<dyn TokenEndpoint>, CredentialError> {
        self.endpoint
            .as_ref()
            .ok_or_else(|| CredentialError::Unavailable("no token endpoint configured".into()))
    }

    pub(crate) fn peers(&self) -> Option<&Arc<dyn CredentialPeers>> {
        self.peers.as_ref()
    }

    pub(crate) fn host(
        &self,
        daemon: &Arc<AkortDaemon>,
    ) -> Result<CredentialHost, CredentialError> {
        let host = match &self.host {
            Some(source) => source.credential_host(),
            None => daemon.mesh().host_keys().map(|keys| CredentialHost {
                env_id: daemon.environment_id().to_owned(),
                signing: keys.ed25519.clone(),
                sealing: Zeroizing::new(keys.sealing.to_bytes()),
            }),
        };
        host.ok_or(CredentialError::NoHostKeys)
    }

    pub(crate) fn drop_lease(&self, account_key: &str) {
        self.leases_mut().remove(account_key);
    }

    fn leases_mut(&self) -> std::sync::MutexGuard<'_, HashMap<String, InstalledLease>> {
        self.leases.lock().unwrap_or_else(|p| p.into_inner())
    }

    // Public entry points run their whole locked section in a detached task: a cancelled caller
    // can never release the account lock while a vault write or provider call is still in flight.

    pub async fn checkout(
        self: &Arc<Self>,
        daemon: &Arc<AkortDaemon>,
        account_key: &str,
        purpose: &str,
    ) -> Result<LeaseGuard, CredentialError> {
        let (a, b) = (account_key.to_owned(), purpose.to_owned());
        let (store, daemon) = (self.clone(), daemon.clone());
        detach(async move { store.checkout_inner(&daemon, &a, &b).await }).await
    }

    pub async fn share(
        self: &Arc<Self>,
        daemon: &Arc<AkortDaemon>,
        account_key: &str,
        peer: &str,
        kind: v1::CredentialGrantKind,
    ) -> Result<v1::PushCredentialLeaseRequest, CredentialError> {
        let (a, b) = (account_key.to_owned(), peer.to_owned());
        let (store, daemon) = (self.clone(), daemon.clone());
        detach(async move { store.share_inner(&daemon, &a, &b, kind).await }).await
    }

    pub async fn unshare(
        self: &Arc<Self>,
        daemon: &Arc<AkortDaemon>,
        account_key: &str,
        peer: &str,
        reason: Option<String>,
    ) -> Result<(), CredentialError> {
        let (a, b) = (account_key.to_owned(), peer.to_owned());
        let (store, daemon) = (self.clone(), daemon.clone());
        detach(async move { store.unshare_inner(&daemon, &a, &b, reason).await }).await
    }

    pub async fn answer_access_request(
        self: &Arc<Self>,
        daemon: &Arc<AkortDaemon>,
        peer: &str,
        request: &v1::RequestAccessTokenRequest,
    ) -> Result<v1::PushCredentialLeaseRequest, CredentialError> {
        let (a, b) = (peer.to_owned(), request.clone());
        let (store, daemon) = (self.clone(), daemon.clone());
        detach(async move { store.answer_access_request_inner(&daemon, &a, &b).await }).await
    }

    pub async fn install(
        self: &Arc<Self>,
        daemon: &Arc<AkortDaemon>,
        from_peer: &str,
        push: &v1::PushCredentialLeaseRequest,
    ) -> Result<(), CredentialError> {
        let (a, b) = (from_peer.to_owned(), push.clone());
        let (store, daemon) = (self.clone(), daemon.clone());
        detach(async move { store.install_inner(&daemon, &a, &b).await }).await
    }

    pub async fn report_unauthorized(
        self: &Arc<Self>,
        daemon: &Arc<AkortDaemon>,
        account_key: &str,
        failed_generation: u64,
    ) -> Result<(), CredentialError> {
        let a = account_key.to_owned();
        let (store, daemon) = (self.clone(), daemon.clone());
        detach(async move {
            store
                .report_unauthorized_inner(&daemon, &a, failed_generation)
                .await
        })
        .await
    }

    pub async fn accept_revoke(
        self: &Arc<Self>,
        daemon: &Arc<AkortDaemon>,
        from_peer: &str,
        request: &v1::RevokeTokenLeaseRequest,
    ) -> Result<(), CredentialError> {
        let (a, b) = (from_peer.to_owned(), request.clone());
        let (store, daemon) = (self.clone(), daemon.clone());
        detach(async move { store.accept_revoke_inner(&daemon, &a, &b).await }).await
    }

    pub async fn withdraw_consent(
        self: &Arc<Self>,
        daemon: &Arc<AkortDaemon>,
        account_key: &str,
        owner_env: &str,
    ) -> Result<(), CredentialError> {
        let (a, b) = (account_key.to_owned(), owner_env.to_owned());
        let (store, daemon) = (self.clone(), daemon.clone());
        detach(async move { store.withdraw_consent_inner(&daemon, &a, &b).await }).await
    }

    pub async fn accept_share(
        self: &Arc<Self>,
        daemon: &Arc<AkortDaemon>,
        account_key: &str,
        owner_env: &str,
        kind: v1::CredentialGrantKind,
    ) -> Result<(), CredentialError> {
        let (a, b) = (account_key.to_owned(), owner_env.to_owned());
        let (store, daemon) = (self.clone(), daemon.clone());
        detach(async move { store.accept_share_inner(&daemon, &a, &b, kind).await }).await
    }

    /// Re-validates `(owner_epoch, grant_generation, token_generation)` and tombstones under the account lock.
    async fn checkout_inner(
        &self,
        daemon: &Arc<AkortDaemon>,
        account_key: &str,
        purpose: &str,
    ) -> Result<LeaseGuard, CredentialError> {
        if purpose.is_empty() {
            return Err(CredentialError::Denied("checkout needs a purpose"));
        }
        let guard = self.locks.lock(account_key).await;
        let self_env = daemon.environment_id().to_owned();
        let account = read(daemon, {
            let account_key = account_key.to_owned();
            move |sql| load_account(sql, &account_key)
        })
        .await?
        .ok_or(CredentialError::NotFound)?;
        if account.owner_env_id == self_env {
            return self.owner_checkout(daemon, &account, &guard).await;
        }
        let now = now_ms(daemon);
        if !self.leases_mut().contains_key(account_key) {
            self.restore_static_lease(daemon, account_key, &self_env)
                .await?;
        }
        let (epoch, grant_generation, token_generation, expires_at_ms) = {
            let leases = self.leases_mut();
            let lease = leases.get(account_key).ok_or(CredentialError::NotFound)?;
            (
                lease.owner_epoch,
                lease.grant_generation,
                lease.token_generation,
                lease.expires_at_ms,
            )
        };
        if expires_at_ms != 0 && now >= expires_at_ms {
            self.drop_lease(account_key);
            return Err(CredentialError::Expired);
        }
        let fence = read(daemon, {
            let (account_key, self_env) = (account_key.to_owned(), self_env.clone());
            move |sql| {
                Ok((
                    load_grant(sql, &account_key, &self_env)?,
                    tombstoned(sql, &account_key, &self_env, epoch, grant_generation)?,
                ))
            }
        })
        .await?;
        let (Some(grant), is_tombstoned) = fence else {
            self.drop_lease(account_key);
            return Err(CredentialError::NotFound);
        };
        if is_tombstoned || grant.revoked {
            self.drop_lease(account_key);
            return Err(CredentialError::Tombstoned);
        }
        if account.owner_epoch != epoch
            || grant.owner_epoch != epoch
            || grant.grant_generation != grant_generation
            || grant.token_generation != token_generation
        {
            self.drop_lease(account_key);
            return Err(CredentialError::Stale(
                "lease no longer matches the durable fence",
            ));
        }
        let leases = self.leases_mut();
        let lease = leases.get(account_key).ok_or(CredentialError::NotFound)?;
        Ok(LeaseGuard {
            token: lease.token.clone(),
            token_generation: lease.token_generation,
        })
    }

    async fn owner_checkout(
        &self,
        daemon: &Arc<AkortDaemon>,
        account: &AccountRow,
        guard: &tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<LeaseGuard, CredentialError> {
        match account.state {
            CredentialAccountState::Active => {}
            CredentialAccountState::Draining | CredentialAccountState::Purged => {
                return Err(CredentialError::TransferInProgress);
            }
            CredentialAccountState::AwaitingReauth | CredentialAccountState::Disconnected => {
                return Err(CredentialError::AuthRequired);
            }
        }
        let (_, token) = self
            .owner_access(daemon, &account.account_key, guard)
            .await?;
        Ok(LeaseGuard {
            token,
            token_generation: 0,
        })
    }

    /// The owner's current upstream access token, refreshed first when it has expired.
    async fn owner_access(
        &self,
        daemon: &Arc<AkortDaemon>,
        account_key: &str,
        guard: &tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<(i64, Zeroizing<Vec<u8>>), CredentialError> {
        let vault = self.vault()?;
        let marked = read(daemon, {
            let account_key = account_key.to_owned();
            move |sql| Ok(load_account(sql, &account_key)?.is_some_and(|a| a.refresh_in_progress))
        })
        .await?;
        if marked {
            // A crash left a refresh in flight: settle it (digest check, else one probe) first.
            refresh::refresh_locked(daemon, self, account_key, guard).await?;
        }
        let stored = vault
            .get(&refresh::access_token_key(account_key))
            .await?
            .ok_or(CredentialError::AuthRequired)?;
        let (expires_at_ms, token) = refresh::decode_access(&stored)?;
        if expires_at_ms == 0 || now_ms(daemon) < expires_at_ms {
            return Ok((expires_at_ms, token));
        }
        refresh::refresh_locked(daemon, self, account_key, guard).await?;
        let stored = vault
            .get(&refresh::access_token_key(account_key))
            .await?
            .ok_or(CredentialError::AuthRequired)?;
        refresh::decode_access(&stored)
    }

    /// Owner: opt `peer` into `account_key` (bumping `grant_generation`) and push a first lease.
    async fn share_inner(
        &self,
        daemon: &Arc<AkortDaemon>,
        account_key: &str,
        peer: &str,
        kind: v1::CredentialGrantKind,
    ) -> Result<v1::PushCredentialLeaseRequest, CredentialError> {
        if kind == v1::CredentialGrantKind::OauthLease && !class2_eligible(account_key) {
            return Err(CredentialError::OpaqueCli);
        }
        self.vault()?;
        self.host(daemon)?;
        let guard = self.locks.lock(account_key).await;
        let self_env = daemon.environment_id().to_owned();
        let kind_sql = match kind {
            v1::CredentialGrantKind::Static => "static",
            v1::CredentialGrantKind::OauthLease => "oauth_lease",
        };
        write(daemon, {
            let (account_key, peer) = (account_key.to_owned(), peer.to_owned());
            move |tx| {
                let sql = tx.sql();
                let account = owned_active_account(sql, &account_key, &self_env)?;
                if account.kind != kind_sql {
                    return Err(CredentialError::Denied(
                        "share kind must match the enrolled account class",
                    ));
                }
                if peer == self_env || load_peer_sealing(sql, &peer)?.is_none() {
                    return Err(CredentialError::Denied("peer is not a linked, unrevoked pin"));
                }
                sql.execute(
                    "INSERT INTO credential_grants
                       (account_key, peer_env_id, kind, sharing_state, owner_env_id, owner_epoch,
                        grant_generation, token_generation, revoked, lease_expires_at_ms)
                     VALUES (?1, ?2, ?3, 'active', ?4, ?5, 1, 0, 0, NULL)
                     ON CONFLICT (account_key, peer_env_id) DO UPDATE SET
                       kind = excluded.kind, sharing_state = 'active', owner_env_id = excluded.owner_env_id,
                       owner_epoch = excluded.owner_epoch,
                       grant_generation = credential_grants.grant_generation + 1,
                       token_generation = 0, revoked = 0, lease_expires_at_ms = NULL",
                    params![account_key, peer, kind_sql, self_env, account.owner_epoch as i64],
                )?;
                Ok(())
            }
        })
        .await?;
        let push = self.issue_locked(daemon, account_key, peer, &guard).await?;
        drop(guard);
        self.send_push(daemon, peer, push.clone()).await;
        Ok(push)
    }

    /// Owner: stop sharing with `peer`; the tombstone commits before any peer is told.
    async fn unshare_inner(
        &self,
        daemon: &Arc<AkortDaemon>,
        account_key: &str,
        peer: &str,
        reason: Option<String>,
    ) -> Result<(), CredentialError> {
        let guard = self.locks.lock(account_key).await;
        let self_env = daemon.environment_id().to_owned();
        let now = now_ms(daemon);
        let revoked = write(daemon, {
            let (account_key, peer) = (account_key.to_owned(), peer.to_owned());
            move |tx| {
                let sql = tx.sql();
                let grant =
                    load_grant(sql, &account_key, &peer)?.ok_or(CredentialError::NotFound)?;
                if grant.owner_env_id != self_env {
                    return Err(CredentialError::Denied("this host does not own the grant"));
                }
                tombstone_grant(sql, &account_key, &peer, &grant, now)?;
                Ok(grant)
            }
        })
        .await?;
        drop(guard);
        if let Some(peers) = self.peers() {
            let request = v1::RevokeTokenLeaseRequest {
                meta: None,
                account_key: account_key.to_owned(),
                peer_env_id: peer.to_owned(),
                owner_epoch: revoked.owner_epoch,
                grant_generation: revoked.grant_generation,
                reason,
            };
            let _ = peers.revoke_lease(daemon, peer, request).await;
        }
        Ok(())
    }

    /// Owner: issue a fresh lease to `peer`; the generation bump and `dispatch_credentials`
    /// registration commit before the lease is sealed or sent (S9).
    pub(crate) async fn issue_locked(
        &self,
        daemon: &Arc<AkortDaemon>,
        account_key: &str,
        peer: &str,
        guard: &tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<v1::PushCredentialLeaseRequest, CredentialError> {
        let host = self.host(daemon)?;
        let (expires_at_ms, token) = self.owner_access(daemon, account_key, guard).await?;
        let now = now_ms(daemon);
        let (grant, sealing_pub, class) = write(daemon, {
            let (account_key, peer, self_env) =
                (account_key.to_owned(), peer.to_owned(), host.env_id.clone());
            move |tx| {
                let sql = tx.sql();
                let account = owned_active_account(sql, &account_key, &self_env)?;
                if account.kind == "oauth_lease" && !class2_eligible(&account_key) {
                    return Err(CredentialError::OpaqueCli);
                }
                let sealing_pub = load_peer_sealing(sql, &peer)?.ok_or(CredentialError::Denied(
                    "peer is not a linked, unrevoked pin",
                ))?;
                let grant =
                    load_grant(sql, &account_key, &peer)?.ok_or(CredentialError::NotFound)?;
                if grant.revoked
                    || grant.sharing_state != "active"
                    || tombstoned(
                        sql,
                        &account_key,
                        &peer,
                        grant.owner_epoch,
                        grant.grant_generation,
                    )?
                {
                    return Err(CredentialError::Tombstoned);
                }
                if grant.owner_epoch != account.owner_epoch {
                    return Err(CredentialError::Stale(
                        "grant belongs to an older owner epoch",
                    ));
                }
                sql.execute(
                    "UPDATE credential_grants SET token_generation = token_generation + 1,
                       lease_expires_at_ms = ?3
                     WHERE account_key = ?1 AND peer_env_id = ?2",
                    params![account_key, peer, expires_at_ms],
                )?;
                let grant =
                    load_grant(sql, &account_key, &peer)?.ok_or(CredentialError::NotFound)?;
                record_issuance(
                    sql,
                    &account_key,
                    &peer,
                    &grant,
                    account.token_revision,
                    expires_at_ms,
                    now,
                )?;
                let credential_id = lease_credential_id(&account_key, &grant);
                register_live_dispatches(sql, &peer, &credential_id, expires_at_ms, now)?;
                Ok((grant, sealing_pub, account.kind))
            }
        })
        .await?;
        let fence = LeaseFence {
            class: &class,
            account_key,
            recipient: peer,
            sender: &host.env_id,
            owner_epoch: grant.owner_epoch,
            grant_generation: grant.grant_generation,
            token_generation: grant.token_generation,
            expires_at_ms,
        };
        let ciphertext = akort_mesh::sealed::seal(&sealing_pub, &fence.header(), &token)
            .map_err(|_| CredentialError::Seal)?;
        Ok(v1::PushCredentialLeaseRequest {
            meta: None,
            account_key: account_key.to_owned(),
            recipient_peer_id: peer.to_owned(),
            owner_epoch: grant.owner_epoch,
            grant_generation: grant.grant_generation,
            token_generation: grant.token_generation,
            expires_at: expiry_timestamp(expires_at_ms),
            envelope: Some(v1::SecretEnvelope {
                secret_id: account_key.to_owned(),
                owner_epoch: grant.owner_epoch,
                grant_generation: grant.grant_generation,
                version: grant.token_generation,
                sender_env_id: host.env_id.clone(),
                recipient_env_id: peer.to_owned(),
                nonce: Vec::new(),
                ciphertext,
            }),
        })
    }

    async fn send_push(
        &self,
        daemon: &Arc<AkortDaemon>,
        peer: &str,
        push: v1::PushCredentialLeaseRequest,
    ) {
        if let Some(peers) = self.peers() {
            // A failed send leaves the registered row live until it expires (S9).
            let _ = peers.push_lease(daemon, peer, push).await;
        }
    }

    /// Owner: answer a consumer's 401. Coalesced: only a peer still holding the token behind the
    /// current vault access token triggers an upstream refresh; everyone else gets a re-issue.
    async fn answer_access_request_inner(
        &self,
        daemon: &Arc<AkortDaemon>,
        peer: &str,
        request: &v1::RequestAccessTokenRequest,
    ) -> Result<v1::PushCredentialLeaseRequest, CredentialError> {
        if request.requester_peer_id != peer {
            return Err(CredentialError::Denied(
                "requester_peer_id must be the calling peer",
            ));
        }
        let guard = self.locks.lock(&request.account_key).await;
        let grant = read(daemon, {
            let (account_key, peer) = (request.account_key.clone(), peer.to_owned());
            move |sql| {
                let grant = load_grant(sql, &account_key, &peer)?;
                Ok(match grant {
                    Some(grant)
                        if !grant.revoked
                            && !tombstoned(
                                sql,
                                &account_key,
                                &peer,
                                grant.owner_epoch,
                                grant.grant_generation,
                            )? =>
                    {
                        Some(grant)
                    }
                    _ => None,
                })
            }
        })
        .await?
        .ok_or(CredentialError::Tombstoned)?;
        if grant.owner_epoch != request.owner_epoch
            || grant.grant_generation != request.grant_generation
        {
            return Err(CredentialError::Stale("request names a stale grant"));
        }
        // Refresh only when the failed lease was cut from the upstream token revision still
        // current; every other 401 (an older revision, or no record) gets a re-issue instead.
        let (issued_revision, current_revision) = read(daemon, {
            let (account_key, peer, request) = (
                request.account_key.clone(),
                peer.to_owned(),
                request.clone(),
            );
            move |sql| {
                let current = load_account(sql, &account_key)?
                    .ok_or(CredentialError::NotFound)?
                    .token_revision;
                Ok((
                    issued_revision(sql, &account_key, &peer, &request)?,
                    current,
                ))
            }
        })
        .await?;
        if issued_revision == Some(current_revision) {
            refresh::refresh_locked(daemon, self, &request.account_key, &guard).await?;
        }
        self.issue_locked(daemon, &request.account_key, peer, &guard)
            .await
    }

    /// Consumer: verify the fence tuple, open the sealed token and keep it in RAM.
    async fn install_inner(
        &self,
        daemon: &Arc<AkortDaemon>,
        from_peer: &str,
        push: &v1::PushCredentialLeaseRequest,
    ) -> Result<(), CredentialError> {
        let vault = self.vault()?.clone();
        let host = self.host(daemon)?;
        let envelope = push.envelope.as_ref().ok_or(CredentialError::Seal)?;
        if push.recipient_peer_id != host.env_id
            || envelope.recipient_env_id != host.env_id
            || envelope.sender_env_id != from_peer
            || envelope.secret_id != push.account_key
            || envelope.owner_epoch != push.owner_epoch
            || envelope.grant_generation != push.grant_generation
            || envelope.version != push.token_generation
        {
            return Err(CredentialError::Denied(
                "lease envelope does not match its fence",
            ));
        }
        // Every read below that guards the install (consent class, owner, fence) happens under
        // the account lock, and the commit re-checks the class in its own transaction.
        let _guard = self.locks.lock(&push.account_key).await;
        // A static opt-in only opens a lease sealed under the static class, and vice versa.
        let class = read(daemon, {
            let (account_key, from_peer, self_env) = (
                push.account_key.clone(),
                from_peer.to_owned(),
                host.env_id.clone(),
            );
            move |sql| {
                let consent = load_grant(sql, &account_key, &self_env)?.ok_or(
                    CredentialError::Denied("this host has not opted in to the account"),
                )?;
                let owner = match load_account(sql, &account_key)? {
                    Some(account) => account.owner_env_id,
                    None => consent.owner_env_id,
                };
                match owner == from_peer {
                    true => Ok(consent.kind),
                    false => Err(CredentialError::Denied(
                        "lease sender is not the credential owner",
                    )),
                }
            }
        })
        .await?;
        let expires_at_ms = expiry_ms(push.expires_at.as_ref())?;
        let fence = LeaseFence {
            class: &class,
            account_key: &push.account_key,
            recipient: &host.env_id,
            sender: from_peer,
            owner_epoch: push.owner_epoch,
            grant_generation: push.grant_generation,
            token_generation: push.token_generation,
            expires_at_ms,
        };
        let token = akort_mesh::sealed::open(&host.sealing, &fence.header(), &envelope.ciphertext)
            .map_err(|_| CredentialError::Seal)?;
        let now = now_ms(daemon);
        if expires_at_ms != 0 && now >= expires_at_ms {
            return Err(CredentialError::Expired);
        }
        // Validate before touching the vault, so a stale or reordered push never overwrites it.
        read(daemon, {
            let (push, from_peer, self_env) =
                (push.clone(), from_peer.to_owned(), host.env_id.clone());
            let class = class.clone();
            move |sql| {
                let arrival = Arrival {
                    push: &push,
                    from_peer: &from_peer,
                    self_env: &self_env,
                    expires_at_ms,
                    now,
                    class: &class,
                };
                accept_push(sql, &arrival, false)
            }
        })
        .await?;
        if class == "static" {
            // Vault first, tagged with the fence it belongs to; a crash before the SQL commit
            // leaves a tag that no longer matches, which restore deletes instead of serving.
            let record = StaticSecret {
                owner_epoch: push.owner_epoch,
                grant_generation: push.grant_generation,
                token_generation: push.token_generation,
            }
            .encode(&token);
            vault
                .put(&consumer_secret_key(&push.account_key), &record)
                .await?;
        }
        write(daemon, {
            let (push, from_peer, self_env) =
                (push.clone(), from_peer.to_owned(), host.env_id.clone());
            move |tx| {
                let arrival = Arrival {
                    push: &push,
                    from_peer: &from_peer,
                    self_env: &self_env,
                    expires_at_ms,
                    now,
                    class: &class,
                };
                accept_push(tx.sql(), &arrival, true)
            }
        })
        .await?;
        self.leases_mut().insert(
            push.account_key.clone(),
            InstalledLease {
                owner_epoch: push.owner_epoch,
                grant_generation: push.grant_generation,
                token_generation: push.token_generation,
                expires_at_ms,
                token,
            },
        );
        Ok(())
    }

    /// Consumer: after a provider 401, ask the owner for a fresh lease (coalesced locally too).
    async fn report_unauthorized_inner(
        &self,
        daemon: &Arc<AkortDaemon>,
        account_key: &str,
        failed_generation: u64,
    ) -> Result<(), CredentialError> {
        let peers = self
            .peers()
            .ok_or_else(|| CredentialError::Unavailable("no mesh peers configured".into()))?
            .clone();
        let request = {
            let _guard = self.locks.lock(account_key).await;
            let leases = self.leases_mut();
            let lease = leases.get(account_key).ok_or(CredentialError::NotFound)?;
            if lease.token_generation > failed_generation {
                return Ok(());
            }
            v1::RequestAccessTokenRequest {
                account_key: account_key.to_owned(),
                requester_peer_id: daemon.environment_id().to_owned(),
                owner_epoch: lease.owner_epoch,
                grant_generation: lease.grant_generation,
                failed_generation,
            }
        };
        let owner = read(daemon, {
            let account_key = account_key.to_owned();
            move |sql| load_account(sql, &account_key)
        })
        .await?
        .ok_or(CredentialError::NotFound)?
        .owner_env_id;
        let response = peers.request_access_token(daemon, &owner, request).await?;
        if let Some(issue) = response.issue {
            return Err(CredentialError::Unavailable(format!(
                "owner refused: {:?}",
                issue.code
            )));
        }
        let push = v1::PushCredentialLeaseRequest {
            meta: None,
            account_key: account_key.to_owned(),
            recipient_peer_id: daemon.environment_id().to_owned(),
            owner_epoch: response.envelope.as_ref().map_or(0, |e| e.owner_epoch),
            grant_generation: response.envelope.as_ref().map_or(0, |e| e.grant_generation),
            token_generation: response.token_generation,
            expires_at: response.expires_at,
            envelope: response.envelope,
        };
        match self.install_inner(daemon, &owner, &push).await {
            // A concurrent 401 already installed a newer lease from the same owner.
            Err(CredentialError::Stale(_))
                if self
                    .leases_mut()
                    .get(account_key)
                    .is_some_and(|lease| lease.token_generation >= push.token_generation) =>
            {
                Ok(())
            }
            outcome => outcome,
        }
    }

    /// Consumer: the owner revoked; the tombstone commits, then RAM is zeroed.
    async fn accept_revoke_inner(
        &self,
        daemon: &Arc<AkortDaemon>,
        from_peer: &str,
        request: &v1::RevokeTokenLeaseRequest,
    ) -> Result<(), CredentialError> {
        let _guard = self.locks.lock(&request.account_key).await;
        let self_env = daemon.environment_id().to_owned();
        let now = now_ms(daemon);
        let covers_current = write(daemon, {
            let (request, from_peer) = (request.clone(), from_peer.to_owned());
            move |tx| {
                let sql = tx.sql();
                let grant = load_grant(sql, &request.account_key, &self_env)?
                    .ok_or(CredentialError::NotFound)?;
                if grant.owner_env_id != from_peer || request.peer_env_id != self_env {
                    return Err(CredentialError::Denied(
                        "only the credential owner may revoke",
                    ));
                }
                sql.execute(
                    "INSERT OR IGNORE INTO credential_revocations
                       (account_key, peer_env_id, owner_epoch, grant_generation, revoked_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        request.account_key,
                        self_env,
                        request.owner_epoch as i64,
                        request.grant_generation as i64,
                        now
                    ],
                )?;
                let covers_current = request.owner_epoch == grant.owner_epoch
                    && request.grant_generation >= grant.grant_generation;
                if covers_current {
                    sql.execute(
                        "UPDATE credential_grants SET revoked = 1
                         WHERE account_key = ?1 AND peer_env_id = ?2",
                        params![request.account_key, self_env],
                    )?;
                }
                Ok(covers_current)
            }
        })
        .await?;
        // A delayed revoke of an older generation must not wipe the newer live lease.
        match covers_current {
            true => self.forget_consumer_secret(&request.account_key).await,
            false => Ok(()),
        }
    }

    /// Consumer: withdraw consent. The local tombstone commits first, then RAM is zeroed, so
    /// later pushes for this or any older generation are refused until a new opt-in.
    async fn withdraw_consent_inner(
        &self,
        daemon: &Arc<AkortDaemon>,
        account_key: &str,
        owner_env: &str,
    ) -> Result<(), CredentialError> {
        let _guard = self.locks.lock(account_key).await;
        let self_env = daemon.environment_id().to_owned();
        let now = now_ms(daemon);
        write(daemon, {
            let (account_key, owner_env) = (account_key.to_owned(), owner_env.to_owned());
            move |tx| {
                let sql = tx.sql();
                let grant =
                    load_grant(sql, &account_key, &self_env)?.ok_or(CredentialError::NotFound)?;
                if grant.owner_env_id != owner_env {
                    return Err(CredentialError::Denied("consent names a different owner"));
                }
                tombstone_grant(sql, &account_key, &self_env, &grant, now)?;
                sql.execute(
                    "UPDATE credential_grants SET sharing_state = 'purged'
                     WHERE account_key = ?1 AND peer_env_id = ?2",
                    params![account_key, self_env],
                )?;
                Ok(())
            }
        })
        .await?;
        self.forget_consumer_secret(account_key).await
    }

    /// Consumer: zero the RAM lease and the persisted Class 1 copy (confirmed delete).
    pub(crate) async fn forget_consumer_secret(
        &self,
        account_key: &str,
    ) -> Result<(), CredentialError> {
        self.drop_lease(account_key);
        if let Some(vault) = &self.vault {
            let key = consumer_secret_key(account_key);
            vault.delete(&key).await?;
            if vault.get(&key).await?.is_some() {
                return Err(CredentialError::Daemon(DaemonError::VaultUnavailable(
                    "consumer secret delete was not confirmed".into(),
                )));
            }
        }
        Ok(())
    }

    /// After a restart a Class 1 lease comes back from the vault, re-fenced by the grant row.
    async fn restore_static_lease(
        &self,
        daemon: &Arc<AkortDaemon>,
        account_key: &str,
        self_env: &str,
    ) -> Result<(), CredentialError> {
        let grant = read(daemon, {
            let (account_key, self_env) = (account_key.to_owned(), self_env.to_owned());
            move |sql| load_grant(sql, &account_key, &self_env)
        })
        .await?;
        let Some(grant) = grant.filter(|g| g.kind == "static" && !g.revoked) else {
            return Ok(());
        };
        let vault = self.vault()?;
        let key = consumer_secret_key(account_key);
        let Some(stored) = vault.get(&key).await? else {
            return Ok(());
        };
        let committed = StaticSecret {
            owner_epoch: grant.owner_epoch,
            grant_generation: grant.grant_generation,
            token_generation: grant.token_generation,
        };
        let Some(token) = committed.open(&stored) else {
            // Written for a fence that never committed (or a stale one): never served.
            vault.delete(&key).await?;
            return Ok(());
        };
        self.leases_mut().insert(
            account_key.to_owned(),
            InstalledLease {
                owner_epoch: grant.owner_epoch,
                grant_generation: grant.grant_generation,
                token_generation: grant.token_generation,
                expires_at_ms: grant.lease_expires_at_ms.unwrap_or(0),
                token,
            },
        );
        Ok(())
    }

    /// Consumer: opt in to leases for `account_key` from `owner_env` (the per-peer consent row).
    async fn accept_share_inner(
        &self,
        daemon: &Arc<AkortDaemon>,
        account_key: &str,
        owner_env: &str,
        kind: v1::CredentialGrantKind,
    ) -> Result<(), CredentialError> {
        if kind == v1::CredentialGrantKind::OauthLease && !class2_eligible(account_key) {
            return Err(CredentialError::OpaqueCli);
        }
        self.vault()?;
        let _guard = self.locks.lock(account_key).await;
        let self_env = daemon.environment_id().to_owned();
        let kind_sql = match kind {
            v1::CredentialGrantKind::Static => "static",
            v1::CredentialGrantKind::OauthLease => "oauth_lease",
        };
        write(daemon, {
            let (account_key, owner_env) = (account_key.to_owned(), owner_env.to_owned());
            move |tx| {
                let sql = tx.sql();
                if load_peer_sealing(sql, &owner_env)?.is_none() {
                    return Err(CredentialError::Denied(
                        "owner is not a linked, unrevoked pin",
                    ));
                }
                if load_account(sql, &account_key)?.is_some_and(|a| a.owner_env_id != owner_env) {
                    return Err(CredentialError::Denied("account has a different owner"));
                }
                sql.execute(
                    "INSERT INTO credential_grants
                       (account_key, peer_env_id, kind, sharing_state, owner_env_id, owner_epoch,
                        grant_generation, token_generation, revoked)
                     VALUES (?1, ?2, ?3, 'active', ?4, 1, 0, 0, 0)
                     ON CONFLICT (account_key, peer_env_id) DO UPDATE SET
                       kind = excluded.kind, owner_env_id = excluded.owner_env_id,
                       sharing_state = 'active'",
                    params![account_key, self_env, kind_sql, owner_env],
                )?;
                Ok(())
            }
        })
        .await
    }
}

/// The fence tuple a lease is sealed under; the header is the AEAD associated data.
#[derive(Clone, Copy)]
struct LeaseFence<'a> {
    /// `static` or `oauth_lease`: the owner's enrolled class, checked against the consumer's opt-in.
    class: &'a str,
    account_key: &'a str,
    recipient: &'a str,
    sender: &'a str,
    owner_epoch: u64,
    grant_generation: u64,
    token_generation: u64,
    expires_at_ms: i64,
}

impl LeaseFence<'_> {
    fn header(&self) -> Vec<u8> {
        let mut out = b"akort-lease-v2".to_vec();
        for field in [self.class, self.account_key, self.recipient, self.sender] {
            out.extend_from_slice(&(field.len() as u32).to_be_bytes());
            out.extend_from_slice(field.as_bytes());
        }
        out.extend_from_slice(&self.owner_epoch.to_be_bytes());
        out.extend_from_slice(&self.grant_generation.to_be_bytes());
        out.extend_from_slice(&self.token_generation.to_be_bytes());
        out.extend_from_slice(&self.expires_at_ms.to_be_bytes());
        out
    }
}

/// Every fence check first; writes happen only when `apply`, so the same function validates a
/// push before its vault write and commits it after.
/// A lease arriving at a consumer, with the class it was authenticated under.
#[derive(Clone, Copy)]
struct Arrival<'a> {
    push: &'a v1::PushCredentialLeaseRequest,
    from_peer: &'a str,
    self_env: &'a str,
    expires_at_ms: i64,
    now: i64,
    class: &'a str,
}

fn accept_push(
    sql: &rusqlite::Connection,
    arrival: &Arrival<'_>,
    apply: bool,
) -> Result<String, CredentialError> {
    let Arrival {
        push,
        from_peer,
        self_env,
        expires_at_ms,
        now,
        class,
    } = *arrival;
    let grant = load_grant(sql, &push.account_key, self_env)?.ok_or(CredentialError::Denied(
        "this host has not opted in to the account",
    ))?;
    if grant.kind != class {
        return Err(CredentialError::Denied(
            "the opt-in class changed since the lease was authenticated",
        ));
    }
    if grant.sharing_state == "purged" {
        return Err(CredentialError::Denied(
            "this host withdrew consent for the account",
        ));
    }
    let known_owner = load_account(sql, &push.account_key)?.is_some();
    match load_account(sql, &push.account_key)? {
        Some(account) => {
            if account.owner_env_id != from_peer {
                return Err(CredentialError::Denied(
                    "lease sender is not the credential owner",
                ));
            }
            if push.owner_epoch != account.owner_epoch {
                return Err(CredentialError::Stale("lease names another owner epoch"));
            }
        }
        None => {
            if grant.owner_env_id != from_peer {
                return Err(CredentialError::Denied(
                    "lease sender is not the opted-in owner",
                ));
            }
            if push.owner_epoch == 0 {
                return Err(CredentialError::Stale("owner epoch must be at least 1"));
            }
        }
    }
    if tombstoned(
        sql,
        &push.account_key,
        self_env,
        push.owner_epoch,
        push.grant_generation,
    )? {
        return Err(CredentialError::Tombstoned);
    }
    let same_epoch = push.owner_epoch == grant.owner_epoch;
    let fresh = !same_epoch
        || push.grant_generation > grant.grant_generation
        || (push.grant_generation == grant.grant_generation
            && push.token_generation > grant.token_generation);
    if !fresh {
        return Err(CredentialError::Stale("token_generation is not newer"));
    }
    if !apply {
        return Ok(grant.kind);
    }
    if !known_owner {
        sql.execute(
            "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, updated_at_ms)
             VALUES (?1, ?2, ?3, 'active', ?4)",
            params![push.account_key, from_peer, push.owner_epoch as i64, now],
        )?;
    }
    sql.execute(
        "UPDATE credential_grants SET owner_env_id = ?3, owner_epoch = ?4, grant_generation = ?5,
           token_generation = ?6, lease_expires_at_ms = ?7, revoked = 0, sharing_state = 'active'
         WHERE account_key = ?1 AND peer_env_id = ?2",
        params![
            push.account_key,
            self_env,
            from_peer,
            push.owner_epoch as i64,
            push.grant_generation as i64,
            push.token_generation as i64,
            expires_at_ms
        ],
    )?;
    Ok(grant.kind)
}

/// Gates a vault whose operations complete within a single poll (in-memory vaults): the ticket
/// spans the call, so `drain` never waits on a task that still needs a runtime thread. Vaults
/// that block (the keyring) take their ticket inside their own blocking job instead
/// (`LeaseStore::with_self_gated_vault`). A wrapped vault that returns `Pending` breaks that
/// contract, so the mutation is refused rather than awaited past a drain.
struct GatedVault {
    inner: Arc<dyn SecretVault>,
    gate: Arc<VaultGate>,
}

async fn in_one_poll(mut operation: Io<'_, Result<(), DaemonError>>) -> Result<(), DaemonError> {
    match std::future::poll_fn(|cx| std::task::Poll::Ready(operation.as_mut().poll(cx))).await {
        std::task::Poll::Ready(outcome) => outcome,
        std::task::Poll::Pending => Err(DaemonError::VaultUnavailable(
            "an injected vault must complete in one poll; use LeaseStore::with_self_gated_vault"
                .into(),
        )),
    }
}

impl SecretVault for GatedVault {
    fn put<'a>(&'a self, key: &'a str, secret: &'a [u8]) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async move {
            let _ticket = self.gate.enter()?;
            in_one_poll(self.inner.put(key, secret)).await
        })
    }

    fn get<'a>(&'a self, key: &'a str) -> Io<'a, Result<Option<Zeroizing<Vec<u8>>>, DaemonError>> {
        self.inner.get(key)
    }

    fn delete<'a>(&'a self, key: &'a str) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async move {
            let _ticket = self.gate.enter()?;
            in_one_poll(self.inner.delete(key)).await
        })
    }
}

/// Boot (S9): an account a crash left mid-refresh goes to `AuthRequired` in the boot writer
/// transaction, before anything can serve it. No probe: the user re-authorizes.
pub fn settle_interrupted_refreshes(tx: &mut Tx) -> Result<usize, Rejection> {
    tx.sql()
        .execute(
            "UPDATE credential_accounts SET state = 'disconnected', refresh_in_progress = 0,
               old_token_digest = NULL
             WHERE refresh_in_progress = 1",
            [],
        )
        .map_err(|_| invalid())
}

/// Retries a stored, unacknowledged transfer proof as soon as its successor's session is
/// admitted, instead of waiting for the next sweep tick.
pub fn register_reconnect_hook(daemon: &Arc<AkortDaemon>) {
    super::peer_router::on_peer_connected(
        daemon,
        Box::new(|daemon, env_id| {
            let (daemon, env_id) = (daemon.clone(), env_id.to_owned());
            tokio::spawn(async move {
                for (account, activated) in
                    refresh::resume_activations(&daemon, Some(&env_id)).await
                {
                    tracing::debug!(%account, activated, "activation redelivered on reconnect");
                }
            });
        }),
    );
}

/// Periodic (mesh sweep tick, first run at boot): redeliver unacknowledged activations — a
/// peer that reconnects is retried within one tick — and prune expired issuance history.
pub async fn sweep(daemon: &Arc<AkortDaemon>) {
    for (account, activated) in refresh::resume_pending_activations(daemon).await {
        tracing::debug!(%account, activated, "credential activation redelivery");
    }
    let now = now_ms(daemon);
    let pruned = write(daemon, move |tx| {
        Ok(tx.sql().execute(
            "DELETE FROM credential_issuances WHERE expires_at_ms != 0 AND expires_at_ms <= ?1",
            params![now],
        )?)
    })
    .await;
    if let Err(error) = pruned {
        tracing::warn!(%error, "credential issuance prune failed");
    }
}

/// Vault key for a consumer's persisted Class 1 secret.
fn consumer_secret_key(account_key: &str) -> String {
    format!("akort/lease/{account_key}/static")
}

/// The fence a persisted Class 1 secret was written for; the vault value is `tag || token`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StaticSecret {
    owner_epoch: u64,
    grant_generation: u64,
    token_generation: u64,
}

impl StaticSecret {
    const MAGIC: &'static [u8] = b"akort-static-v1";

    fn tag(&self) -> Vec<u8> {
        let mut tag = Self::MAGIC.to_vec();
        tag.extend_from_slice(&self.owner_epoch.to_be_bytes());
        tag.extend_from_slice(&self.grant_generation.to_be_bytes());
        tag.extend_from_slice(&self.token_generation.to_be_bytes());
        tag
    }

    fn encode(&self, token: &[u8]) -> Zeroizing<Vec<u8>> {
        let mut out = Zeroizing::new(self.tag());
        out.extend_from_slice(token);
        out
    }

    /// The token, only when `stored` was written for exactly this fence.
    fn open(&self, stored: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
        let tag = self.tag();
        stored
            .strip_prefix(tag.as_slice())
            .map(|token| Zeroizing::new(token.to_vec()))
    }
}

/// The upstream revision behind the lease a 401 names; `None` when no issuance was recorded.
fn issued_revision(
    sql: &rusqlite::Connection,
    account_key: &str,
    peer: &str,
    request: &v1::RequestAccessTokenRequest,
) -> Result<Option<u64>, CredentialError> {
    Ok(sql
        .query_row(
            "SELECT token_revision FROM credential_issuances
             WHERE account_key = ?1 AND peer_env_id = ?2 AND owner_epoch = ?3
               AND grant_generation = ?4 AND token_generation = ?5",
            params![
                account_key,
                peer,
                request.owner_epoch as i64,
                request.grant_generation as i64,
                request.failed_generation as i64
            ],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .map(|revision| revision as u64))
}

/// Records an issued bearer (live upstream until `expires_at_ms`) and supersedes the peer's older ones.
fn record_issuance(
    sql: &rusqlite::Connection,
    account_key: &str,
    peer: &str,
    grant: &GrantRow,
    token_revision: u64,
    expires_at_ms: i64,
    now: i64,
) -> Result<(), CredentialError> {
    sql.execute(
        "UPDATE credential_issuances SET superseded_at_ms = ?3
         WHERE account_key = ?1 AND peer_env_id = ?2 AND superseded_at_ms IS NULL",
        params![account_key, peer, now],
    )?;
    sql.execute(
        "INSERT INTO credential_issuances
           (account_key, peer_env_id, owner_epoch, grant_generation, token_generation,
            token_revision, expires_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            account_key,
            peer,
            grant.owner_epoch as i64,
            grant.grant_generation as i64,
            grant.token_generation as i64,
            token_revision as i64,
            expires_at_ms
        ],
    )?;
    Ok(())
}

/// `credential_accounts` row.
#[derive(Debug, Clone)]
pub struct AccountRow {
    pub account_key: String,
    pub owner_env_id: String,
    pub owner_epoch: u64,
    pub state: CredentialAccountState,
    pub transfer_id: Option<String>,
    pub successor_env_id: Option<String>,
    pub refresh_in_progress: bool,
    pub old_token_digest: Option<Vec<u8>>,
    pub purge_proof: Option<Vec<u8>>,
    pub updated_at_ms: i64,
    /// `static` or `oauth_lease`; fixed at enrollment (0010 trigger).
    pub kind: String,
    pub token_revision: u64,
    pub activation_acked_at_ms: Option<i64>,
    pub activated_transfer_id: Option<String>,
}

pub fn load_account(
    sql: &rusqlite::Connection,
    account_key: &str,
) -> Result<Option<AccountRow>, CredentialError> {
    let row = sql
        .query_row(
            "SELECT owner_env_id, owner_epoch, state, transfer_id, successor_env_id,
                    refresh_in_progress, old_token_digest, purge_proof, updated_at_ms, kind,
                    token_revision, activation_acked_at_ms, activated_transfer_id
             FROM credential_accounts WHERE account_key = ?1",
            params![account_key],
            |row| {
                Ok((
                    AccountRow {
                        account_key: account_key.to_owned(),
                        owner_env_id: row.get(0)?,
                        owner_epoch: row.get::<_, i64>(1)? as u64,
                        state: CredentialAccountState::Active,
                        transfer_id: row.get(3)?,
                        successor_env_id: row.get(4)?,
                        refresh_in_progress: row.get(5)?,
                        old_token_digest: row.get(6)?,
                        purge_proof: row.get(7)?,
                        updated_at_ms: row.get(8)?,
                        kind: row.get(9)?,
                        token_revision: row.get::<_, i64>(10)? as u64,
                        activation_acked_at_ms: row.get(11)?,
                        activated_transfer_id: row.get(12)?,
                    },
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    row.map(|(mut account, state)| {
        account.state = CredentialAccountState::parse(&state)
            .ok_or(CredentialError::Denied("unknown credential account state"))?;
        Ok(account)
    })
    .transpose()
}

/// Revocation high-water mark: a tombstone at generation `g` fences every generation `<= g` of
/// that `(account, peer, epoch)`, so a delayed older push can never undo a revoke.
#[derive(Debug, Clone)]
pub struct GrantRow {
    pub kind: String,
    pub sharing_state: String,
    pub owner_env_id: String,
    pub owner_epoch: u64,
    pub grant_generation: u64,
    pub token_generation: u64,
    pub revoked: bool,
    pub lease_expires_at_ms: Option<i64>,
}

pub fn load_grant(
    sql: &rusqlite::Connection,
    account_key: &str,
    peer: &str,
) -> Result<Option<GrantRow>, CredentialError> {
    Ok(sql
        .query_row(
            "SELECT kind, sharing_state, owner_env_id, owner_epoch, grant_generation,
                    token_generation, revoked, lease_expires_at_ms
             FROM credential_grants WHERE account_key = ?1 AND peer_env_id = ?2",
            params![account_key, peer],
            |row| {
                Ok(GrantRow {
                    kind: row.get(0)?,
                    sharing_state: row.get(1)?,
                    owner_env_id: row.get(2)?,
                    owner_epoch: row.get::<_, i64>(3)? as u64,
                    grant_generation: row.get::<_, i64>(4)? as u64,
                    token_generation: row.get::<_, i64>(5)? as u64,
                    revoked: row.get(6)?,
                    lease_expires_at_ms: row.get(7)?,
                })
            },
        )
        .optional()?)
}

pub fn tombstoned(
    sql: &rusqlite::Connection,
    account_key: &str,
    peer: &str,
    owner_epoch: u64,
    grant_generation: u64,
) -> Result<bool, CredentialError> {
    Ok(sql
        .query_row(
            "SELECT 1 FROM credential_revocations
             WHERE account_key = ?1 AND peer_env_id = ?2 AND owner_epoch = ?3
               AND grant_generation >= ?4
             LIMIT 1",
            params![
                account_key,
                peer,
                owner_epoch as i64,
                grant_generation as i64
            ],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Commits the `(owner_epoch, grant_generation)` tombstone and marks the grant revoked.
pub(crate) fn tombstone_grant(
    sql: &rusqlite::Connection,
    account_key: &str,
    peer: &str,
    grant: &GrantRow,
    now: i64,
) -> Result<(), CredentialError> {
    sql.execute(
        "INSERT OR IGNORE INTO credential_revocations
           (account_key, peer_env_id, owner_epoch, grant_generation, revoked_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            account_key,
            peer,
            grant.owner_epoch as i64,
            grant.grant_generation as i64,
            now
        ],
    )?;
    sql.execute(
        "UPDATE credential_grants SET revoked = 1 WHERE account_key = ?1 AND peer_env_id = ?2",
        params![account_key, peer],
    )?;
    sql.execute(
        "UPDATE credential_issuances SET revoked_at_ms = ?3
         WHERE account_key = ?1 AND peer_env_id = ?2 AND revoked_at_ms IS NULL",
        params![account_key, peer, now],
    )?;
    Ok(())
}

fn owned_active_account(
    sql: &rusqlite::Connection,
    account_key: &str,
    self_env: &str,
) -> Result<AccountRow, CredentialError> {
    let account = load_account(sql, account_key)?.ok_or(CredentialError::NotFound)?;
    if account.owner_env_id != self_env {
        return Err(CredentialError::Denied(
            "this host does not own the account",
        ));
    }
    match account.state {
        CredentialAccountState::Active if !account.refresh_in_progress => Ok(account),
        CredentialAccountState::Active
        | CredentialAccountState::AwaitingReauth
        | CredentialAccountState::Disconnected => Err(CredentialError::AuthRequired),
        CredentialAccountState::Draining | CredentialAccountState::Purged => {
            Err(CredentialError::TransferInProgress)
        }
    }
}

pub(crate) fn load_peer_sealing(
    sql: &rusqlite::Connection,
    peer: &str,
) -> Result<Option<[u8; 32]>, CredentialError> {
    let key = sql
        .query_row(
            "SELECT sealing_x25519_pub FROM mesh_peer_pins WHERE env_id = ?1 AND revoked = 0",
            params![peer],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()?;
    Ok(key.and_then(|key| key.try_into().ok()))
}

pub(crate) fn load_peer_ed25519(
    sql: &rusqlite::Connection,
    peer: &str,
) -> Result<Option<[u8; 32]>, CredentialError> {
    let key = sql
        .query_row(
            "SELECT ed25519_pub FROM mesh_peer_pins WHERE env_id = ?1 AND revoked = 0",
            params![peer],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()?;
    Ok(key.and_then(|key| key.try_into().ok()))
}

fn lease_credential_id(account_key: &str, grant: &GrantRow) -> String {
    format!(
        "lease:{account_key}:{}:{}:{}",
        grant.owner_epoch, grant.grant_generation, grant.token_generation
    )
}

const TERMINAL_DISPATCH_STATES: &str = "('completed', 'no_change', 'cancelled', 'failed')";

fn register_live_dispatches(
    sql: &rusqlite::Connection,
    peer: &str,
    credential_id: &str,
    expires_at_ms: i64,
    _now: i64,
) -> Result<(), CredentialError> {
    sql.execute(
        &format!(
            "INSERT OR IGNORE INTO dispatch_credentials (dispatch_id, credential_id, kind, expires_at_ms)
             SELECT dispatch_id, ?2, 'lease', ?3 FROM remote_dispatches
             WHERE peer_env_id = ?1 AND state NOT IN {TERMINAL_DISPATCH_STATES}"
        ),
        params![peer, credential_id, lease_expiry_bound(expires_at_ms)],
    )?;
    Ok(())
}

/// A static (non-expiring) credential is registered as never expiring on its own.
fn lease_expiry_bound(expires_at_ms: i64) -> i64 {
    if expires_at_ms == 0 {
        i64::MAX
    } else {
        expires_at_ms
    }
}

/// B5 · registers a dispatch's credentials inside the `StartRemoteLane` commit: the proxy
/// credential plus every bearer ever issued to `peer_env_id` that is still unexpired upstream
/// (S9, durable before send).
pub fn register_dispatch_credentials(
    tx: &mut Tx,
    dispatch_id: &str,
    peer_env_id: &str,
    proxy: Option<(&str, i64)>,
    now_ms: i64,
) -> Result<(), Rejection> {
    let sql = tx.sql();
    let fail = |_: rusqlite::Error| invalid();
    if let Some((credential_id, expires_at_ms)) = proxy {
        sql.execute(
            "INSERT OR IGNORE INTO dispatch_credentials (dispatch_id, credential_id, kind, expires_at_ms)
             VALUES (?1, ?2, 'proxy', ?3)",
            params![dispatch_id, credential_id, expires_at_ms],
        )
        .map_err(fail)?;
    }
    // Every bearer still valid upstream, including revoked or superseded ones: a local tombstone
    // does not stop a copied token until it expires (08 "honest revocation bound").
    sql.execute(
        "INSERT OR IGNORE INTO dispatch_credentials (dispatch_id, credential_id, kind, expires_at_ms)
         SELECT ?1, 'lease:' || account_key || ':' || owner_epoch || ':' || grant_generation
                    || ':' || token_generation,
                'lease',
                CASE expires_at_ms WHEN 0 THEN 9223372036854775807 ELSE expires_at_ms END
         FROM credential_issuances
         WHERE peer_env_id = ?2 AND (expires_at_ms = 0 OR expires_at_ms > ?3)",
        params![dispatch_id, peer_env_id, now_ms],
    )
    .map_err(fail)?;
    Ok(())
}

/// B5 · a dispatch's credentials that are neither expired nor confirmed revoked.
pub fn outstanding_dispatch_credentials(
    sql: &rusqlite::Connection,
    dispatch_id: &str,
    now_ms: i64,
) -> Result<Vec<String>, rusqlite::Error> {
    let mut stmt = sql.prepare(
        "SELECT credential_id FROM dispatch_credentials
         WHERE dispatch_id = ?1 AND expires_at_ms > ?2
           AND proxy_revoked_at_ms IS NULL AND upstream_revoked_at_ms IS NULL
         ORDER BY credential_id",
    )?;
    stmt.query_map(params![dispatch_id, now_ms], |row| row.get(0))?
        .collect()
}

/// Consumer · S9 `CredentialOwnerChanged`: verified against the pinned old owner, applied only
/// when every field agrees with the proof and the epoch moves strictly forward.
pub async fn apply_owner_changed(
    daemon: &Arc<AkortDaemon>,
    from_env: &str,
    message: v1::CredentialOwnerChanged,
) -> Result<(), CredentialError> {
    let (daemon, from_env) = (daemon.clone(), from_env.to_owned());
    detach(async move { apply_owner_changed_inner(&daemon, &from_env, message).await }).await
}

async fn apply_owner_changed_inner(
    daemon: &Arc<AkortDaemon>,
    from_env: &str,
    message: v1::CredentialOwnerChanged,
) -> Result<(), CredentialError> {
    let store = store(daemon)?;
    let proof = message
        .proof
        .ok_or(CredentialError::BadProof("missing proof"))?;
    if proof.successor_env == daemon.environment_id() {
        return Err(CredentialError::Denied(
            "local succession only goes through ActivateCredentialOwner",
        ));
    }
    if message.account != proof.account
        || message.new_epoch != proof.new_epoch
        || message.new_owner_env != proof.successor_env
    {
        return Err(CredentialError::BadProof(
            "notification disagrees with its proof",
        ));
    }
    let _ = from_env;
    let _guard = store.locks.lock(&proof.account).await;
    let now = now_ms(daemon);
    write(daemon, {
        let proof = proof.clone();
        move |tx| {
            let sql = tx.sql();
            let account = load_account(sql, &proof.account)?.ok_or(CredentialError::NotFound)?;
            if proof.new_epoch <= account.owner_epoch {
                return Err(CredentialError::Stale("owner epoch is not newer"));
            }
            if account.owner_env_id != proof.old_owner_env || account.owner_epoch != proof.old_epoch {
                return Err(CredentialError::BadProof("proof is not from the known owner epoch"));
            }
            let pin = load_peer_ed25519(sql, &proof.old_owner_env)?
                .ok_or(CredentialError::BadProof("old owner is not pinned"))?;
            verify_proof(&proof, &pin)?;
            sql.execute(
                "UPDATE credential_accounts SET owner_env_id = ?2, owner_epoch = ?3, state = 'active',
                   transfer_id = NULL, successor_env_id = NULL, updated_at_ms = ?4
                 WHERE account_key = ?1 AND owner_env_id = ?6 AND owner_epoch = ?5",
                params![
                    proof.account,
                    proof.successor_env,
                    proof.new_epoch as i64,
                    now,
                    proof.old_epoch as i64,
                    proof.old_owner_env
                ],
            )?;
            sql.execute(
                "UPDATE credential_grants SET owner_env_id = ?2, revoked = 1
                 WHERE account_key = ?1 AND owner_epoch <= ?3",
                params![proof.account, proof.successor_env, proof.old_epoch as i64],
            )?;
            Ok(())
        }
    })
    .await?;
    store.forget_consumer_secret(&proof.account).await
}

/// Verifies a `PurgeProof` signature over its canonical encoding (rejects version ≠ 1).
pub(crate) fn verify_proof(
    proof: &v1::PurgeProof,
    old_owner_pub: &[u8; 32],
) -> Result<(), CredentialError> {
    let digest: [u8; 32] = proof
        .tombstone_digest
        .as_slice()
        .try_into()
        .map_err(|_| CredentialError::BadProof("tombstone digest length"))?;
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
    akort_mesh::canon::verify_purge_proof(canonical.as_bytes(), &proof.signature, old_owner_pub)
        .map_err(|_| CredentialError::BadProof("signature does not verify"))?;
    if proof.new_epoch != proof.old_epoch + 1 {
        return Err(CredentialError::BadProof("new_epoch must be old_epoch + 1"));
    }
    Ok(())
}

/// Selects the host credential vault: `keyring` (default), `memory`, or `none` (sharing refused).
pub const VAULT_ENV: &str = "AKORTD_CREDENTIAL_VAULT";

/// Boot install (D9): the lease store with `MeshPeers` and the configured vault. Test builds and
/// in-memory daemons default to `memory` so they never touch the host keyring. A keyring that
/// later fails answers `VaultUnavailable`; nothing falls back to another vault.
pub fn install_at_boot(
    state_dir: &std::path::Path,
    mesh: &super::MeshHost,
    config: &CredentialConfig,
) -> Result<(), DaemonError> {
    let store = match boot_vault(state_dir, config)? {
        BootVault::None => LeaseStore::new(None),
        BootVault::InPoll(vault) => LeaseStore::new(Some(vault)),
        BootVault::Keyring(keyring) => {
            let gate = keyring.gate();
            LeaseStore::with_self_gated_vault(Arc::new(keyring), gate)
        }
    };
    let mut store = store.with_peers(Arc::new(MeshPeers));
    if let Some(endpoint) = &config.token_endpoint {
        store = store.with_token_endpoint(endpoint.clone());
    }
    mesh.install_credentials(Arc::new(store))
}

/// Host credential wiring from `DaemonConfig`; unset fields fall back to `VAULT_ENV` selection.
/// A configured `vault` must complete each operation within one poll (see `LeaseStore::new`).
#[derive(Clone, Default)]
pub struct CredentialConfig {
    pub vault: Option<Arc<dyn SecretVault>>,
    /// The provider token endpoint for brokered refresh; without it, refresh answers `Unavailable`.
    pub token_endpoint: Option<Arc<dyn TokenEndpoint>>,
}

enum BootVault {
    None,
    InPoll(Arc<dyn SecretVault>),
    Keyring(super::vault::KeyringVault),
}

fn boot_vault(
    state_dir: &std::path::Path,
    config: &CredentialConfig,
) -> Result<BootVault, DaemonError> {
    if let Some(vault) = &config.vault {
        return Ok(BootVault::InPoll(vault.clone()));
    }
    let default = if cfg!(any(
        test,
        feature = "mesh-test-hooks",
        feature = "test-support"
    )) || state_dir.as_os_str().is_empty()
    {
        "memory"
    } else {
        "keyring"
    };
    let configured = std::env::var(VAULT_ENV).ok();
    Ok(match configured.as_deref().unwrap_or(default) {
        // Only the Secret Service backend is compiled in; elsewhere keyring would be its mock
        // store, so sharing is refused (`VaultUnavailable`) instead.
        "keyring" if cfg!(target_os = "linux") => {
            BootVault::Keyring(super::vault::KeyringVault::new(keyring_service(state_dir)))
        }
        "keyring" => BootVault::None,
        "memory" => BootVault::InPoll(Arc::new(super::vault::MemoryVault::new())),
        "none" => BootVault::None,
        other => {
            return Err(DaemonError::Invalid(format!(
                "{VAULT_ENV}={other}: expected keyring, memory or none"
            )));
        }
    })
}

/// One keyring namespace per state dir, so two daemons on a host never share entries.
fn keyring_service(state_dir: &std::path::Path) -> String {
    let path = state_dir
        .canonicalize()
        .unwrap_or_else(|_| state_dir.to_path_buf());
    let digest = akort_mesh::canon::sha256(path.as_os_str().as_encoded_bytes());
    format!("akortd/{}", hex::encode(&digest[..8]))
}

/// Production `CredentialPeers`: every outbound call rides the shared `peer_router` session.
/// A failed send leaves the registered `dispatch_credentials` row live until it expires (S9).
#[derive(Debug, Default)]
pub struct MeshPeers;

fn peer_status(daemon: &Arc<AkortDaemon>, env_id: &str, status: tonic::Status) -> DaemonError {
    if status.code() == tonic::Code::Unavailable {
        daemon.mesh().peer_router().invalidate(env_id);
    }
    DaemonError::Invalid(format!("peer {env_id}: {status}"))
}

macro_rules! mesh_peer_call {
    ($daemon:ident, $env:ident, $method:ident, $request:ident) => {
        Box::pin(async move {
            let mut client = super::peer_router::peer_client($daemon, $env)
                .await
                .map_err(|status| peer_status($daemon, $env, status))?;
            client
                .$method($request)
                .await
                .map(tonic::Response::into_inner)
                .map_err(|status| peer_status($daemon, $env, status))
        })
    };
}

impl CredentialPeers for MeshPeers {
    fn push_lease<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        peer: &'a str,
        request: v1::PushCredentialLeaseRequest,
    ) -> Io<'a, Result<v1::Receipt, DaemonError>> {
        mesh_peer_call!(daemon, peer, push_credential_lease, request)
    }

    fn revoke_lease<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        peer: &'a str,
        request: v1::RevokeTokenLeaseRequest,
    ) -> Io<'a, Result<v1::Receipt, DaemonError>> {
        mesh_peer_call!(daemon, peer, revoke_token_lease, request)
    }

    fn request_access_token<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        owner: &'a str,
        request: v1::RequestAccessTokenRequest,
    ) -> Io<'a, Result<v1::RequestAccessTokenResponse, DaemonError>> {
        mesh_peer_call!(daemon, owner, request_access_token, request)
    }

    fn activate_owner<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        successor: &'a str,
        request: v1::ActivateCredentialOwnerRequest,
    ) -> Io<'a, Result<v1::Receipt, DaemonError>> {
        Box::pin(async move {
            let mut client = super::peer_router::peer_client(daemon, successor)
                .await
                .map_err(|status| peer_status(daemon, successor, status))?;
            match client.activate_credential_owner(request).await {
                Ok(response) => Ok(response.into_inner()),
                // The successor already applied this exact transfer: that is the ack.
                Err(status) if status.code() == tonic::Code::AlreadyExists => {
                    Ok(v1::Receipt::default())
                }
                Err(status) => Err(peer_status(daemon, successor, status)),
            }
        })
    }

    /// Signed `PeerEnvelope` via `DeliverPeerMessage`; the id is deterministic so retries dedupe.
    fn owner_changed<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        peer: &'a str,
        message: v1::CredentialOwnerChanged,
    ) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async move {
            let message_id = format!("owner_changed:{}:{}", message.account, message.new_epoch);
            let payload = v1::PeerPayload {
                kind: Some(v1::peer_payload::Kind::OwnerChanged(message)),
            };
            super::peer_router::send_peer_message(daemon, peer, &message_id, payload)
                .await
                .map(|_| ())
                .map_err(|status| peer_status(daemon, peer, status))
        })
    }
}

/// Hands brokered tokens to consumers; backed solely by `LeaseStore::checkout`.
pub struct LeaseTokenSource {
    daemon: Weak<AkortDaemon>,
}

impl LeaseTokenSource {
    pub fn new(daemon: &Arc<AkortDaemon>) -> Self {
        Self {
            daemon: Arc::downgrade(daemon),
        }
    }
}

impl BrokeredTokenSource for LeaseTokenSource {
    fn access_token<'a>(
        &'a self,
        account_key: &'a str,
        purpose: &'a str,
    ) -> Io<'a, Result<Zeroizing<Vec<u8>>, DaemonError>> {
        Box::pin(async move {
            let daemon = self.daemon.upgrade().ok_or(DaemonError::WriterStopped)?;
            let store = store(&daemon).map_err(to_daemon_error)?;
            let guard = store
                .checkout(&daemon, account_key, purpose)
                .await
                .map_err(to_daemon_error)?;
            Ok(Zeroizing::new(guard.token().to_vec()))
        })
    }
}

fn to_daemon_error(error: CredentialError) -> DaemonError {
    match error {
        CredentialError::Daemon(error) => error,
        CredentialError::NoVault => DaemonError::VaultUnavailable("no secret vault".into()),
        other => DaemonError::Invalid(other.to_string()),
    }
}

/// Runs a locked credential operation to completion even if the caller's future is dropped.
pub(crate) async fn detach<T: Send + 'static>(
    operation: impl std::future::Future<Output = Result<T, CredentialError>> + Send + 'static,
) -> Result<T, CredentialError> {
    tokio::spawn(operation)
        .await
        .map_err(|join| CredentialError::Unavailable(format!("credential task failed: {join}")))?
}

pub(crate) fn store(daemon: &Arc<AkortDaemon>) -> Result<Arc<LeaseStore>, CredentialError> {
    daemon.mesh().credentials().ok_or(CredentialError::NoVault)
}

pub(crate) fn now_ms(daemon: &Arc<AkortDaemon>) -> i64 {
    daemon.mesh().clock().now_ms()
}

fn expiry_timestamp(expires_at_ms: i64) -> Option<prost_types::Timestamp> {
    (expires_at_ms != 0).then(|| prost_types::Timestamp {
        seconds: expires_at_ms.div_euclid(1000),
        nanos: (expires_at_ms.rem_euclid(1000) * 1_000_000) as i32,
    })
}

fn expiry_ms(ts: Option<&prost_types::Timestamp>) -> Result<i64, CredentialError> {
    match ts {
        None => Ok(0),
        Some(ts) => akort_mesh::canon::timestamp_ms(ts)
            .map(|ms| ms as i64)
            .map_err(|_| CredentialError::Stale("invalid lease expiry")),
    }
}

/// Runs `body` in the writer; a typed refusal rolls the whole transaction back.
pub(crate) async fn write<T: Send + 'static>(
    daemon: &Arc<AkortDaemon>,
    body: impl FnOnce(&mut Tx) -> Result<T, CredentialError> + Send + 'static,
) -> Result<T, CredentialError> {
    let refusal = Arc::new(Mutex::new(None));
    let slot = refusal.clone();
    let outcome = daemon
        .host(move |tx| {
            body(tx).map_err(|error| {
                *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(error);
                invalid()
            })
        })
        .await?;
    match outcome {
        Ok(value) => Ok(value),
        Err(rejection) => Err(refusal
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .unwrap_or(CredentialError::Rejected(rejection))),
    }
}

/// A read through the writer (credential rows are tiny and the account lock already serializes).
pub(crate) async fn read<T: Send + 'static>(
    daemon: &Arc<AkortDaemon>,
    body: impl FnOnce(&rusqlite::Connection) -> Result<T, CredentialError> + Send + 'static,
) -> Result<T, CredentialError> {
    write(daemon, move |tx| body(tx.sql())).await
}

impl From<rusqlite::Error> for CredentialError {
    fn from(error: rusqlite::Error) -> Self {
        CredentialError::Daemon(DaemonError::Sqlite(error))
    }
}

fn receipt(meta: Option<&v1::CommandMeta>) -> v1::Receipt {
    v1::Receipt {
        client_request_id: meta
            .map(|m| m.client_request_id.clone())
            .unwrap_or_default(),
        target: meta.and_then(|m| m.target.clone()),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        ..Default::default()
    }
}

fn caller_peer(ctx: &ConnCtx) -> Option<&str> {
    ctx.mesh_peer.as_ref().map(|peer| peer.env_id.as_str())
}

pub async fn push_credential_lease(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    request: v1::PushCredentialLeaseRequest,
) -> Result<v1::Receipt, CredentialError> {
    let peer = caller_peer(ctx).ok_or(CredentialError::Denied("leases arrive from mesh peers"))?;
    store(daemon)?.install(daemon, peer, &request).await?;
    Ok(receipt(request.meta.as_ref()))
}

pub async fn request_access_token(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    request: v1::RequestAccessTokenRequest,
) -> Result<v1::RequestAccessTokenResponse, CredentialError> {
    let peer = caller_peer(ctx).ok_or(CredentialError::Denied("only mesh peers request leases"))?;
    let push = store(daemon)?
        .answer_access_request(daemon, peer, &request)
        .await?;
    Ok(v1::RequestAccessTokenResponse {
        token_generation: push.token_generation,
        expires_at: push.expires_at,
        envelope: push.envelope,
        issue: None,
    })
}

pub async fn revoke_token_lease(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    request: v1::RevokeTokenLeaseRequest,
) -> Result<v1::Receipt, CredentialError> {
    let store = store(daemon)?;
    match caller_peer(ctx) {
        Some(peer) => store.accept_revoke(daemon, peer, &request).await?,
        None => {
            store
                .unshare(
                    daemon,
                    &request.account_key,
                    &request.peer_env_id,
                    request.reason.clone(),
                )
                .await?
        }
    }
    Ok(receipt(request.meta.as_ref()))
}

/// Owner-local: on the account owner this shares to (or unshares from) `peer_env_id`; on a
/// consumer it records consent to receive leases from `peer_env_id`, the owner.
pub async fn set_credential_share(
    daemon: &Arc<AkortDaemon>,
    _ctx: &ConnCtx,
    request: v1::SetCredentialShareRequest,
) -> Result<v1::Receipt, CredentialError> {
    let store = store(daemon)?;
    let kind = request
        .kind
        .and_then(|raw| v1::CredentialGrantKind::try_from(raw).ok())
        .ok_or(CredentialError::Denied("kind is required"))?;
    let owned = read(daemon, {
        let (account_key, self_env) = (
            request.account_key.clone(),
            daemon.environment_id().to_owned(),
        );
        move |sql| Ok(load_account(sql, &account_key)?.is_some_and(|a| a.owner_env_id == self_env))
    })
    .await?;
    match (owned, request.enabled) {
        (true, true) => {
            store
                .share(daemon, &request.account_key, &request.peer_env_id, kind)
                .await?;
        }
        (true, false) => {
            store
                .unshare(daemon, &request.account_key, &request.peer_env_id, None)
                .await?
        }
        (false, true) => {
            store
                .accept_share(daemon, &request.account_key, &request.peer_env_id, kind)
                .await?
        }
        (false, false) => {
            store
                .withdraw_consent(daemon, &request.account_key, &request.peer_env_id)
                .await?
        }
    }
    Ok(receipt(request.meta.as_ref()))
}

/// Metadata only: never token bytes.
pub async fn list_credential_grants(
    daemon: &Arc<AkortDaemon>,
    _ctx: &ConnCtx,
    request: v1::ListCredentialGrantsRequest,
) -> Result<v1::ListCredentialGrantsResponse, CredentialError> {
    let env = daemon.environment_id().to_owned();
    let rows = read(daemon, move |sql| {
        let mut stmt = sql.prepare(
            "SELECT account_key, peer_env_id, kind, sharing_state, owner_env_id, owner_epoch,
                    grant_generation, token_generation, revoked, lease_expires_at_ms
             FROM credential_grants
             WHERE (?1 IS NULL OR account_key = ?1) AND (?2 IS NULL OR peer_env_id = ?2)
             ORDER BY account_key, peer_env_id",
        )?;
        let rows = stmt
            .query_map(params![request.account_key, request.peer_env_id], |row| {
                let account_key: String = row.get(0)?;
                let peer_env_id: String = row.get(1)?;
                let kind = match row.get::<_, String>(2)?.as_str() {
                    "static" => v1::CredentialGrantKind::Static,
                    _ => v1::CredentialGrantKind::OauthLease,
                };
                let sharing = match row.get::<_, String>(3)?.as_str() {
                    "draining" => v1::CredentialSharingState::Draining,
                    "purged" => v1::CredentialSharingState::Purged,
                    _ => v1::CredentialSharingState::Active,
                };
                let expires: Option<i64> = row.get(9)?;
                Ok(v1::CredentialGrant {
                    r#ref: Some(v1::Ref {
                        kind: "credential_grant".into(),
                        id: format!("{account_key}/{peer_env_id}"),
                        revision: 0,
                        environment_id: env.clone(),
                    }),
                    account_key,
                    peer_env_id,
                    kind: Some(kind as i32),
                    sharing_state: Some(sharing as i32),
                    owner_env_id: row.get(4)?,
                    owner_epoch: row.get::<_, i64>(5)? as u64,
                    grant_generation: row.get::<_, i64>(6)? as u64,
                    token_generation: row.get::<_, i64>(7)? as u64,
                    revoked: row.get(8)?,
                    expires_at: expires.and_then(expiry_timestamp),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    })
    .await?;
    Ok(v1::ListCredentialGrantsResponse {
        rows,
        page: None,
        at: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Activation fails while the successor is offline, then succeeds once it reconnects.
    #[derive(Default)]
    struct ReconnectingSuccessor {
        activations: std::sync::atomic::AtomicUsize,
        redelivered: tokio::sync::Notify,
    }

    fn offline<T>() -> Io<'static, Result<T, DaemonError>>
    where
        T: Send + 'static,
    {
        Box::pin(async { Err(DaemonError::Invalid("peer offline".into())) })
    }

    impl CredentialPeers for ReconnectingSuccessor {
        fn push_lease<'a>(
            &'a self,
            _daemon: &'a Arc<AkortDaemon>,
            _peer: &'a str,
            _request: v1::PushCredentialLeaseRequest,
        ) -> Io<'a, Result<v1::Receipt, DaemonError>> {
            offline()
        }

        fn revoke_lease<'a>(
            &'a self,
            _daemon: &'a Arc<AkortDaemon>,
            _peer: &'a str,
            _request: v1::RevokeTokenLeaseRequest,
        ) -> Io<'a, Result<v1::Receipt, DaemonError>> {
            offline()
        }

        fn request_access_token<'a>(
            &'a self,
            _daemon: &'a Arc<AkortDaemon>,
            _owner: &'a str,
            _request: v1::RequestAccessTokenRequest,
        ) -> Io<'a, Result<v1::RequestAccessTokenResponse, DaemonError>> {
            offline()
        }

        fn activate_owner<'a>(
            &'a self,
            _daemon: &'a Arc<AkortDaemon>,
            _successor: &'a str,
            _request: v1::ActivateCredentialOwnerRequest,
        ) -> Io<'a, Result<v1::Receipt, DaemonError>> {
            Box::pin(async move {
                let call = self
                    .activations
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if call == 0 {
                    return Err(DaemonError::Invalid("peer offline".into()));
                }
                self.redelivered.notify_one();
                Ok(v1::Receipt::default())
            })
        }

        fn owner_changed<'a>(
            &'a self,
            _daemon: &'a Arc<AkortDaemon>,
            _peer: &'a str,
            _message: v1::CredentialOwnerChanged,
        ) -> Io<'a, Result<(), DaemonError>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn reconnect_hook_redelivers_the_successors_pending_proof() {
        let dir = std::env::temp_dir().join(format!("akort-cred-hook-{}", uuid::Uuid::now_v7()));
        let daemon = AkortDaemon::open(
            crate::daemon::DaemonConfig::new(&dir).with_environment("env-a", "env-a"),
        )
        .expect("open");
        let successor = super::super::PeerPin {
            env_id: "env-b".into(),
            ed25519_pub: [1; 32],
            noise_x25519_pub: [2; 32],
            sealing_x25519_pub: [3; 32],
            revoked: false,
        };
        daemon
            .host(move |tx| super::super::pin_peer(tx, &successor, 0))
            .await
            .expect("writer")
            .expect("pin");
        let peers = Arc::new(ReconnectingSuccessor::default());
        daemon.mesh().replace_credentials(Arc::new(
            LeaseStore::new(Some(Arc::new(super::super::vault::MemoryVault::new())))
                .with_peers(peers.clone()),
        ));
        refresh::authorize_account(
            &daemon,
            "opencode:acct",
            v1::CredentialGrantKind::OauthLease,
            super::super::TokenGrant {
                access_token: Zeroizing::new(b"at".to_vec()),
                refresh_token: Some(Zeroizing::new(b"rt".to_vec())),
                expires_at_ms: i64::MAX,
            },
        )
        .await
        .expect("enroll");
        let outcome = refresh::transfer(&daemon, "opencode:acct", "env-b", 1)
            .await
            .expect("transfer");
        assert!(!outcome.activated, "successor offline: still transferring");

        register_reconnect_hook(&daemon);
        daemon.mesh().peer_router().peer_connected(&ConnCtx {
            locality: super::super::Locality::Remote,
            transport: super::super::Transport::MeshNoise,
            binding: super::super::ChannelBinding::Noise([0; 32]),
            mesh_peer: Some(super::super::MeshPeer {
                env_id: "env-b".into(),
                noise_static: [2; 32],
            }),
            device_static: None,
        });
        peers.redelivered.notified().await;
        assert_eq!(
            peers.activations.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the reconnect, not a sweep tick, redelivered the stored proof"
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn d8_allowlist_refuses_opaque_clis() {
        assert!(class2_eligible("opencode:pool-a"));
        assert!(class2_eligible("akort-http:anthropic"));
        for opaque in ["claude:me", "codex:me", "antigravity:me", "nocolon", ""] {
            assert!(!class2_eligible(opaque), "{opaque}");
        }
    }

    #[test]
    fn lease_header_binds_every_fence_field() {
        let base = LeaseFence {
            class: "oauth_lease",
            account_key: "opencode:a",
            recipient: "peer",
            sender: "owner",
            owner_epoch: 1,
            grant_generation: 2,
            token_generation: 3,
            expires_at_ms: 4,
        };
        let header = base.header();
        assert_ne!(
            LeaseFence {
                class: "static",
                ..base
            }
            .header(),
            header
        );
        let variants = [
            LeaseFence {
                owner_epoch: 9,
                ..base
            },
            LeaseFence {
                grant_generation: 9,
                ..base
            },
            LeaseFence {
                token_generation: 9,
                ..base
            },
            LeaseFence {
                expires_at_ms: 9,
                ..base
            },
            LeaseFence {
                recipient: "other",
                ..base
            },
            LeaseFence {
                account_key: "opencode:ab",
                recipient: "eer",
                ..base
            },
        ];
        for variant in variants {
            assert_ne!(variant.header(), header);
        }
    }

    #[test]
    fn expiry_roundtrip() {
        assert_eq!(expiry_ms(expiry_timestamp(0).as_ref()).unwrap(), 0);
        assert_eq!(
            expiry_ms(expiry_timestamp(1_700_000_000_123).as_ref()).unwrap(),
            1_700_000_000_123
        );
    }
}
