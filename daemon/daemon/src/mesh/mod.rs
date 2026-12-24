//! Sovereign mesh runtime (plan 3D-1): connection context, policy, interlock, clocks and seam traits.

mod account_locks;
pub mod bundle;
pub mod clock;
pub mod coord_tunnel;
mod credential_row;
pub mod credentials;
pub mod dialer;
pub mod dispatch;
#[cfg(any(test, feature = "mesh-test-hooks"))]
pub mod failpoint;
pub mod forward;
pub mod git;
pub mod host_keys;
pub mod interlock;
pub mod lane_process;
pub mod pairing;
pub mod peer_lane;
pub mod peer_router;
pub mod policy;
pub mod promotion;
mod push;
pub mod quarantine;
pub mod read_auth;
pub mod refresh;
pub mod remote_command;
pub mod service;
pub mod transport;
pub mod vault;
pub mod worktree_pool;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use rusqlite::{Connection, params};
use tokio::sync::watch;
use tokio_stream::Stream;
use tokio_stream::wrappers::WatchStream;
use tonic::Status;
use zeroize::Zeroizing;

use crate::daemon::{Actor, PeerTransport};
use crate::error::{DaemonError, Rejection, issue};
use crate::storage::Tx;
use crate::{Io, v1};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Locality {
    Local,
    Remote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Transport {
    Uds,
    Loopback,
    Tls,
    MeshNoise,
    CoordNoise,
    /// Plaintext TCP on a non-loopback address; only reachable under `dev-insecure-plaintext`.
    Plaintext,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelBinding {
    Unbound,
    TlsExporter([u8; 32]),
    Noise([u8; 32]),
}

impl ChannelBinding {
    pub fn hash(&self) -> Option<&[u8; 32]> {
        match self {
            Self::Unbound => None,
            Self::TlsExporter(hash) | Self::Noise(hash) => Some(hash),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshPeer {
    pub env_id: String,
    pub noise_static: [u8; 32],
}

impl MeshPeer {
    pub fn device_id(&self) -> String {
        format!("{PEER_DEVICE_PREFIX}{}", self.env_id)
    }
}

pub const PEER_DEVICE_PREFIX: &str = "peer:";

/// Per-connection facts, built once when the connection is accepted (S1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnCtx {
    pub locality: Locality,
    pub transport: Transport,
    pub binding: ChannelBinding,
    pub mesh_peer: Option<MeshPeer>,
    pub device_static: Option<[u8; 32]>,
}

impl ConnCtx {
    pub fn from_peer_transport(peer: PeerTransport) -> Self {
        let (locality, transport) = match peer {
            PeerTransport::UnixSocket => (Locality::Local, Transport::Uds),
            PeerTransport::LoopbackTcp | PeerTransport::InProcess => {
                (Locality::Local, Transport::Loopback)
            }
            PeerTransport::RemoteTcp => (Locality::Remote, Transport::Plaintext),
        };
        Self {
            locality,
            transport,
            binding: ChannelBinding::Unbound,
            mesh_peer: None,
            device_static: None,
        }
    }

    pub fn is_owner_channel(&self) -> bool {
        matches!(self.transport, Transport::Uds | Transport::Loopback)
    }
}

/// The connection context of a request: the transport-inserted extension, else derived from the socket.
pub fn conn_ctx<T>(request: &tonic::Request<T>) -> ConnCtx {
    crate::server::conn_ctx(request)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    Read,
    Write,
    Answer,
    Logs,
    Forward,
    CredentialsRead,
}

impl Scope {
    pub const ALL: [Scope; 6] = [
        Scope::Read,
        Scope::Write,
        Scope::Answer,
        Scope::Logs,
        Scope::Forward,
        Scope::CredentialsRead,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Scope::Read => "read",
            Scope::Write => "write",
            Scope::Answer => "answer",
            Scope::Logs => "logs",
            Scope::Forward => "forward",
            Scope::CredentialsRead => "credentials:read",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|scope| scope.as_str() == raw)
    }

    const fn bit(self) -> u8 {
        1 << self as u8
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScopeSet(u8);

impl ScopeSet {
    pub fn of(scopes: &[Scope]) -> Self {
        Self(scopes.iter().fold(0, |bits, scope| bits | scope.bit()))
    }

    pub const fn contains(self, scope: Scope) -> bool {
        self.0 & scope.bit() != 0
    }

    /// Unknown scope names are refused rather than dropped, so a stored row never silently narrows.
    pub fn from_json(raw: &str) -> Result<Self, DaemonError> {
        let names: Vec<String> = serde_json::from_str(raw)?;
        let scopes = names
            .iter()
            .map(|name| {
                Scope::parse(name)
                    .ok_or_else(|| DaemonError::Invalid(format!("unknown device scope {name:?}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::of(&scopes))
    }

    pub fn to_json(self) -> String {
        let names: Vec<&str> = Scope::ALL
            .into_iter()
            .filter(|scope| self.contains(*scope))
            .map(Scope::as_str)
            .collect();
        serde_json::to_string(&names).unwrap_or_else(|_| "[]".to_owned())
    }
}

/// A `device_keys` row: a device paired with a cert issued by this environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceGrant {
    pub device_id: String,
    pub principal_id: String,
    pub ed25519_pub: [u8; 32],
    pub x25519_pub: [u8; 32],
    pub scopes: ScopeSet,
    pub revoked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostIdentity {
    pub env_id: String,
    pub ed25519_pub: [u8; 32],
    pub noise_x25519_pub: [u8; 32],
    pub sealing_x25519_pub: [u8; 32],
}

macro_rules! sql_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $text:literal,)* }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name { $($variant,)* }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant,)*];

            pub const fn as_str(self) -> &'static str {
                match self { $($name::$variant => $text,)* }
            }

            pub fn parse(raw: &str) -> Option<Self> {
                match raw { $($text => Some($name::$variant),)* _ => None }
            }
        }
    };
}

sql_enum!(
    /// `remote_dispatches.state` on the origin.
    DispatchState {
        Staging => "staging",
        Dispatched => "dispatched",
        Running => "running",
        Completing => "completing",
        CancelRequested => "cancel_requested",
        PendingCredentialExpiry => "pending_credential_expiry",
        DispatchOrphanedOnOfflinePeer => "dispatch_orphaned_on_offline_peer",
        Completed => "completed",
        NoChange => "no_change",
        Cancelled => "cancelled",
        Failed => "failed",
    }
);

impl DispatchState {
    /// The states S8 `dispatch_active` treats as owning the lane.
    pub const ACTIVE: [DispatchState; 6] = [
        DispatchState::Staging,
        DispatchState::Dispatched,
        DispatchState::Running,
        DispatchState::Completing,
        DispatchState::CancelRequested,
        DispatchState::PendingCredentialExpiry,
    ];

    pub fn is_active(self) -> bool {
        Self::ACTIVE.contains(&self)
    }
}

sql_enum!(
    PromotionState {
        None => "none",
        Reserved => "reserved",
        Committed => "committed",
        RolledBack => "rolled_back",
    }
);

sql_enum!(
    QuarantineState {
        Receiving => "receiving",
        Verified => "verified",
        ImportedUnreferenced => "imported_unreferenced",
        Staged => "staged",
        Failed => "failed",
    }
);

sql_enum!(
    QuarantineDirection {
        PeerReceive => "peer_receive",
        OriginReturn => "origin_return",
    }
);

sql_enum!(
    DispatchCredentialKind {
        Proxy => "proxy",
        Lease => "lease",
        Provider => "provider",
    }
);

sql_enum!(
    CredentialAccountState {
        Active => "active",
        Draining => "draining",
        Purged => "purged",
        AwaitingReauth => "awaiting_reauth",
        Disconnected => "disconnected",
    }
);

sql_enum!(
    /// `*_proc_state`: a `spawning` or `gated` row proves no command ever ran (S7).
    ProcState {
        Spawning => "spawning",
        Gated => "gated",
        Running => "running",
        Exited => "exited",
    }
);

/// A sandboxed process: only `cgroup.events populated 0` or a changed `boot_id` proves its exit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcIdentity {
    pub cgroup_path: PathBuf,
    pub shim_pid: Option<i32>,
    pub start_identity: Option<String>,
    pub boot_id: String,
    pub state: ProcState,
    pub exited_at_ms: Option<i64>,
}

/// Monotonic-across-suspend and wall-clock deadlines (S7); the production impl is timerfd-backed.
pub trait BootClock: Send + Sync {
    fn now_ms(&self) -> i64;
    fn boot_id(&self) -> String;
    /// Time since boot on `CLOCK_BOOTTIME`: it counts suspend, and setting the wall clock does not move it.
    fn boottime(&self) -> Duration;
    /// Resolves once `after` has elapsed on `CLOCK_BOOTTIME`, counting time spent suspended.
    fn boottime_deadline(&self, after: Duration) -> Io<'_, Result<(), DaemonError>>;
    /// Resolves once wall-clock time reaches `at_ms`, including across clock steps.
    fn realtime_deadline(&self, at_ms: i64) -> Io<'_, Result<(), DaemonError>>;
}

/// Host secret storage; `get` after a confirmed `delete` must return `None` (S9).
pub trait SecretVault: Send + Sync {
    fn put<'a>(&'a self, key: &'a str, secret: &'a [u8]) -> Io<'a, Result<(), DaemonError>>;
    fn get<'a>(&'a self, key: &'a str) -> Io<'a, Result<Option<Zeroizing<Vec<u8>>>, DaemonError>>;
    fn delete<'a>(&'a self, key: &'a str) -> Io<'a, Result<(), DaemonError>>;
}

