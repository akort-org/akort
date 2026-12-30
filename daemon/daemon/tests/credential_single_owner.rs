//! Gate C4 · `credential_single_owner` (plan 3D-1 §S9, §(d)): single-owner refresh, fenced
//! leases, crash-safe refresh and the durable purge-proof transfer, driven through the real
//! `PeerMeshService` handlers with a pinned-peer `ConnCtx`.
#![cfg(feature = "mesh-test-hooks")]

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use akort_daemon_kernel::Io;
use akort_daemon_kernel::error::DaemonError;
use akort_daemon_kernel::mesh::clock::FakeBootClock;
use akort_daemon_kernel::mesh::credential_row::CredentialError;
use akort_daemon_kernel::mesh::failpoint::Point;
use akort_daemon_kernel::mesh::{
    ChannelBinding, ConnCtx, Locality, MeshPeer, PeerPin, SecretVault, TokenGrant, Transport,
    pin_peer,
};
use akort_daemon_lanes::mesh::vault::VaultGate;
use akort_daemon_mesh::credentials::{
    self, CredentialConfig, CredentialHost, CredentialPeers, HostKeySource, LeaseStore,
};
use akort_daemon_mesh::{DaemonCore, refresh};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::server::AkortService;
use akort_proto::v1;
use akort_rpc::v1::peer_mesh_service_server::PeerMeshService;
use common::mesh::{FakeTokenEndpoint, MemoryVault};
use common::{TestDir, clock, owner_request};
use ed25519_dalek::SigningKey;
use parking_lot::Mutex;
use tonic::{Code, Request, Status};
use zeroize::Zeroizing;

const START_MS: i64 = 1_800_000_000_000;
const HOUR_MS: i64 = 3_600_000;
const ACCOUNT: &str = "opencode:team";

fn seed(label: &str, env: &str) -> [u8; 32] {
    akort_mesh::canon::sha256(format!("{label}/{env}").as_bytes())
}

fn signing(env: &str) -> SigningKey {
    SigningKey::from_bytes(&seed("ed25519", env))
}

fn noise_pub(env: &str) -> [u8; 32] {
    seed("noise", env)
}

fn sealing_secret(env: &str) -> Zeroizing<[u8; 32]> {
    Zeroizing::new(seed("sealing", env))
}

struct StaticHost(String);

impl HostKeySource for StaticHost {
    fn credential_host(&self) -> Option<CredentialHost> {
        Some(CredentialHost {
            env_id: self.0.clone(),
            signing: signing(&self.0),
            sealing: sealing_secret(&self.0),
        })
    }
}

/// Live daemons by env id; peers deliver through each other's real RPC handlers.
#[derive(Default)]
struct Net {
    nodes: Mutex<HashMap<String, Arc<AkortDaemon>>>,
}

impl Net {
    fn daemon(&self, env: &str) -> Result<Arc<AkortDaemon>, DaemonError> {
        self.nodes
            .lock()
            .get(env)
            .cloned()
            .ok_or_else(|| DaemonError::Invalid(format!("{env} unreachable")))
    }
}

fn peer_ctx(from: &str) -> ConnCtx {
    ConnCtx {
        locality: Locality::Remote,
        transport: Transport::MeshNoise,
        binding: ChannelBinding::Noise([7; 32]),
        mesh_peer: Some(MeshPeer {
            env_id: from.to_owned(),
            noise_static: noise_pub(from),
        }),
        device_static: None,
    }
}

fn from_peer<T>(from: &str, value: T) -> Request<T> {
    let mut request = Request::new(value);
    request.extensions_mut().insert(peer_ctx(from));
    request
}

fn rpc_error(status: Status) -> DaemonError {
    DaemonError::Invalid(format!("{:?}: {}", status.code(), status.message()))
}

struct DirectPeers {
    from: String,
    net: Arc<Net>,
}

impl CredentialPeers for DirectPeers {
    fn push_lease<'a>(
        &'a self,
        _daemon: &'a Arc<DaemonCore>,
        peer: &'a str,
        request: v1::PushCredentialLeaseRequest,
    ) -> Io<'a, Result<v1::Receipt, DaemonError>> {
        Box::pin(async move {
            let service = AkortService::new(self.net.daemon(peer)?);
            service
                .push_credential_lease(from_peer(&self.from, request))
                .await
                .map(tonic::Response::into_inner)
                .map_err(rpc_error)
        })
    }

    fn revoke_lease<'a>(
        &'a self,
        _daemon: &'a Arc<DaemonCore>,
        peer: &'a str,
        request: v1::RevokeTokenLeaseRequest,
    ) -> Io<'a, Result<v1::Receipt, DaemonError>> {
        Box::pin(async move {
            let service = AkortService::new(self.net.daemon(peer)?);
            service
                .revoke_token_lease(from_peer(&self.from, request))
                .await
                .map(tonic::Response::into_inner)
                .map_err(rpc_error)
        })
    }

    fn request_access_token<'a>(
        &'a self,
        _daemon: &'a Arc<DaemonCore>,
        owner: &'a str,
        request: v1::RequestAccessTokenRequest,
    ) -> Io<'a, Result<v1::RequestAccessTokenResponse, DaemonError>> {
        Box::pin(async move {
            let service = AkortService::new(self.net.daemon(owner)?);
            service
                .request_access_token(from_peer(&self.from, request))
                .await
                .map(tonic::Response::into_inner)
                .map_err(rpc_error)
        })
    }

    fn activate_owner<'a>(
        &'a self,
        _daemon: &'a Arc<DaemonCore>,
        successor: &'a str,
        request: v1::ActivateCredentialOwnerRequest,
    ) -> Io<'a, Result<v1::Receipt, DaemonError>> {
        Box::pin(async move {
            let service = AkortService::new(self.net.daemon(successor)?);
            match service
                .activate_credential_owner(from_peer(&self.from, request))
                .await
            {
                Ok(response) => Ok(response.into_inner()),
                Err(status) if status.code() == Code::AlreadyExists => Ok(v1::Receipt::default()),
                Err(status) => Err(rpc_error(status)),
            }
        })
    }

    fn owner_changed<'a>(
        &'a self,
        _daemon: &'a Arc<DaemonCore>,
        peer: &'a str,
        message: v1::CredentialOwnerChanged,
    ) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async move {
            credentials::apply_owner_changed(self.net.daemon(peer)?.core(), &self.from, message)
                .await
                .map_err(|error| DaemonError::Invalid(error.to_string()))
        })
    }
}

struct Node {
    env: String,
    dir: TestDir,
    boot: Arc<FakeBootClock>,
    daemon: Arc<AkortDaemon>,
    vault: Arc<MemoryVault>,
    endpoint: Arc<FakeTokenEndpoint>,
}

impl Node {
    fn open(env: &str, net: &Arc<Net>) -> Self {
        let dir = TestDir::new(&format!("cred-{env}"));
        let boot = Arc::new(FakeBootClock::new(START_MS));
        let vault = MemoryVault::new();
        let endpoint = FakeTokenEndpoint::new();
        let daemon = open_daemon(&dir, env, &boot, &vault, &endpoint);
        let node = Self {
            env: env.to_owned(),
            dir,
            boot,
            daemon,
            vault,
            endpoint,
        };
        node.install(net);
        node
    }

    fn install(&self, net: &Arc<Net>) {
        let vault: Arc<dyn SecretVault> = self.vault.clone();
        let store = LeaseStore::new(Some(vault))
            .with_host_keys(Arc::new(StaticHost(self.env.clone())))
            .with_token_endpoint(self.endpoint.clone())
            .with_peers(Arc::new(DirectPeers {
                from: self.env.clone(),
                net: net.clone(),
            }));
        self.daemon.mesh().replace_credentials(Arc::new(store));
        net.nodes
            .lock()
            .insert(self.env.clone(), self.daemon.clone());
    }

    /// Crash: drop the daemon and reopen its state dir; the vault survives like a keyring.
    fn restart(&mut self, net: &Arc<Net>, endpoint: Arc<FakeTokenEndpoint>) {
        self.reopen(net, endpoint);
        self.install(net);
    }

    /// Crash and reopen through `open()` only: the boot-installed store serves, with the
    /// configured vault and token endpoint.
    fn reopen(&mut self, net: &Arc<Net>, endpoint: Arc<FakeTokenEndpoint>) {
        net.nodes.lock().remove(&self.env);
        self.daemon.shutdown();
        self.endpoint = endpoint;
        self.daemon = open_daemon(
            &self.dir,
            &self.env,
            &self.boot,
            &self.vault,
            &self.endpoint,
        );
    }

    fn store(&self) -> Arc<LeaseStore> {
        self.daemon.mesh().credentials().expect("store")
    }

    async fn pin(&self, other: &str) {
        let pin = PeerPin {
            env_id: other.to_owned(),
            ed25519_pub: signing(other).verifying_key().to_bytes(),
            noise_x25519_pub: noise_pub(other),
            sealing_x25519_pub: akort_mesh::sealed::sealing_public(&sealing_secret(other)),
            revoked: false,
        };
        self.daemon
            .host(move |tx| pin_peer(tx, &pin, 0))
            .await
            .expect("writer")
            .expect("pin peer");
    }

    async fn checkout(&self) -> Result<Vec<u8>, CredentialError> {
        self.store()
            .checkout(&self.daemon, ACCOUNT, "inference")
            .await
            .map(|guard| guard.token().to_vec())
    }

    async fn sql_i64(&self, query: &'static str) -> i64 {
        self.daemon
            .host(move |tx| {
                Ok(tx
                    .sql()
                    .query_row(query, [], |row| row.get::<_, i64>(0))
                    .expect(query))
            })
            .await
            .expect("writer")
            .expect("query")
    }

    async fn account_state(&self) -> String {
        self.daemon
            .host(|tx| {
                Ok(tx
                    .sql()
                    .query_row(
                        "SELECT state FROM credential_accounts WHERE account_key = ?1",
                        [ACCOUNT],
                        |row| row.get::<_, String>(0),
                    )
                    .expect("account row"))
            })
            .await
            .expect("writer")
            .expect("query")
    }

    async fn set_share(
        &self,
        account: &str,
        peer: &str,
        kind: v1::CredentialGrantKind,
        enabled: bool,
    ) -> Result<v1::Receipt, Status> {
        let request = v1::SetCredentialShareRequest {
            meta: None,
            account_key: account.to_owned(),
            peer_env_id: peer.to_owned(),
            kind: Some(kind as i32),
            enabled,
            envelope: None,
        };
        AkortService::new(self.daemon.clone())
            .set_credential_share(owner_request(&self.daemon, request))
            .await
            .map(tonic::Response::into_inner)
    }
}

fn open_daemon(
    dir: &TestDir,
    env: &str,
    boot: &Arc<FakeBootClock>,
    vault: &Arc<MemoryVault>,
    endpoint: &Arc<FakeTokenEndpoint>,
) -> Arc<AkortDaemon> {
    let vault: Arc<dyn SecretVault> = vault.clone();
    akort_daemon_runtime::daemon::test_support::template::open(
        DaemonConfig::new(dir.path())
            .with_environment(env, env)
            .with_clock(clock())
            .with_mesh_clock(boot.clone())
            .with_credentials(CredentialConfig {
                vault: Some(vault),
                token_endpoint: Some(endpoint.clone()),
            }),
    )
    .expect("open daemon")
}

async fn transfer_proof(
    daemon: &Arc<AkortDaemon>,
    account: &str,
    successor: &str,
    epoch: u64,
) -> Result<v1::PurgeProof, CredentialError> {
    refresh::transfer(daemon, account, successor, epoch)
        .await
        .map(|outcome| outcome.proof)
}

fn grant(access: &str, refresh: Option<&str>) -> TokenGrant {
    TokenGrant {
        access_token: Zeroizing::new(access.as_bytes().to_vec()),
        refresh_token: refresh.map(|token| Zeroizing::new(token.as_bytes().to_vec())),
        expires_at_ms: START_MS + HOUR_MS,
    }
}

async fn link(nodes: &[&Node]) {
    for a in nodes {
        for b in nodes {
            if a.env != b.env {
                a.pin(&b.env).await;
            }
        }
    }
}

/// A owns `ACCOUNT` (brokered) and has shared it with B, which holds a live lease.
async fn shared_pair() -> (Arc<Net>, Node, Node) {
    let net = Arc::new(Net::default());
    let a = Node::open("cred-a", &net);
    let b = Node::open("cred-b", &net);
    link(&[&a, &b]).await;
    refresh::authorize_account(
        &a.daemon,
        ACCOUNT,
        v1::CredentialGrantKind::OauthLease,
        grant("at-1", Some("rt-1")),
    )
    .await
    .expect("enroll owner");
    b.set_share(ACCOUNT, &a.env, v1::CredentialGrantKind::OauthLease, true)
        .await
        .expect("consumer opt-in");
    a.set_share(ACCOUNT, &b.env, v1::CredentialGrantKind::OauthLease, true)
        .await
        .expect("owner share");
    assert_eq!(b.checkout().await.expect("lease"), b"at-1");
    (net, a, b)
}

#[tokio::test]
async fn opaque_cli_is_refused_and_brokered_is_allowed() {
    let (_net, a, b) = shared_pair().await;
    refresh::authorize_account(
        &a.daemon,
        "claude:me",
        v1::CredentialGrantKind::OauthLease,
        grant("cli", Some("cli-rt")),
    )
    .await
    .expect("enroll opaque account locally");
    let refused = a
        .set_share(
            "claude:me",
            &b.env,
            v1::CredentialGrantKind::OauthLease,
            true,
        )
        .await
        .expect_err("opaque CLI must not share refresh");
    assert_eq!(refused.code(), Code::PermissionDenied, "{refused:?}");
    assert_eq!(
        a.sql_i64("SELECT COUNT(*) FROM credential_grants WHERE account_key = 'claude:me'")
            .await,
        0
    );
    let consumer_refused = b
        .set_share(
            "codex:me",
            &a.env,
            v1::CredentialGrantKind::OauthLease,
            true,
        )
        .await
        .expect_err("consumer refuses opaque CLI too");
    assert_eq!(consumer_refused.code(), Code::PermissionDenied);
    assert_eq!(b.checkout().await.expect("brokered lease"), b"at-1");
}

#[tokio::test]
async fn stale_generations_and_tombstones_are_rejected() {
    let (_net, a, b) = shared_pair().await;
    let first = a
        .store()
        .share(
            &a.daemon,
            ACCOUNT,
            &b.env,
            v1::CredentialGrantKind::OauthLease,
        )
        .await
        .expect("re-share bumps grant_generation");
    let second = a
        .store()
        .share(
            &a.daemon,
            ACCOUNT,
            &b.env,
            v1::CredentialGrantKind::OauthLease,
        )
        .await
        .expect("re-share again");
    assert!(second.grant_generation > first.grant_generation);
    let service = AkortService::new(b.daemon.clone());

    let replay = service
        .push_credential_lease(from_peer(&a.env, first.clone()))
        .await
        .expect_err("older grant_generation is stale");
    assert_eq!(replay.code(), Code::FailedPrecondition, "{replay:?}");
    let duplicate = service
        .push_credential_lease(from_peer(&a.env, second.clone()))
        .await
        .expect_err("same token_generation is not newer");
    assert_eq!(duplicate.code(), Code::FailedPrecondition);
    assert_eq!(b.checkout().await.expect("current lease"), b"at-1");

    // A durable tombstone the RAM lease never observed still fences checkout.
    let generation = second.grant_generation as i64;
    b.daemon
        .host(move |tx| {
            tx.sql()
                .execute(
                    "INSERT INTO credential_revocations VALUES (?1, 'cred-b', 1, ?2, 0)",
                    rusqlite::params![ACCOUNT, generation],
                )
                .expect("tombstone");
            Ok(())
        })
        .await
        .expect("writer")
        .expect("insert");
    assert!(matches!(
        b.checkout().await,
        Err(CredentialError::Tombstoned)
    ));

    a.set_share(ACCOUNT, &b.env, v1::CredentialGrantKind::OauthLease, false)
        .await
        .expect("unshare");
    assert_eq!(
        a.sql_i64("SELECT COUNT(*) FROM credential_revocations WHERE peer_env_id = 'cred-b'")
            .await,
        1
    );
    let after_revoke = service
        .push_credential_lease(from_peer(&a.env, second))
        .await
        .expect_err("tombstoned generation is rejected");
    assert_eq!(after_revoke.code(), Code::FailedPrecondition);
    assert!(b.checkout().await.is_err(), "no token bytes after revoke");
}