#[derive(Debug)]
pub struct TokenGrant {
    pub access_token: Zeroizing<Vec<u8>>,
    pub refresh_token: Option<Zeroizing<Vec<u8>>>,
    pub expires_at_ms: i64,
}

#[derive(Debug, thiserror::Error)]
pub enum TokenEndpointError {
    #[error("refresh token rejected (invalid_grant)")]
    InvalidGrant,
    #[error("token endpoint unavailable: {0}")]
    Unavailable(String),
}

/// The provider's OAuth token endpoint.
pub trait TokenEndpoint: Send + Sync {
    fn refresh<'a>(
        &'a self,
        account_key: &'a str,
        refresh_token: &'a [u8],
    ) -> Io<'a, Result<TokenGrant, TokenEndpointError>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneLaunch {
    pub dispatch_id: String,
    pub origin_env_id: String,
    pub agent_id: String,
    pub worktree_path: PathBuf,
    pub trust_profile: String,
}

/// Builds the contained launch spec for a peer lane (D11); B0 runs it under a per-run cgroup.
pub trait RemoteLaneRunner: Send + Sync {
    fn launch_spec(
        &self,
        launch: &LaneLaunch,
    ) -> Result<crate::containment::WorkerSandboxSpec, DaemonError>;
}

/// Hands brokered access tokens to consumers; only `LeaseStore::checkout` may back it (S9).
pub trait BrokeredTokenSource: Send + Sync {
    fn access_token<'a>(
        &'a self,
        account_key: &'a str,
        purpose: &'a str,
    ) -> Io<'a, Result<Zeroizing<Vec<u8>>, DaemonError>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerPin {
    pub env_id: String,
    pub ed25519_pub: [u8; 32],
    pub noise_x25519_pub: [u8; 32],
    pub sealing_x25519_pub: [u8; 32],
    pub revoked: bool,
}