#[tokio::test]
async fn five_concurrent_401s_cause_one_refresh() {
    let (_net, a, b) = shared_pair().await;
    a.endpoint
        .grant("at-2", Some("rt-2"), START_MS + 2 * HOUR_MS);
    let failed = b
        .store()
        .checkout(&b.daemon, ACCOUNT, "inference")
        .await
        .expect("lease")
        .token_generation();
    let store = b.store();
    let tasks: Vec<_> = (0..5)
        .map(|_| {
            let (store, daemon) = (store.clone(), b.daemon.clone());
            tokio::spawn(async move { store.report_unauthorized(&daemon, ACCOUNT, failed).await })
        })
        .collect();
    for task in tasks {
        task.await.expect("join").expect("401 handled");
    }
    assert_eq!(a.endpoint.calls().len(), 1, "exactly one upstream refresh");
    assert_eq!(b.checkout().await.expect("fresh lease"), b"at-2");
    let issued = a
        .sql_i64("SELECT token_generation FROM credential_grants WHERE peer_env_id = 'cred-b'")
        .await as u64;
    assert!(issued > failed, "issuance advanced under the lock");
}

#[tokio::test]
async fn crash_after_provider_rotation_ends_in_auth_required_without_loop() {
    let net = Arc::new(Net::default());
    let mut a = Node::open("cred-a", &net);
    refresh::authorize_account(
        &a.daemon,
        ACCOUNT,
        v1::CredentialGrantKind::OauthLease,
        grant("at-1", Some("rt-1")),
    )
    .await
    .expect("enroll");
    a.endpoint
        .grant("at-2", Some("rt-2"), START_MS + 2 * HOUR_MS);
    a.daemon
        .mesh()
        .failpoints()
        .crash(Point::RefreshAfterProviderRotate);
    refresh::refresh_account(&a.daemon, ACCOUNT)
        .await
        .expect_err("crash after the provider rotated");
    assert_eq!(a.endpoint.calls().len(), 1);

    let rejecting = FakeTokenEndpoint::new();
    rejecting.reject();
    a.reopen(&net, rejecting.clone());
    // open() settles the marker in its boot transaction: AuthRequired, without any probe.
    assert_eq!(a.account_state().await, "disconnected");
    assert!(matches!(
        a.checkout().await,
        Err(CredentialError::AuthRequired)
    ));
    assert!(matches!(
        a.checkout().await,
        Err(CredentialError::AuthRequired)
    ));
    assert!(matches!(
        refresh::refresh_account(&a.daemon, ACCOUNT).await,
        Err(CredentialError::AuthRequired)
    ));
    assert!(refresh::recover_refreshes(&a.daemon).await.is_empty());
    assert!(rejecting.calls().is_empty(), "no probe, no refresh loop");
}

#[tokio::test]
async fn transfer_purges_durably_before_the_new_epoch() {
    let (_net, a, b) = shared_pair().await;
    let proof = transfer_proof(&a.daemon, ACCOUNT, &b.env, 1)
        .await
        .expect("transfer");
    assert_eq!((proof.old_epoch, proof.new_epoch), (1, 2));
    assert_eq!(proof.successor_env, b.env);
    assert_eq!(a.account_state().await, "purged");
    assert_eq!(
        a.sql_i64("SELECT COUNT(*) FROM credential_revocations")
            .await,
        a.sql_i64("SELECT COUNT(*) FROM credential_grants").await,
        "every grant is tombstoned"
    );
    assert!(!a.vault.contains(&refresh::access_token_key(ACCOUNT)));
    assert!(!a.vault.contains(&refresh::refresh_token_key(ACCOUNT)));
    assert!(matches!(
        a.checkout().await,
        Err(CredentialError::TransferInProgress)
    ));

    assert_eq!(b.account_state().await, "awaiting_reauth");
    assert!(matches!(
        b.checkout().await,
        Err(CredentialError::AuthRequired)
    ));
    refresh::authorize_account(
        &b.daemon,
        ACCOUNT,
        v1::CredentialGrantKind::OauthLease,
        grant("b-at", Some("b-rt")),
    )
    .await
    .expect("clean re-auth on the new owner");
    assert_eq!(b.account_state().await, "active");
    assert_eq!(b.checkout().await.expect("new owner token"), b"b-at");
}

#[tokio::test]
async fn competing_successors_across_crash_mint_exactly_one_proof() {
    let net = Arc::new(Net::default());
    let mut a = Node::open("cred-a", &net);
    let b = Node::open("cred-b", &net);
    a.pin("cred-c").await;
    link(&[&a, &b]).await;
    refresh::authorize_account(
        &a.daemon,
        ACCOUNT,
        v1::CredentialGrantKind::OauthLease,
        grant("at-1", Some("rt-1")),
    )
    .await
    .expect("enroll");
    a.daemon
        .mesh()
        .failpoints()
        .crash(Point::TransferAfterPurge);
    transfer_proof(&a.daemon, ACCOUNT, &b.env, 1)
        .await
        .expect_err("crash after purge");
    a.restart(&net, FakeTokenEndpoint::new());
    assert_eq!(a.account_state().await, "purged");
    assert!(matches!(
        transfer_proof(&a.daemon, ACCOUNT, "cred-c", 1).await,
        Err(CredentialError::TransferInProgress)
    ));
    let proof = transfer_proof(&a.daemon, ACCOUNT, &b.env, 1)
        .await
        .expect("resume recorded successor");
    let again = transfer_proof(&a.daemon, ACCOUNT, &b.env, 1)
        .await
        .expect("idempotent resume");
    assert_eq!(proof, again, "exactly one proof");
    assert_eq!(proof.successor_env, b.env);
    assert_eq!(
        a.sql_i64("SELECT COUNT(*) FROM credential_accounts WHERE purge_proof IS NOT NULL")
            .await,
        1
    );
}

#[tokio::test]
async fn one_proof_activates_only_the_successor_once() {
    let net = Arc::new(Net::default());
    let a = Node::open("cred-a", &net);
    let b = Node::open("cred-b", &net);
    let c = Node::open("cred-c", &net);
    link(&[&a, &b, &c]).await;
    refresh::authorize_account(
        &a.daemon,
        ACCOUNT,
        v1::CredentialGrantKind::OauthLease,
        grant("at-1", Some("rt-1")),
    )
    .await
    .expect("enroll");
    let proof = transfer_proof(&a.daemon, ACCOUNT, &b.env, 1)
        .await
        .expect("transfer");
    assert_eq!(b.account_state().await, "awaiting_reauth", "delivered once");
    let activate = || v1::ActivateCredentialOwnerRequest {
        meta: None,
        proof: Some(proof.clone()),
    };
    let replay = AkortService::new(b.daemon.clone())
        .activate_credential_owner(from_peer(&a.env, activate()))
        .await
        .expect_err("second activation");
    assert_eq!(
        replay.code(),
        Code::AlreadyExists,
        "acked, not reapplied: {replay:?}"
    );
    assert_eq!(b.account_state().await, "awaiting_reauth");
    refresh::authorize_account(
        &b.daemon,
        ACCOUNT,
        v1::CredentialGrantKind::OauthLease,
        grant("b-at", None),
    )
    .await
    .expect("re-auth");
    let after_reauth = AkortService::new(b.daemon.clone())
        .activate_credential_owner(from_peer(&a.env, activate()))
        .await
        .expect_err("replay after re-auth");
    assert_eq!(after_reauth.code(), Code::AlreadyExists);
    assert_eq!(
        b.account_state().await,
        "active",
        "a replay never resets re-auth"
    );
    let non_successor = AkortService::new(c.daemon.clone())
        .activate_credential_owner(from_peer(&a.env, activate()))
        .await
        .expect_err("non-successor");
    assert_eq!(non_successor.code(), Code::PermissionDenied);
    assert_eq!(
        c.sql_i64("SELECT COUNT(*) FROM credential_accounts").await,
        0,
        "non-successor wrote nothing"
    );
}

#[tokio::test]
async fn policy_conditions_deny_through_the_rpc_route() {
    let net = Arc::new(Net::default());
    let a = Node::open("cred-a", &net);
    let b = Node::open("cred-b", &net);
    let c = Node::open("cred-c", &net);
    link(&[&a, &b, &c]).await;
    refresh::authorize_account(
        &a.daemon,
        ACCOUNT,
        v1::CredentialGrantKind::OauthLease,
        grant("at-1", Some("rt-1")),
    )
    .await
    .expect("enroll");
    b.set_share(ACCOUNT, &a.env, v1::CredentialGrantKind::OauthLease, true)
        .await
        .expect("opt-in");
    let push = a
        .store()
        .share(
            &a.daemon,
            ACCOUNT,
            &b.env,
            v1::CredentialGrantKind::OauthLease,
        )
        .await
        .expect("share");
    let b_service = AkortService::new(b.daemon.clone());

    // CredentialOwner: a pinned peer that does not own the account.
    let mut forged = push.clone();
    forged.token_generation += 1;
    if let Some(envelope) = forged.envelope.as_mut() {
        envelope.sender_env_id = c.env.clone();
        envelope.version = forged.token_generation;
    }
    let not_owner = b_service
        .push_credential_lease(from_peer(&c.env, forged))
        .await
        .expect_err("non-owner push");
    assert_eq!(not_owner.code(), Code::PermissionDenied);
    assert!(not_owner.message().contains("owner"), "{not_owner:?}");

    // ActiveGrant: stale grant_generation, then a tombstoned grant, then a non-grantee.
    let a_service = AkortService::new(a.daemon.clone());
    let ask = |requester: &str, grant_generation| v1::RequestAccessTokenRequest {
        account_key: ACCOUNT.to_owned(),
        requester_peer_id: requester.to_owned(),
        owner_epoch: 1,
        grant_generation,
        failed_generation: push.token_generation,
    };
    let stale = a_service
        .request_access_token(from_peer(&b.env, ask(&b.env, push.grant_generation + 7)))
        .await
        .expect_err("stale grant");
    assert_eq!(stale.code(), Code::FailedPrecondition);
    let stranger = a_service
        .request_access_token(from_peer(&c.env, ask(&c.env, 1)))
        .await
        .expect_err("peer without a grant");
    assert_eq!(stranger.code(), Code::FailedPrecondition);
    a.set_share(ACCOUNT, &b.env, v1::CredentialGrantKind::OauthLease, false)
        .await
        .expect("unshare");
    let tombstoned = a_service
        .request_access_token(from_peer(&b.env, ask(&b.env, push.grant_generation)))
        .await
        .expect_err("tombstoned grant");
    assert_eq!(tombstoned.code(), Code::FailedPrecondition);
    assert!(
        a.endpoint.calls().is_empty(),
        "no refresh for refused peers"
    );

    // PinnedOldOwner: an unpinned signer, then a sender that is not the old owner.
    let mut proof = v1::PurgeProof {
        version: 1,
        transfer_id: "t-forged".into(),
        account: ACCOUNT.into(),
        old_owner_env: a.env.clone(),
        successor_env: b.env.clone(),
        old_epoch: 1,
        new_epoch: 2,
        purged_at_ms: START_MS as u64,
        tombstone_digest: vec![0; 32],
        signature: Vec::new(),
    };
    let digest = [0u8; 32];
    let canonical = akort_mesh::canon::purge_proof(&akort_mesh::canon::PurgeProofFields {
        version: 1,
        transfer_id: &proof.transfer_id,
        account: &proof.account,
        old_owner_env: &proof.old_owner_env,
        successor_env: &proof.successor_env,
        old_epoch: 1,
        new_epoch: 2,
        purged_at_ms: proof.purged_at_ms,
        tombstone_digest: &digest,
    })
    .expect("canonical");
    let rogue = SigningKey::from_bytes(&[9; 32]);
    proof.signature = ed25519_dalek::Signer::sign(&rogue, canonical.as_bytes())
        .to_bytes()
        .to_vec();
    let activate = |proof: &v1::PurgeProof| v1::ActivateCredentialOwnerRequest {
        meta: None,
        proof: Some(proof.clone()),
    };
    let unpinned = b_service
        .activate_credential_owner(from_peer(&a.env, activate(&proof)))
        .await
        .expect_err("proof by an unpinned key");
    assert_eq!(unpinned.code(), Code::PermissionDenied, "{unpinned:?}");
    proof.signature = ed25519_dalek::Signer::sign(&signing(&a.env), canonical.as_bytes())
        .to_bytes()
        .to_vec();
    let wrong_sender = b_service
        .activate_credential_owner(from_peer(&c.env, activate(&proof)))
        .await
        .expect_err("sender is not the old owner");
    assert_eq!(
        wrong_sender.code(),
        Code::PermissionDenied,
        "{wrong_sender:?}"
    );
    assert_ne!(b.account_state().await, "awaiting_reauth");
}

#[tokio::test]
async fn owner_changed_requires_consistent_fields_and_a_newer_epoch() {
    let net = Arc::new(Net::default());
    let a = Node::open("cred-a", &net);
    let b = Node::open("cred-b", &net);
    let c = Node::open("cred-c", &net);
    link(&[&a, &b, &c]).await;
    refresh::authorize_account(
        &a.daemon,
        ACCOUNT,
        v1::CredentialGrantKind::OauthLease,
        grant("at-1", Some("rt-1")),
    )
    .await
    .expect("enroll");
    b.set_share(ACCOUNT, &a.env, v1::CredentialGrantKind::OauthLease, true)
        .await
        .expect("opt-in");
    a.set_share(ACCOUNT, &b.env, v1::CredentialGrantKind::OauthLease, true)
        .await
        .expect("share");
    net.nodes.lock().remove(&b.env);
    let proof = transfer_proof(&a.daemon, ACCOUNT, &c.env, 1)
        .await
        .expect("transfer to C while B is offline");
    let changed = |new_epoch, new_owner_env: &str| v1::CredentialOwnerChanged {
        account: ACCOUNT.into(),
        new_epoch,
        new_owner_env: new_owner_env.into(),
        proof: Some(proof.clone()),
    };
    for bad in [changed(3, &c.env), changed(2, &b.env)] {
        assert!(matches!(
            credentials::apply_owner_changed(&b.daemon, &a.env, bad).await,
            Err(CredentialError::BadProof(_))
        ));
    }
    credentials::apply_owner_changed(&b.daemon, &a.env, changed(2, &c.env))
        .await
        .expect("valid owner change");
    assert_eq!(
        b.sql_i64("SELECT owner_epoch FROM credential_accounts")
            .await,
        2
    );
    assert!(matches!(
        credentials::apply_owner_changed(&b.daemon, &a.env, changed(2, &c.env)).await,
        Err(CredentialError::Stale(_))
    ));
    assert!(b.checkout().await.is_err(), "old lease is gone");
}

#[tokio::test]
async fn consumer_opt_out_refuses_leases_until_it_opts_in_again() {
    let (_net, a, b) = shared_pair().await;
    b.set_share(ACCOUNT, &a.env, v1::CredentialGrantKind::OauthLease, false)
        .await
        .expect("consumer opt-out");
    assert!(b.checkout().await.is_err(), "RAM lease zeroed on opt-out");
    let newer = a
        .store()
        .share(
            &a.daemon,
            ACCOUNT,
            &b.env,
            v1::CredentialGrantKind::OauthLease,
        )
        .await
        .expect("owner side still issues");
    let refused = AkortService::new(b.daemon.clone())
        .push_credential_lease(from_peer(&a.env, newer))
        .await
        .expect_err("newer generation after opt-out");
    assert_eq!(refused.code(), Code::PermissionDenied, "{refused:?}");
    assert!(b.checkout().await.is_err());

    b.set_share(ACCOUNT, &a.env, v1::CredentialGrantKind::OauthLease, true)
        .await
        .expect("opt back in");
    a.set_share(ACCOUNT, &b.env, v1::CredentialGrantKind::OauthLease, true)
        .await
        .expect("re-share");
    assert_eq!(b.checkout().await.expect("lease after re-opt-in"), b"at-1");
}