/// A committed change to authorization state, applied by the writer after commit (S1/S5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeshEffect {
    Grant(DeviceGrant),
    DeviceRevoked(String),
    Pin(PeerPin),
    PeerRevoked(String),
}

#[derive(Default)]
struct Registry {
    grants: HashMap<String, Arc<DeviceGrant>>,
    grant_by_static: HashMap<[u8; 32], String>,
    pins: HashMap<String, PeerPin>,
}

impl Registry {
    fn put_grant(&mut self, grant: DeviceGrant) -> bool {
        let previous = self.grants.get(&grant.device_id).cloned();
        if previous.as_deref() == Some(&grant) {
            return false;
        }
        if let Some(previous) = previous {
            self.grant_by_static.remove(&previous.x25519_pub);
        }
        self.grant_by_static
            .insert(grant.x25519_pub, grant.device_id.clone());
        self.grants.insert(grant.device_id.clone(), Arc::new(grant));
        true
    }

    fn put_pin(&mut self, pin: PeerPin) -> bool {
        let changed = self.pins.get(&pin.env_id) != Some(&pin);
        self.pins.insert(pin.env_id.clone(), pin);
        changed
    }
}

struct RuntimeInner {
    registry: RwLock<Registry>,
    epochs: Mutex<HashMap<String, watch::Sender<u64>>>,
    clock: Arc<dyn BootClock>,
    /// The running Mode 2 tunnel's push worker inbox; weak, so it never outlives its `CoordTunnel`.
    coord_push: RwLock<Option<std::sync::Weak<coord_tunnel::CoordPushBridge>>>,
    #[cfg(any(test, feature = "mesh-test-hooks"))]
    failpoints: failpoint::Failpoints,
}

/// Device grants and peer pins mirrored from committed rows, plus per-device authorization epochs.
#[derive(Clone)]
pub struct MeshRuntime {
    inner: Arc<RuntimeInner>,
}

impl Default for MeshRuntime {
    fn default() -> Self {
        Self::new(Arc::new(clock::SystemBootClock))
    }
}

impl MeshRuntime {
    pub fn new(clock: Arc<dyn BootClock>) -> Self {
        Self {
            inner: Arc::new(RuntimeInner {
                registry: RwLock::new(Registry::default()),
                epochs: Mutex::new(HashMap::new()),
                clock,
                coord_push: RwLock::new(None),
                #[cfg(any(test, feature = "mesh-test-hooks"))]
                failpoints: failpoint::Failpoints::default(),
            }),
        }
    }

    pub fn clock(&self) -> &Arc<dyn BootClock> {
        &self.inner.clock
    }

    /// Set by a running Mode 2 tunnel, cleared when it stops.
    pub fn set_coord_push(&self, push: Option<std::sync::Weak<coord_tunnel::CoordPushBridge>>) {
        *self.inner.coord_push.write() = push;
    }

    pub fn coord_push(&self) -> Option<Arc<coord_tunnel::CoordPushBridge>> {
        self.inner.coord_push.read().as_ref()?.upgrade()
    }

    /// Asks the running tunnel to reconcile its push registrations; false when none is running.
    pub fn notify_push_tokens_changed(&self, force: bool) -> bool {
        self.coord_push()
            .is_some_and(|push| push.send(coord_tunnel::PushCommand::SyncRegistrations { force }))
    }

    /// Asks the running tunnel to send a wakeup; false when none is running.
    pub fn trigger_push_wake(&self, kind: coord_tunnel::WakeKind) -> bool {
        self.coord_push()
            .is_some_and(|push| push.send(coord_tunnel::PushCommand::Wake(kind)))
    }

    #[cfg(any(test, feature = "mesh-test-hooks"))]
    pub fn failpoints(&self) -> &failpoint::Failpoints {
        &self.inner.failpoints
    }

    pub fn device_grant(&self, device_id: &str) -> Option<Arc<DeviceGrant>> {
        self.inner.registry.read().grants.get(device_id).cloned()
    }