#[tokio::test]
async fn owner_restart_then_three_peer_401s_cause_one_refresh() {
    let net = Arc::new(Net::default());
    let mut a = Node::open("cred-a", &net);
    let peers: Vec<Node> = ["cred-b", "cred-c", "cred-d"]
        .into_iter()
        .map(|env| Node::open(env, &net))
        .collect();
    let mut all: Vec<&Node> = peers.iter().collect();
    all.push(&a);
    link(&all).await;
    refresh::authorize_account(
        &a.daemon,
        ACCOUNT,
        v1::CredentialGrantKind::OauthLease,
        grant("at-1", Some("rt-1")),
    )
    .await
    .expect("enroll");
    for peer in &peers {
        peer.set_share(ACCOUNT, &a.env, v1::CredentialGrantKind::OauthLease, true)
            .await
            .expect("opt-in");
        a.set_share(
            ACCOUNT,
            &peer.env,
            v1::CredentialGrantKind::OauthLease,
            true,
        )
        .await
        .expect("share");
    }
    let failed: Vec<u64> = futures_generations(&peers).await;

    let endpoint = FakeTokenEndpoint::new();
    // Same expiry as at-1: coalescing must not key on expiry.
    endpoint.grant("at-2", Some("rt-2"), START_MS + HOUR_MS);
    a.restart(&net, endpoint.clone());
    let tasks: Vec<_> = peers
        .iter()
        .zip(failed)
        .map(|(peer, generation)| {
            let (store, daemon) = (peer.store(), peer.daemon.clone());
            tokio::spawn(async move {
                store
                    .report_unauthorized(&daemon, ACCOUNT, generation)
                    .await
            })
        })
        .collect();
    for task in tasks {
        task.await.expect("join").expect("401 handled");
    }
    assert_eq!(
        endpoint.calls().len(),
        1,
        "one rotation across peers after restart"
    );
    for peer in &peers {
        assert_eq!(peer.checkout().await.expect("fresh lease"), b"at-2");
    }
}

async fn futures_generations(peers: &[Node]) -> Vec<u64> {
    let mut generations = Vec::with_capacity(peers.len());
    for peer in peers {
        generations.push(
            peer.store()
                .checkout(&peer.daemon, ACCOUNT, "inference")
                .await
                .expect("lease")
                .token_generation(),
        );
    }
    generations
}

fn signed_proof(
    signer: &str,
    transfer_id: &str,
    old_owner: &str,
    successor: &str,
    old_epoch: u64,
) -> v1::PurgeProof {
    let digest = [0u8; 32];
    let canonical = akort_mesh::canon::purge_proof(&akort_mesh::canon::PurgeProofFields {
        version: 1,
        transfer_id,
        account: ACCOUNT,
        old_owner_env: old_owner,
        successor_env: successor,
        old_epoch,
        new_epoch: old_epoch + 1,
        purged_at_ms: START_MS as u64,
        tombstone_digest: &digest,
    })
    .expect("canonical");
    v1::PurgeProof {
        version: 1,
        transfer_id: transfer_id.into(),
        account: ACCOUNT.into(),
        old_owner_env: old_owner.into(),
        successor_env: successor.into(),
        old_epoch,
        new_epoch: old_epoch + 1,
        purged_at_ms: START_MS as u64,
        tombstone_digest: digest.to_vec(),
        signature: ed25519_dalek::Signer::sign(&signing(signer), canonical.as_bytes())
            .to_bytes()
            .to_vec(),
    }
}

async fn account_owner(node: &Node) -> (String, i64, String) {
    node.daemon
        .host(|tx| {
            Ok(tx
                .sql()
                .query_row(
                    "SELECT owner_env_id, owner_epoch, state FROM credential_accounts
                     WHERE account_key = ?1",
                    [ACCOUNT],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .expect("account"))
        })
        .await
        .expect("writer")
        .expect("query")
}

#[tokio::test]
async fn activation_and_owner_changed_are_bound_to_the_recorded_owner() {
    let net = Arc::new(Net::default());
    let a = Node::open("cred-a", &net);
    let b = Node::open("cred-b", &net);
    let c = Node::open("cred-c", &net);
    link(&[&a, &b, &c]).await;
    refresh::authorize_account(
        &a.daemon,
        ACCOUNT,
        v1::CredentialGrantKind::OauthLease,
        grant("at-1", Some("rt-1")),
    )
    .await
    .expect("enroll");
    b.set_share(ACCOUNT, &a.env, v1::CredentialGrantKind::OauthLease, true)
        .await
        .expect("opt-in");
    a.set_share(ACCOUNT, &b.env, v1::CredentialGrantKind::OauthLease, true)
        .await
        .expect("share");
    let before = account_owner(&b).await;
    assert_eq!(before, (a.env.clone(), 1, "active".into()));

    // C is pinned and signs a well-formed proof at B's known epoch, but C never owned it.
    let forged = signed_proof(&c.env, "t-c", &c.env, &b.env, 1);
    let rejected = AkortService::new(b.daemon.clone())
        .activate_credential_owner(from_peer(
            &c.env,
            v1::ActivateCredentialOwnerRequest {
                meta: None,
                proof: Some(forged),
            },
        ))
        .await
        .expect_err("same-epoch proof from another pinned peer");
    assert_eq!(rejected.code(), Code::FailedPrecondition, "{rejected:?}");
    assert_eq!(account_owner(&b).await, before);

    // An owner_changed naming this host never makes it the owner.
    let to_self = signed_proof(&a.env, "t-a", &a.env, &b.env, 1);
    let message = v1::CredentialOwnerChanged {
        account: ACCOUNT.into(),
        new_epoch: 2,
        new_owner_env: b.env.clone(),
        proof: Some(to_self),
    };
    assert!(matches!(
        credentials::apply_owner_changed(&b.daemon, &a.env, message).await,
        Err(CredentialError::Denied(_))
    ));
    assert_eq!(account_owner(&b).await, before);
}

#[tokio::test]
async fn delayed_older_push_cannot_undo_a_revoke() {
    let (_net, a, b) = shared_pair().await;
    let gen2 = a
        .store()
        .share(
            &a.daemon,
            ACCOUNT,
            &b.env,
            v1::CredentialGrantKind::OauthLease,
        )
        .await
        .expect("gen 2");
    let gen3 = a
        .store()
        .share(
            &a.daemon,
            ACCOUNT,
            &b.env,
            v1::CredentialGrantKind::OauthLease,
        )
        .await
        .expect("gen 3");
    assert_eq!((gen2.grant_generation, gen3.grant_generation), (2, 3));
    a.set_share(ACCOUNT, &b.env, v1::CredentialGrantKind::OauthLease, false)
        .await
        .expect("revoke gen 3");
    let delayed = AkortService::new(b.daemon.clone())
        .push_credential_lease(from_peer(&a.env, gen2))
        .await
        .expect_err("delayed gen 2 after the gen 3 revoke");
    assert_eq!(delayed.code(), Code::FailedPrecondition, "{delayed:?}");
    assert_eq!(
        b.sql_i64("SELECT revoked FROM credential_grants WHERE peer_env_id = 'cred-b'")
            .await,
        1,
        "still revoked"
    );
    assert!(b.checkout().await.is_err());
}

#[tokio::test]
async fn distinct_tokens_with_equal_expiry_refresh_once() {
    let net = Arc::new(Net::default());
    let a = Node::open("cred-a", &net);
    let b = Node::open("cred-b", &net);
    let c = Node::open("cred-c", &net);
    link(&[&a, &b, &c]).await;
    refresh::authorize_account(
        &a.daemon,
        ACCOUNT,
        v1::CredentialGrantKind::OauthLease,
        grant("at-1", Some("rt-1")),
    )
    .await
    .expect("enroll");
    for peer in [&b, &c] {
        peer.set_share(ACCOUNT, &a.env, v1::CredentialGrantKind::OauthLease, true)
            .await
            .expect("opt-in");
        a.set_share(
            ACCOUNT,
            &peer.env,
            v1::CredentialGrantKind::OauthLease,
            true,
        )
        .await
        .expect("share");
    }
    let generation = |node: &Node| {
        let (store, daemon) = (node.store(), node.daemon.clone());
        async move {
            store
                .checkout(&daemon, ACCOUNT, "inference")
                .await
                .expect("lease")
                .token_generation()
        }
    };
    let (b_gen, c_gen) = (generation(&b).await, generation(&c).await);
    a.endpoint.grant("at-2", Some("rt-2"), START_MS + HOUR_MS);
    b.store()
        .report_unauthorized(&b.daemon, ACCOUNT, b_gen)
        .await
        .expect("B 401");
    assert_eq!(a.endpoint.calls().len(), 1);
    c.store()
        .report_unauthorized(&c.daemon, ACCOUNT, c_gen)
        .await
        .expect("C 401 on the superseded revision");
    assert_eq!(
        a.endpoint.calls().len(),
        1,
        "equal expiry, older revision: no refresh"
    );
    assert_eq!(c.checkout().await.expect("re-issued"), b"at-2");
}

#[tokio::test]
async fn cancelled_caller_cannot_release_the_lock_mid_refresh() {
    let net = Arc::new(Net::default());
    let a = Node::open("cred-a", &net);
    refresh::authorize_account(
        &a.daemon,
        ACCOUNT,
        v1::CredentialGrantKind::OauthLease,
        grant("at-1", Some("rt-1")),
    )
    .await
    .expect("enroll");
    a.endpoint
        .grant("at-2", Some("rt-2"), START_MS + 2 * HOUR_MS);
    let barrier = a
        .daemon
        .mesh()
        .failpoints()
        .barrier(Point::RefreshAfterProviderRotate);
    let caller = {
        let daemon = a.daemon.clone();
        tokio::spawn(async move { refresh::refresh_account(&daemon, ACCOUNT).await })
    };
    barrier.reached().await;
    caller.abort();
    let held = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        a.store().locks().lock(ACCOUNT),
    )
    .await;
    assert!(
        held.is_err(),
        "the detached refresh still holds the account lock"
    );
    barrier.release();
    drop(a.store().locks().lock(ACCOUNT).await);
    assert_eq!(
        a.sql_i64("SELECT refresh_in_progress FROM credential_accounts")
            .await,
        0
    );
    assert_eq!(a.checkout().await.expect("rotated token"), b"at-2");
}

#[tokio::test]
async fn dispatch_start_registers_every_unexpired_bearer() {
    let (_net, a, b) = shared_pair().await;
    a.store()
        .share(
            &a.daemon,
            ACCOUNT,
            &b.env,
            v1::CredentialGrantKind::OauthLease,
        )
        .await
        .expect("second bearer supersedes the first");
    a.set_share(ACCOUNT, &b.env, v1::CredentialGrantKind::OauthLease, false)
        .await
        .expect("revoke locally");
    let register = |dispatch: &'static str, now: i64| {
        a.daemon.host(move |tx| {
            credentials::register_dispatch_credentials(
                tx,
                dispatch,
                "cred-b",
                Some(("proxy-1", START_MS + HOUR_MS)),
                now,
            )
        })
    };
    register("d-live", START_MS)
        .await
        .expect("writer")
        .expect("register");
    assert_eq!(
        a.sql_i64("SELECT COUNT(*) FROM dispatch_credentials WHERE dispatch_id = 'd-live' AND kind = 'lease'")
            .await,
        2,
        "superseded and revoked bearers stay live upstream until expiry"
    );
    assert_eq!(
        a.sql_i64("SELECT COUNT(*) FROM dispatch_credentials WHERE dispatch_id = 'd-live' AND kind = 'proxy'")
            .await,
        1
    );
    register("d-late", START_MS + 2 * HOUR_MS)
        .await
        .expect("writer")
        .expect("register");
    assert_eq!(
        a.sql_i64("SELECT COUNT(*) FROM dispatch_credentials WHERE dispatch_id = 'd-late' AND kind = 'lease'")
            .await,
        0,
        "expired bearers are not registered"
    );
}

#[tokio::test]
async fn static_class_cannot_carry_an_oauth_bearer() {
    let (_net, a, b) = shared_pair().await;
    let api_key = |token: &str| TokenGrant {
        access_token: Zeroizing::new(token.as_bytes().to_vec()),
        refresh_token: None,
        expires_at_ms: 0,
    };
    assert!(matches!(
        refresh::authorize_account(
            &a.daemon,
            "claude:me",
            v1::CredentialGrantKind::Static,
            grant("oauth-bearer", None),
        )
        .await,
        Err(CredentialError::Denied(_))
    ));
    refresh::authorize_account(
        &a.daemon,
        "claude:key",
        v1::CredentialGrantKind::Static,
        api_key("sk"),
    )
    .await
    .expect("a real API key is Class 1");
    let opaque = a
        .set_share(
            "claude:key",
            &b.env,
            v1::CredentialGrantKind::OauthLease,
            true,
        )
        .await
        .expect_err("cannot re-label a static account as a lease");
    assert_eq!(opaque.code(), Code::PermissionDenied);
    assert!(matches!(
        refresh::authorize_account(
            &a.daemon,
            ACCOUNT,
            v1::CredentialGrantKind::Static,
            api_key("x")
        )
        .await,
        Err(CredentialError::Denied(_))
    ));
    let rewrite = a
        .daemon
        .host(|tx| {
            Ok(tx
                .sql()
                .execute(
                    "UPDATE credential_accounts SET kind = 'static' WHERE account_key = ?1",
                    [ACCOUNT],
                )
                .is_err())
        })
        .await
        .expect("writer")
        .expect("query");
    assert!(rewrite, "the trigger fixes the class");

    // D9 on the consumer: an opted-in consumer that lost its vault refuses installation.
    let push = a
        .store()
        .share(
            &a.daemon,
            ACCOUNT,
            &b.env,
            v1::CredentialGrantKind::OauthLease,
        )
        .await
        .expect("share");
    b.daemon.mesh().replace_credentials(Arc::new(
        LeaseStore::new(None).with_host_keys(Arc::new(StaticHost(b.env.clone()))),
    ));
    let refused = AkortService::new(b.daemon.clone())
        .push_credential_lease(from_peer(&a.env, push))
        .await
        .expect_err("vault-less consumer");
    assert_eq!(refused.code(), Code::Unavailable, "{refused:?}");
}

#[tokio::test]
async fn transfer_reports_transferring_until_the_successor_acks() {
    let net = Arc::new(Net::default());
    let a = Node::open("cred-a", &net);
    let b = Node::open("cred-b", &net);
    link(&[&a, &b]).await;
    refresh::authorize_account(
        &a.daemon,
        ACCOUNT,
        v1::CredentialGrantKind::OauthLease,
        grant("at-1", Some("rt-1")),
    )
    .await
    .expect("enroll");
    net.nodes.lock().remove(&b.env);
    let receipt = AkortService::new(a.daemon.clone())
        .transfer_credential_owner(owner_request(
            &a.daemon,
            v1::TransferCredentialOwnerRequest {
                meta: None,
                account_key: ACCOUNT.into(),
                new_owner_env_id: b.env.clone(),
                expected_owner_epoch: 1,
                old_owner_purge_proof: Vec::new(),
            },
        ))
        .await
        .expect("transfer")
        .into_inner();
    assert_eq!(
        receipt.phase,
        Some(v1::ReceiptPhase::Accepted as i32),
        "transferring, not completed"
    );
    assert_eq!(
        a.sql_i64("SELECT COUNT(*) FROM credential_accounts WHERE activation_acked_at_ms IS NULL")
            .await,
        1
    );
    // The successor reconnects; the next mesh sweep tick redelivers the stored proof.
    net.nodes.lock().insert(b.env.clone(), b.daemon.clone());
    credentials::sweep(&a.daemon).await;
    assert_eq!(
        a.sql_i64(
            "SELECT COUNT(*) FROM credential_accounts WHERE activation_acked_at_ms IS NOT NULL"
        )
        .await,
        1
    );
    assert_eq!(b.account_state().await, "awaiting_reauth");
    assert!(
        refresh::resume_pending_activations(&a.daemon)
            .await
            .is_empty()
    );
    let again = refresh::transfer(&a.daemon, ACCOUNT, &b.env, 1)
        .await
        .expect("idempotent");
    assert!(again.activated, "completed after the ack");
}