    pub fn device_by_static(&self, x25519_pub: &[u8; 32]) -> Option<Arc<DeviceGrant>> {
        let registry = self.inner.registry.read();
        let device_id = registry.grant_by_static.get(x25519_pub)?;
        registry.grants.get(device_id).cloned()
    }

    /// The peer's IK static must still match its unrevoked pin.
    pub fn is_live_peer(&self, peer: &MeshPeer) -> bool {
        self.inner
            .registry
            .read()
            .pins
            .get(&peer.env_id)
            .is_some_and(|pin| !pin.revoked && pin.noise_x25519_pub == peer.noise_static)
    }

    /// The unrevoked peer pinned to an IK static; `None` when absent or claimed by more than one pin.
    pub fn peer_by_static(&self, noise_static: &[u8; 32]) -> Option<MeshPeer> {
        let registry = self.inner.registry.read();
        let mut live = registry
            .pins
            .values()
            .filter(|pin| !pin.revoked && pin.noise_x25519_pub == *noise_static);
        let pin = live.next()?;
        if live.next().is_some() {
            return None;
        }
        Some(MeshPeer {
            env_id: pin.env_id.clone(),
            noise_static: *noise_static,
        })
    }

    /// Writer-only: called after commit and before the projection lock is released.
    pub(crate) fn apply_all(&self, effects: impl Iterator<Item = MeshEffect>) {
        for effect in effects {
            let device_revoked = matches!(effect, MeshEffect::DeviceRevoked(_));
            let bumped = {
                let mut registry = self.inner.registry.write();
                match effect {
                    MeshEffect::Grant(grant) => {
                        let device_id = grant.device_id.clone();
                        registry.put_grant(grant).then_some(device_id)
                    }
                    MeshEffect::DeviceRevoked(device_id) => {
                        if let Some(grant) = registry.grants.get(&device_id) {
                            let revoked = DeviceGrant {
                                revoked: true,
                                ..(**grant).clone()
                            };
                            registry.put_grant(revoked);
                        }
                        Some(device_id)
                    }
                    MeshEffect::Pin(pin) => {
                        let device_id = format!("{PEER_DEVICE_PREFIX}{}", pin.env_id);
                        registry.put_pin(pin).then_some(device_id)
                    }
                    MeshEffect::PeerRevoked(env_id) => {
                        if let Some(pin) = registry.pins.get_mut(&env_id) {
                            pin.revoked = true;
                        }
                        Some(format!("{PEER_DEVICE_PREFIX}{env_id}"))
                    }
                }
            };
            if let Some(device_id) = bumped {
                self.bump_authz_epoch(&device_id);
            }
            if device_revoked {
                self.notify_push_tokens_changed(false);
            }
        }
    }

    /// Applies one effect without a transaction; tests only.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn apply_for_test(&self, effect: MeshEffect) {
        self.apply_all(std::iter::once(effect));
    }

    /// Subscribe before admission so a revoke committed in between still reaches the stream.
    pub fn subscribe_authz(&self, device_id: &str) -> watch::Receiver<u64> {
        self.inner
            .epochs
            .lock()
            .entry(device_id.to_owned())
            .or_insert_with(|| watch::channel(0).0)
            .subscribe()
    }

    pub fn authz_epoch(&self, device_id: &str) -> u64 {
        self.inner
            .epochs
            .lock()
            .get(device_id)
            .map_or(0, |epoch| *epoch.borrow())
    }

    /// Revoke, downgrade, unlink and grant revoke all bump; open streams end on the next poll.
    pub fn bump_authz_epoch(&self, device_id: &str) {
        self.inner
            .epochs
            .lock()
            .entry(device_id.to_owned())
            .or_insert_with(|| watch::channel(0).0)
            .send_modify(|epoch| *epoch += 1);
    }
}

struct Slots {
    host_keys: RwLock<Option<Arc<host_keys::HostKeys>>>,
    credentials: RwLock<Option<Arc<credentials::LeaseStore>>>,
    peer_lanes: RwLock<Option<Arc<peer_lane::PeerLanes>>>,
    pairing: pairing::PairingTable,
    peer_router: peer_router::PeerRouter,
    /// The running Mode 2 tunnel's dialer; weak, so it never outlives its `CoordTunnel`.
    coord_dialer: RwLock<Option<std::sync::Weak<coord_tunnel::RelayDialer>>>,
}

/// The [`MeshRuntime`] plus the services installed on it; hand out [`MeshHost::runtime`] where only authorization state is needed.
#[derive(Clone)]
pub struct MeshHost {
    runtime: MeshRuntime,
    slots: Arc<Slots>,
}

impl Default for MeshHost {
    fn default() -> Self {
        Self::new(Arc::new(clock::SystemBootClock))
    }
}

impl std::ops::Deref for MeshHost {
    type Target = MeshRuntime;

    fn deref(&self) -> &MeshRuntime {
        &self.runtime
    }
}

impl MeshHost {
    pub fn new(clock: Arc<dyn BootClock>) -> Self {
        Self {
            runtime: MeshRuntime::new(clock),
            slots: Arc::new(Slots {
                host_keys: RwLock::new(None),
                credentials: RwLock::new(None),
                peer_lanes: RwLock::new(None),
                pairing: pairing::PairingTable::new(),
                peer_router: peer_router::PeerRouter::new(),
                coord_dialer: RwLock::new(None),
            }),
        }
    }