#[tokio::test]
async fn class1_consumer_secret_survives_restart_and_is_deleted_on_revoke() {
    const KEY: &str = "opencode:api-key";
    let net = Arc::new(Net::default());
    let a = Node::open("cred-a", &net);
    let mut b = Node::open("cred-b", &net);
    link(&[&a, &b]).await;
    refresh::authorize_account(
        &a.daemon,
        KEY,
        v1::CredentialGrantKind::Static,
        TokenGrant {
            access_token: Zeroizing::new(b"sk-static".to_vec()),
            refresh_token: None,
            expires_at_ms: 0,
        },
    )
    .await
    .expect("enroll static");
    b.set_share(KEY, &a.env, v1::CredentialGrantKind::Static, true)
        .await
        .expect("opt-in");
    a.set_share(KEY, &b.env, v1::CredentialGrantKind::Static, true)
        .await
        .expect("share");
    let secret_key = format!("akort/lease/{KEY}/static");
    assert!(b.vault.contains(&secret_key));
    b.restart(&net, FakeTokenEndpoint::new());
    let token = b
        .store()
        .checkout(&b.daemon, KEY, "inference")
        .await
        .expect("restored from the vault");
    assert_eq!(token.token(), b"sk-static");
    a.set_share(KEY, &b.env, v1::CredentialGrantKind::Static, false)
        .await
        .expect("revoke");
    assert!(!b.vault.contains(&secret_key), "deleted on revoke");
    assert!(
        b.store()
            .checkout(&b.daemon, KEY, "inference")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn shutdown_drains_vault_writes_before_releasing_the_lock() {
    let net = Arc::new(Net::default());
    let a = Node::open("cred-a", &net);
    refresh::authorize_account(
        &a.daemon,
        ACCOUNT,
        v1::CredentialGrantKind::OauthLease,
        grant("at-1", Some("rt-1")),
    )
    .await
    .expect("enroll");
    a.endpoint
        .grant("at-2", Some("rt-2"), START_MS + 2 * HOUR_MS);
    let barrier = a
        .daemon
        .mesh()
        .failpoints()
        .barrier(Point::RefreshAfterProviderRotate);
    let refresh = {
        let daemon = a.daemon.clone();
        tokio::spawn(async move { refresh::refresh_account(&daemon, ACCOUNT).await })
    };
    barrier.reached().await;
    a.daemon.shutdown();
    barrier.release();
    assert!(
        refresh.await.expect("join").is_err(),
        "the vault write never started"
    );
    let stored = a
        .vault
        .get(&refresh::access_token_key(ACCOUNT))
        .await
        .expect("vault")
        .expect("access token");
    assert_eq!(
        &*refresh::decode_access(&stored).expect("record").1,
        b"at-1"
    );
}

#[tokio::test]
async fn crash_between_consumer_vault_write_and_commit_serves_nothing_stale() {
    const KEY: &str = "opencode:api-key";
    let net = Arc::new(Net::default());
    let a = Node::open("cred-a", &net);
    let mut b = Node::open("cred-b", &net);
    link(&[&a, &b]).await;
    let api_key = TokenGrant {
        access_token: Zeroizing::new(b"sk-1".to_vec()),
        refresh_token: None,
        expires_at_ms: 0,
    };
    refresh::authorize_account(&a.daemon, KEY, v1::CredentialGrantKind::Static, api_key)
        .await
        .expect("enroll static");
    b.set_share(KEY, &a.env, v1::CredentialGrantKind::Static, true)
        .await
        .expect("opt-in");
    let committed = a
        .store()
        .share(&a.daemon, KEY, &b.env, v1::CredentialGrantKind::Static)
        .await
        .expect("share");
    // The crash window: the vault already holds the next fence's bytes, SQL still the old fence.
    let mut record = b"akort-static-v1".to_vec();
    for part in [
        committed.owner_epoch,
        committed.grant_generation,
        committed.token_generation + 1,
    ] {
        record.extend_from_slice(&part.to_be_bytes());
    }
    record.extend_from_slice(b"sk-2");
    let secret_key = format!("akort/lease/{KEY}/static");
    b.vault.put(&secret_key, &record).await.expect("vault");
    b.restart(&net, FakeTokenEndpoint::new());
    assert!(
        b.store()
            .checkout(&b.daemon, KEY, "inference")
            .await
            .is_err(),
        "no bytes served under a fence that never committed"
    );
    assert!(
        !b.vault.contains(&secret_key),
        "the orphaned entry is deleted"
    );
}

#[tokio::test]
async fn static_opt_in_rejects_an_oauth_lease() {
    let (_net, a, b) = shared_pair().await;
    b.set_share(ACCOUNT, &a.env, v1::CredentialGrantKind::Static, true)
        .await
        .expect("consumer re-opts in as static");
    let push = a
        .store()
        .share(
            &a.daemon,
            ACCOUNT,
            &b.env,
            v1::CredentialGrantKind::OauthLease,
        )
        .await
        .expect("owner issues an OAuth lease");
    let refused = AkortService::new(b.daemon.clone())
        .push_credential_lease(from_peer(&a.env, push))
        .await
        .expect_err("class is sealed into the lease");
    assert_eq!(refused.code(), Code::PermissionDenied, "{refused:?}");
}

#[tokio::test]
async fn static_accounts_refuse_transfer_before_any_drain() {
    const KEY: &str = "opencode:api-key";
    let (_net, a, b) = shared_pair().await;
    refresh::authorize_account(
        &a.daemon,
        KEY,
        v1::CredentialGrantKind::Static,
        TokenGrant {
            access_token: Zeroizing::new(b"sk".to_vec()),
            refresh_token: None,
            expires_at_ms: 0,
        },
    )
    .await
    .expect("enroll static");
    assert!(matches!(
        refresh::transfer(&a.daemon, KEY, &b.env, 1).await,
        Err(CredentialError::StaticNotTransferable)
    ));
    assert_eq!(
        a.sql_i64("SELECT COUNT(*) FROM credential_accounts WHERE account_key = 'opencode:api-key' AND state = 'active' AND transfer_id IS NULL")
            .await,
        1
    );
    assert!(
        a.vault.contains(&refresh::access_token_key(KEY)),
        "nothing purged"
    );
}

#[tokio::test]
async fn stale_revoke_keeps_the_newer_lease_and_sweep_prunes_expired_issuances() {
    let (_net, a, b) = shared_pair().await;
    a.store()
        .share(
            &a.daemon,
            ACCOUNT,
            &b.env,
            v1::CredentialGrantKind::OauthLease,
        )
        .await
        .expect("gen 2 installed");
    AkortService::new(b.daemon.clone())
        .revoke_token_lease(from_peer(
            &a.env,
            v1::RevokeTokenLeaseRequest {
                meta: None,
                account_key: ACCOUNT.into(),
                peer_env_id: b.env.clone(),
                owner_epoch: 1,
                grant_generation: 1,
                reason: None,
            },
        ))
        .await
        .expect("delayed gen-1 revoke");
    assert_eq!(b.checkout().await.expect("gen 2 still live"), b"at-1");

    assert_eq!(
        a.sql_i64("SELECT COUNT(*) FROM credential_issuances").await,
        2
    );
    a.boot
        .advance(std::time::Duration::from_millis(2 * HOUR_MS as u64));
    credentials::sweep(&a.daemon).await;
    assert_eq!(
        a.sql_i64("SELECT COUNT(*) FROM credential_issuances").await,
        0
    );
}

#[tokio::test]
async fn static_enrollment_racing_a_transfer_purges_nothing() {
    const KEY: &str = "opencode:api-key";
    let (_net, a, b) = shared_pair().await;
    let held = a.store().locks().lock(KEY).await;
    let transfer = {
        let (daemon, successor) = (a.daemon.clone(), b.env.clone());
        tokio::spawn(async move { refresh::transfer(&daemon, KEY, &successor, 1).await })
    };
    tokio::task::yield_now().await;
    // A static enrollment commits while the transfer waits for the account lock.
    a.vault
        .put(&refresh::access_token_key(KEY), b"\0\0\0\0\0\0\0\0sk")
        .await
        .expect("vault");
    a.daemon
        .host(|tx| {
            tx.sql()
                .execute(
                    "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, kind, token_revision, updated_at_ms)
                     VALUES (?1, 'cred-a', 1, 'active', 'static', 1, 0)",
                    [KEY],
                )
                .expect("static enrollment");
            Ok(())
        })
        .await
        .expect("writer")
        .expect("insert");
    drop(held);
    assert!(matches!(
        transfer.await.expect("join"),
        Err(CredentialError::StaticNotTransferable)
    ));
    assert_eq!(
        a.sql_i64("SELECT COUNT(*) FROM credential_accounts WHERE account_key = 'opencode:api-key' AND state = 'active' AND transfer_id IS NULL")
            .await,
        1
    );
    assert!(
        a.vault.contains(&refresh::access_token_key(KEY)),
        "nothing purged"
    );
}

#[tokio::test]
async fn opt_in_class_change_while_install_waits_rejects_the_install() {
    let (_net, a, b) = shared_pair().await;
    let push = a
        .store()
        .share(
            &a.daemon,
            ACCOUNT,
            &b.env,
            v1::CredentialGrantKind::OauthLease,
        )
        .await
        .expect("oauth lease");
    let replay = push.clone();
    let held = b.store().locks().lock(ACCOUNT).await;
    let install = {
        let (daemon, from) = (b.daemon.clone(), a.env.clone());
        tokio::spawn(async move {
            AkortService::new(daemon)
                .push_credential_lease(from_peer(&from, replay))
                .await
        })
    };
    tokio::task::yield_now().await;
    // The consumer's opt-in class changes (committed) before the install gets the lock.
    b.daemon
        .host(|tx| {
            tx.sql()
                .execute(
                    "UPDATE credential_grants SET kind = 'static', token_generation = 0, grant_generation = 0
                     WHERE peer_env_id = 'cred-b'",
                    [],
                )
                .expect("class change");
            Ok(())
        })
        .await
        .expect("writer")
        .expect("update");
    drop(held);
    let refused = install
        .await
        .expect("join")
        .expect_err("install authenticated against the new class");
    assert_eq!(refused.code(), Code::PermissionDenied, "{refused:?}");
}

/// A self-gated vault like the keyring: each mutation is one blocking job holding the gate
/// ticket; the write for `blocking_key` parks until the test releases it.
struct SlowVault {
    gate: Arc<VaultGate>,
    secrets: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    blocking_key: String,
    entered: Arc<tokio::sync::Notify>,
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    /// Bumped when a mutation's blocking job has been handed to the pool (queued or running).
    submitted: Arc<(std::sync::atomic::AtomicUsize, tokio::sync::Notify)>,
}

impl SlowVault {
    fn submit(
        &self,
        key: &str,
        job: impl FnOnce(&mut HashMap<String, Vec<u8>>) + Send + 'static,
    ) -> Io<'static, Result<(), DaemonError>> {
        let (gate, secrets, entered) = (
            self.gate.clone(),
            self.secrets.clone(),
            self.entered.clone(),
        );
        let release = (key == self.blocking_key)
            .then(|| self.release.lock().take())
            .flatten();
        let handle = tokio::task::spawn_blocking(move || {
            let _ticket = gate.enter()?;
            if let Some(release) = release {
                entered.notify_one();
                let _ = release.recv();
            }
            job(&mut secrets.lock());
            Ok(())
        });
        self.submitted
            .0
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.submitted.1.notify_one();
        Box::pin(async move { handle.await.expect("blocking job") })
    }

    async fn submitted_at_least(&self, count: usize) {
        while self.submitted.0.load(std::sync::atomic::Ordering::SeqCst) < count {
            self.submitted.1.notified().await;
        }
    }
}

impl SecretVault for SlowVault {
    fn put<'a>(&'a self, key: &'a str, secret: &'a [u8]) -> Io<'a, Result<(), DaemonError>> {
        let (owned_key, secret) = (key.to_owned(), secret.to_vec());
        self.submit(key, move |secrets| {
            secrets.insert(owned_key, secret);
        })
    }

    fn get<'a>(&'a self, key: &'a str) -> Io<'a, Result<Option<Zeroizing<Vec<u8>>>, DaemonError>> {
        Box::pin(async move { Ok(self.secrets.lock().get(key).cloned().map(Zeroizing::new)) })
    }

    fn delete<'a>(&'a self, key: &'a str) -> Io<'a, Result<(), DaemonError>> {
        let owned_key = key.to_owned();
        self.submit(key, move |secrets| {
            secrets.remove(&owned_key);
        })
    }
}

#[test]
fn shutdown_drains_the_running_write_and_refuses_the_queued_one() {
    const OTHER: &str = "opencode:other";
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let net = Arc::new(Net::default());
        let a = Node::open("cred-a", &net);
        let gate = Arc::new(VaultGate::default());
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let vault = Arc::new(SlowVault {
            gate: gate.clone(),
            secrets: Arc::default(),
            blocking_key: refresh::access_token_key(ACCOUNT),
            entered: Arc::default(),
            release: Mutex::new(Some(release_rx)),
            submitted: Arc::default(),
        });
        a.daemon.mesh().replace_credentials(Arc::new(
            LeaseStore::with_self_gated_vault(vault.clone(), gate.clone())
                .with_host_keys(Arc::new(StaticHost(a.env.clone()))),
        ));
        let enroll = |account: &'static str| {
            let daemon = a.daemon.clone();
            tokio::spawn(async move {
                refresh::authorize_account(
                    &daemon,
                    account,
                    v1::CredentialGrantKind::OauthLease,
                    grant("token", Some("refresh")),
                )
                .await
            })
        };
        // Running: occupies the only blocking thread. Queued: submitted behind it, not started.
        let running = enroll(ACCOUNT);
        vault.entered.notified().await;
        let queued = enroll(OTHER);
        vault.submitted_at_least(2).await;

        let shutdown = {
            let (daemon, secrets) = (a.daemon.clone(), vault.secrets.clone());
            let keys = (
                refresh::access_token_key(ACCOUNT),
                refresh::access_token_key(OTHER),
            );
            std::thread::spawn(move || {
                daemon.shutdown();
                let secrets = secrets.lock();
                (secrets.contains_key(&keys.0), secrets.contains_key(&keys.1))
            })
        };
        // Release the running write only once shutdown is provably inside the drain.
        gate.closed().await;
        release_tx.send(()).expect("release the running write");
        let (running_landed, queued_landed) = shutdown.join().expect("shutdown thread");
        assert!(
            running_landed,
            "the running write finished before shutdown returned"
        );
        assert!(!queued_landed, "the queued write had not started");
        assert!(
            running.await.expect("join").is_err(),
            "its next write is refused"
        );
        assert!(
            queued.await.expect("join").is_err(),
            "the queued write is refused"
        );
        assert!(
            !vault
                .secrets
                .lock()
                .contains_key(&refresh::access_token_key(OTHER)),
            "the queued write never ran"
        );
    });
}

/// Completes only on its second poll: violates the in-poll contract of `LeaseStore::new`.
struct PendingVault;

impl SecretVault for PendingVault {
    fn put<'a>(&'a self, _key: &'a str, _secret: &'a [u8]) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async {
            tokio::task::yield_now().await;
            Ok(())
        })
    }

    fn get<'a>(&'a self, _key: &'a str) -> Io<'a, Result<Option<Zeroizing<Vec<u8>>>, DaemonError>> {
        Box::pin(async { Ok(None) })
    }

    fn delete<'a>(&'a self, _key: &'a str) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async {
            tokio::task::yield_now().await;
            Ok(())
        })
    }
}

#[tokio::test]
async fn an_injected_vault_that_returns_pending_is_refused() {
    let net = Arc::new(Net::default());
    let a = Node::open("cred-a", &net);
    a.daemon.mesh().replace_credentials(Arc::new(
        LeaseStore::new(Some(Arc::new(PendingVault)))
            .with_host_keys(Arc::new(StaticHost(a.env.clone()))),
    ));
    let refused = refresh::authorize_account(
        &a.daemon,
        ACCOUNT,
        v1::CredentialGrantKind::OauthLease,
        grant("at-1", Some("rt-1")),
    )
    .await
    .expect_err("a pending vault breaks the drain contract");
    assert!(
        matches!(&refused, CredentialError::Daemon(DaemonError::VaultUnavailable(why)) if why.contains("one poll")),
        "{refused:?}"
    );
}