    pub fn runtime(&self) -> &MeshRuntime {
        &self.runtime
    }

    /// Installs the host identity once per process; a second install is refused.
    pub fn install_host_keys(&self, keys: Arc<host_keys::HostKeys>) -> Result<(), DaemonError> {
        let mut slot = self.slots.host_keys.write();
        if slot.is_some() {
            return Err(DaemonError::Invalid(
                "host keys are already installed".into(),
            ));
        }
        *slot = Some(keys);
        Ok(())
    }

    /// The current host identity snapshot; a leaf rotation swaps it, so never hold it as "the" served leaf.
    pub fn host_keys(&self) -> Option<Arc<host_keys::HostKeys>> {
        self.slots.host_keys.read().clone()
    }

    /// Leaf rotation only (Announce/Switch/Finalize); the identity keys inside must not change.
    pub(crate) fn replace_host_keys(&self, keys: Arc<host_keys::HostKeys>) {
        *self.slots.host_keys.write() = Some(keys);
    }

    /// Installs the S9 lease store once (at boot); credential RPCs refuse until then.
    pub fn install_credentials(
        &self,
        store: Arc<credentials::LeaseStore>,
    ) -> Result<(), DaemonError> {
        let mut slot = self.slots.credentials.write();
        if slot.is_some() {
            return Err(DaemonError::Invalid(
                "credential store is already installed".into(),
            ));
        }
        *slot = Some(store);
        Ok(())
    }

    /// Gates swap the boot store for one wired to fakes (token endpoint, in-process peers).
    #[cfg(any(test, feature = "mesh-test-hooks"))]
    pub fn replace_credentials(&self, store: Arc<credentials::LeaseStore>) {
        *self.slots.credentials.write() = Some(store);
    }

    pub fn credentials(&self) -> Option<Arc<credentials::LeaseStore>> {
        self.slots.credentials.read().clone()
    }

    /// Installs the peer-lane host once (`--mesh-lanes` or an in-process gate); `StartRemoteLane` refuses until then.
    pub fn install_peer_lanes(&self, lanes: Arc<peer_lane::PeerLanes>) -> Result<(), DaemonError> {
        let mut slot = self.slots.peer_lanes.write();
        if slot.is_some() {
            return Err(DaemonError::Invalid(
                "peer lanes are already installed".into(),
            ));
        }
        *slot = Some(lanes);
        Ok(())
    }

    pub fn peer_lanes(&self) -> Option<Arc<peer_lane::PeerLanes>> {
        self.slots.peer_lanes.read().clone()
    }

    pub fn peer_router(&self) -> &peer_router::PeerRouter {
        &self.slots.peer_router
    }

    pub fn pairing(&self) -> &pairing::PairingTable {
        &self.slots.pairing
    }

    /// Set by a running Mode 2 tunnel, cleared when it stops.
    pub fn set_coord_dialer(&self, dialer: Option<std::sync::Weak<coord_tunnel::RelayDialer>>) {
        *self.slots.coord_dialer.write() = dialer;
    }

    pub fn coord_dialer(&self) -> Option<Arc<coord_tunnel::RelayDialer>> {
        self.slots.coord_dialer.read().as_ref()?.upgrade()
    }
}

/// The actor of a Noise connection, from its verified remote static; `None` for other transports.
pub fn connection_actor(runtime: &MeshRuntime, ctx: &ConnCtx) -> Option<Result<Actor, Status>> {
    if !matches!(ctx.transport, Transport::MeshNoise | Transport::CoordNoise) {
        return None;
    }
    let denied = || Status::unauthenticated("mesh static key is not pinned");
    Some(match (&ctx.mesh_peer, ctx.device_static) {
        (Some(peer), None) if runtime.is_live_peer(peer) => {
            Ok(Actor::device(peer.device_id(), peer.device_id()))
        }
        (None, Some(device_static)) if ctx.transport == Transport::CoordNoise => runtime
            .device_by_static(&device_static)
            .filter(|grant| !grant.revoked)
            .map(|grant| Actor::device(grant.principal_id.clone(), grant.device_id.clone()))
            .ok_or_else(denied),
        _ => Err(denied()),
    })
}

/// Ends a response stream with `PERMISSION_DENIED`, dropping buffered frames, once its authz epoch moves.
pub struct Revocable<S> {
    inner: Option<S>,
    changes: WatchStream<u64>,
}

pub fn revocable<S>(authz: watch::Receiver<u64>, inner: S) -> Revocable<S> {
    Revocable {
        inner: Some(inner),
        changes: WatchStream::from_changes(authz),
    }
}

impl<S, T> Stream for Revocable<S>
where
    S: Stream<Item = Result<T, Status>> + Unpin,
{
    type Item = Result<T, Status>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let Some(inner) = this.inner.as_mut() else {
            return Poll::Ready(None);
        };
        if let Poll::Ready(Some(_)) = Pin::new(&mut this.changes).poll_next(cx) {
            this.inner = None;
            return Poll::Ready(Some(Err(Status::permission_denied(
                "device revoked or its authorization changed; resubscribe",
            ))));
        }
        Pin::new(inner).poll_next(cx)
    }
}

fn sql_issue(_: rusqlite::Error) -> Rejection {
    issue(v1::IssueCode::Unsupported)
}

fn key32(bytes: Vec<u8>) -> Result<[u8; 32], Rejection> {
    bytes
        .try_into()
        .map_err(|_| issue(v1::IssueCode::InvalidArgument))
}

/// Inserts exactly one `device_keys` row; `false` means the device id already exists.
pub fn insert_device_key(
    tx: &mut Tx,
    grant: &DeviceGrant,
    cert: &[u8],
    issued_at_ms: i64,
) -> Result<bool, Rejection> {
    let inserted = tx
        .sql()
        .execute(
            "INSERT OR IGNORE INTO device_keys
               (device_id, principal_id, ed25519_pub, x25519_pub, cert, scopes_json, issued_at, revoked)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                grant.device_id,
                grant.principal_id,
                grant.ed25519_pub,
                grant.x25519_pub,
                cert,
                grant.scopes.to_json(),
                issued_at_ms,
                grant.revoked
            ],
        )
        .map_err(sql_issue)?
        == 1;
    if inserted {
        tx.after_commit(MeshEffect::Grant(grant.clone()));
    }
    Ok(inserted)
}

/// Revokes the device's mesh grant in the caller's transaction; legacy devices just bump their epoch.
pub fn revoke_device_key(tx: &mut Tx, device_id: &str) -> Result<(), Rejection> {
    tx.sql()
        .execute(
            "UPDATE device_keys SET revoked = 1 WHERE device_id = ?1",
            params![device_id],
        )
        .map_err(sql_issue)?;
    tx.sql()
        .execute(
            "DELETE FROM push_tokens WHERE device_id = ?1",
            params![device_id],
        )
        .map_err(sql_issue)?;
    read_auth::evict_device(tx.sql(), device_id).map_err(sql_issue)?;
    tx.after_commit(MeshEffect::DeviceRevoked(device_id.to_owned()));
    Ok(())
}

pub fn pin_peer(tx: &mut Tx, pin: &PeerPin, linked_at_ms: i64) -> Result<(), Rejection> {
    tx.sql()
        .execute(
            "INSERT INTO mesh_peer_pins
               (env_id, ed25519_pub, noise_x25519_pub, sealing_x25519_pub, linked_at, revoked)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (env_id) DO UPDATE SET ed25519_pub = excluded.ed25519_pub,
               noise_x25519_pub = excluded.noise_x25519_pub,
               sealing_x25519_pub = excluded.sealing_x25519_pub,
               linked_at = excluded.linked_at, revoked = excluded.revoked",
            params![
                pin.env_id,
                pin.ed25519_pub,
                pin.noise_x25519_pub,
                pin.sealing_x25519_pub,
                linked_at_ms,
                pin.revoked
            ],
        )
        .map_err(sql_issue)?;
    tx.after_commit(MeshEffect::Pin(pin.clone()));
    Ok(())
}

pub fn revoke_peer_pin(tx: &mut Tx, env_id: &str) -> Result<(), Rejection> {
    tx.sql()
        .execute(
            "UPDATE mesh_peer_pins SET revoked = 1 WHERE env_id = ?1",
            params![env_id],
        )
        .map_err(sql_issue)?;
    read_auth::evict_peer(tx.sql(), env_id).map_err(sql_issue)?;
    tx.after_commit(MeshEffect::PeerRevoked(env_id.to_owned()));
    Ok(())
}

/// S9 activation on the successor: one proof activates exactly one host, once.
pub struct Activation<'a> {
    pub account_key: &'a str,
    pub self_env_id: &'a str,
    /// The old owner the proof names; the CAS only moves an account this host recorded under it.
    pub old_owner_env_id: &'a str,
    pub transfer_id: &'a str,
    pub old_epoch: u64,
    pub updated_at_ms: i64,
}

/// The expected-epoch CAS; `Ok(false)` is a replay or a stale proof.
pub fn activate_credential_owner(
    sql: &rusqlite::Connection,
    activation: &Activation,
) -> Result<bool, rusqlite::Error> {
    let new_epoch = activation.old_epoch + 1;
    sql.execute(
        "UPDATE credential_accounts
         SET owner_env_id = ?1, owner_epoch = ?2, state = 'awaiting_reauth', transfer_id = ?3,
             activated_transfer_id = ?3, successor_env_id = NULL, updated_at_ms = ?4
         WHERE account_key = ?5 AND owner_env_id = ?7 AND owner_epoch = ?6
           AND transfer_id IS NOT ?3",
        params![
            activation.self_env_id,
            new_epoch as i64,
            activation.transfer_id,
            activation.updated_at_ms,
            activation.account_key,
            activation.old_epoch as i64,
            activation.old_owner_env_id
        ],
    )
    .map(|rows| rows == 1)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootReport {
    pub device_grants: usize,
    pub peer_pins: usize,
    pub reserved_promotions: Vec<String>,
}

fn load_registry(sql: &rusqlite::Connection) -> Result<Registry, Rejection> {
    let mut registry = Registry::default();
    let mut stmt = sql
        .prepare(
            "SELECT device_id, principal_id, ed25519_pub, x25519_pub, scopes_json, revoked
             FROM device_keys",
        )
        .map_err(sql_issue)?;
    type GrantRow = (String, String, Vec<u8>, Vec<u8>, String, bool);
    let grants = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .map_err(sql_issue)?
        .collect::<Result<Vec<GrantRow>, _>>()
        .map_err(sql_issue)?;
    for (device_id, principal_id, ed25519_pub, x25519_pub, scopes_json, revoked) in grants {
        let scopes =
            ScopeSet::from_json(&scopes_json).map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
        registry.put_grant(DeviceGrant {
            device_id,
            principal_id,
            ed25519_pub: key32(ed25519_pub)?,
            x25519_pub: key32(x25519_pub)?,
            scopes,
            revoked,
        });
    }
    let mut stmt = sql
        .prepare(
            "SELECT env_id, ed25519_pub, noise_x25519_pub, sealing_x25519_pub, revoked
             FROM mesh_peer_pins",
        )
        .map_err(sql_issue)?;
    type PinRow = (String, Vec<u8>, Vec<u8>, Vec<u8>, bool);
    let pins = stmt
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .map_err(sql_issue)?
        .collect::<Result<Vec<PinRow>, _>>()
        .map_err(sql_issue)?;
    for (env_id, ed25519_pub, noise, sealing, revoked) in pins {
        registry.put_pin(PeerPin {
            env_id,
            ed25519_pub: key32(ed25519_pub)?,
            noise_x25519_pub: key32(noise)?,
            sealing_x25519_pub: key32(sealing)?,
            revoked,
        });
    }
    Ok(registry)
}

/// Mirrors grants and pins into the runtime and lists reserved promotions B6 must settle (S7/S8).
pub fn boot_reconcile(tx: &mut Tx, runtime: &MeshRuntime) -> Result<BootReport, Rejection> {
    let registry = load_registry(tx.sql())?;
    let device_grants = registry.grants.len();
    let peer_pins = registry.pins.len();
    *runtime.inner.registry.write() = registry;
    let reserved_promotions = tx
        .sql()
        .prepare(
            "SELECT dispatch_id FROM remote_dispatches WHERE promotion_state = ?1 ORDER BY dispatch_id",
        )
        .and_then(|mut stmt| {
            stmt.query_map(params![PromotionState::Reserved.as_str()], |row| row.get(0))?
                .collect::<Result<Vec<String>, _>>()
        })
        .map_err(sql_issue)?;
    Ok(BootReport {
        device_grants,
        peer_pins,
        reserved_promotions,
    })
}

// Defined outside the cfg-gated `failpoint` module so release builds resolve `crate::failpoint!` as a no-op.
#[macro_export]
macro_rules! failpoint {
    ($runtime:expr, $point:expr) => {{
        #[cfg(any(test, feature = "mesh-test-hooks"))]
        {
            $runtime.failpoints().hit_blocking($point)
        }
        #[cfg(not(any(test, feature = "mesh-test-hooks")))]
        {
            Ok::<(), $crate::error::DaemonError>(())
        }
    }};
}

#[macro_export]
macro_rules! failpoint_async {
    ($runtime:expr, $point:expr) => {{
        #[cfg(any(test, feature = "mesh-test-hooks"))]
        {
            $runtime.failpoints().hit($point).await
        }
        #[cfg(not(any(test, feature = "mesh-test-hooks")))]
        {
            Ok::<(), $crate::error::DaemonError>(())
        }
    }};
}

/// Evicts every cached grant row of a device; run in the revoke, downgrade or grant-revoke transaction.
pub fn evict_device(sql: &Connection, device_id: &str) -> rusqlite::Result<usize> {
    sql.prepare_cached("DELETE FROM peer_snapshot_cache WHERE device_id = ?1")?
        .execute(params![device_id])
}

/// Evicts every cached row served by a peer; run in the unlink transaction.
pub fn evict_peer(sql: &Connection, peer_env_id: &str) -> rusqlite::Result<usize> {
    sql.prepare_cached("DELETE FROM peer_snapshot_cache WHERE peer_env_id = ?1")?
        .execute(params![peer_env_id])
}

/// What tonic attaches to every request on a TLS or Noise connection: its `ConnCtx` and real peer.
#[derive(Debug, Clone)]
pub struct MeshConnectInfo {
    pub ctx: ConnCtx,
    pub remote_addr: Option<SocketAddr>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant() -> DeviceGrant {
        DeviceGrant {
            device_id: "phone".into(),
            principal_id: "owner".into(),
            ed25519_pub: [1; 32],
            x25519_pub: [2; 32],
            scopes: ScopeSet::of(&[Scope::Read, Scope::Write]),
            revoked: false,
        }
    }

    #[test]
    fn scope_set_round_trips_and_refuses_unknown_names() {
        let set = ScopeSet::of(&[Scope::Read, Scope::CredentialsRead]);
        assert_eq!(set.to_json(), r#"["read","credentials:read"]"#);
        assert_eq!(ScopeSet::from_json(&set.to_json()).expect("parse"), set);
        assert!(!set.contains(Scope::Write));
        assert!(ScopeSet::from_json(r#"["read","admin"]"#).is_err());
    }

    #[test]
    fn effects_bump_epoch_only_on_change_and_revoke_ends_streams() {
        let runtime = MeshRuntime::new(Arc::new(clock::FakeBootClock::new(0)));
        let mut rx = runtime.subscribe_authz("phone");
        runtime.apply_all([MeshEffect::Grant(grant()), MeshEffect::Grant(grant())].into_iter());
        assert_eq!(runtime.authz_epoch("phone"), 1);
        assert!(rx.has_changed().expect("open"));
        rx.mark_unchanged();
        runtime.apply_all(std::iter::once(MeshEffect::DeviceRevoked("phone".into())));
        assert!(rx.has_changed().expect("open"));
        assert!(runtime.device_grant("phone").expect("grant").revoked);
        assert!(
            runtime
                .device_by_static(&[2; 32])
                .expect("by static")
                .revoked
        );
    }

    #[test]
    fn peer_by_static_returns_only_a_unique_unrevoked_pin() {
        let runtime = MeshRuntime::new(Arc::new(clock::FakeBootClock::new(0)));
        let pin = |env_id: &str| PeerPin {
            env_id: env_id.into(),
            ed25519_pub: [1; 32],
            noise_x25519_pub: [9; 32],
            sealing_x25519_pub: [3; 32],
            revoked: false,
        };
        assert_eq!(runtime.peer_by_static(&[9; 32]), None);
        runtime.apply_all(std::iter::once(MeshEffect::Pin(pin("env-b"))));
        let peer = runtime.peer_by_static(&[9; 32]).expect("pinned");
        assert_eq!(peer.env_id, "env-b");
        assert!(runtime.is_live_peer(&peer));
        assert_eq!(runtime.peer_by_static(&[8; 32]), None);
        runtime.apply_all(std::iter::once(MeshEffect::Pin(pin("env-c"))));
        assert_eq!(
            runtime.peer_by_static(&[9; 32]),
            None,
            "ambiguous static is denied"
        );
        runtime.apply_all(std::iter::once(MeshEffect::PeerRevoked("env-c".into())));
        assert_eq!(
            runtime.peer_by_static(&[9; 32]).expect("unique").env_id,
            "env-b"
        );
        runtime.apply_all(std::iter::once(MeshEffect::PeerRevoked("env-b".into())));
        assert_eq!(
            runtime.peer_by_static(&[9; 32]),
            None,
            "revoked pin is denied"
        );
    }

    #[test]
    fn connection_actor_comes_from_live_pins_only() {
        let runtime = MeshRuntime::new(Arc::new(clock::FakeBootClock::new(0)));
        let peer = MeshPeer {
            env_id: "env-b".into(),
            noise_static: [9; 32],
        };
        let ctx = ConnCtx {
            mesh_peer: Some(peer.clone()),
            ..ConnCtx::from_peer_transport(PeerTransport::RemoteTcp)
        };
        assert!(
            connection_actor(&runtime, &ctx).is_none(),
            "plaintext is not a Noise transport"
        );
        let mesh = ConnCtx {
            transport: Transport::MeshNoise,
            ..ctx
        };
        assert!(connection_actor(&runtime, &mesh).expect("noise").is_err());
        let pin = PeerPin {
            env_id: "env-b".into(),
            ed25519_pub: [1; 32],
            noise_x25519_pub: [9; 32],
            sealing_x25519_pub: [3; 32],
            revoked: false,
        };
        runtime.apply_for_test(MeshEffect::Pin(pin));
        let actor = connection_actor(&runtime, &mesh)
            .expect("noise")
            .expect("pinned");
        assert_eq!(actor.device, "peer:env-b");
        let rotated = ConnCtx {
            mesh_peer: Some(MeshPeer {
                noise_static: [8; 32],
                ..peer
            }),
            ..mesh.clone()
        };
        assert!(
            connection_actor(&runtime, &rotated)
                .expect("noise")
                .is_err()
        );
        runtime.apply_for_test(MeshEffect::PeerRevoked("env-b".into()));
        assert!(connection_actor(&runtime, &mesh).expect("noise").is_err());

        runtime.apply_for_test(MeshEffect::Grant(grant()));
        let coord = ConnCtx {
            transport: Transport::CoordNoise,
            mesh_peer: None,
            device_static: Some([2; 32]),
            ..mesh
        };
        let device = connection_actor(&runtime, &coord)
            .expect("noise")
            .expect("device");
        assert_eq!(
            (device.principal.as_str(), device.device.as_str()),
            ("owner", "phone")
        );
    }

    #[tokio::test]
    async fn revocable_stream_ends_on_epoch_change() {
        use tokio_stream::StreamExt;
        let runtime = MeshRuntime::new(Arc::new(clock::FakeBootClock::new(0)));
        let authz = runtime.subscribe_authz("phone");
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<u32, Status>>(4);
        let mut stream = revocable(authz, tokio_stream::wrappers::ReceiverStream::new(rx));
        tx.send(Ok(1)).await.expect("send");
        assert_eq!(stream.next().await.expect("frame").expect("ok"), 1);
        tx.send(Ok(2)).await.expect("send");
        runtime.bump_authz_epoch("phone");
        let denied = stream.next().await.expect("item").expect_err("revoked");
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        assert!(stream.next().await.is_none(), "buffered frame 2 is dropped");
    }
}
