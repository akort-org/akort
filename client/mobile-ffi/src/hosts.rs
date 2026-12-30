//! F4 · paired hosts: device keys, pairing confirmation, and the per-host Mode 1/2/3 route controls.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::net::{IpAddr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Weak};

use akort_client::mesh::{CoordPeer, DeviceKeys, MeshPins};
use akort_client::{
    BackendMode, ClientError, DeviceScope, DeviceSigner, DeviceStorage, GrpcTransport,
    PairingInput, PendingPair, RouteHop, RouteKind, Rpc, v1,
};
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::runtime::Runtime;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::outbox::{MobileDeviceStorage, write_atomic_private};
use crate::records::{MobileError, MobileOutboxEntry, MobilePairingFailure};
use crate::session::{MobileSession, build_runtime};

/// Platform-backed secret storage (iOS Keychain / Android Keystore) for device tokens and enrollment keys.
#[uniffi::export(callback_interface)]
pub trait SecureSecretStore: Send + Sync {
    fn get_secret(&self, key: String) -> Result<Option<String>, MobileError>;
    fn set_secret(&self, key: String, value: String) -> Result<(), MobileError>;
    fn delete_secret(&self, key: String) -> Result<(), MobileError>;
}

impl From<uniffi::UnexpectedUniFFICallbackError> for MobileError {
    fn from(error: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Storage {
            message: format!("secret store: {}", error.reason),
        }
    }
}

/// Process-local secret store for Rust unit and integration tests; zeroizes values on overwrite, delete, and drop.
#[derive(Default)]
pub struct InMemorySecretStore {
    secrets: Mutex<BTreeMap<String, Zeroizing<String>>>,
}

impl InMemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.secrets.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.secrets.lock().is_empty()
    }
}

impl SecureSecretStore for InMemorySecretStore {
    fn get_secret(&self, key: String) -> Result<Option<String>, MobileError> {
        Ok(self.secrets.lock().get(&key).map(|v| (**v).clone()))
    }

    fn set_secret(&self, key: String, value: String) -> Result<(), MobileError> {
        self.secrets.lock().insert(key, Zeroizing::new(value));
        Ok(())
    }

    fn delete_secret(&self, key: String) -> Result<(), MobileError> {
        self.secrets.lock().remove(&key);
        Ok(())
    }
}

impl SecureSecretStore for Arc<InMemorySecretStore> {
    fn get_secret(&self, key: String) -> Result<Option<String>, MobileError> {
        (**self).get_secret(key)
    }

    fn set_secret(&self, key: String, value: String) -> Result<(), MobileError> {
        (**self).set_secret(key, value)
    }

    fn delete_secret(&self, key: String) -> Result<(), MobileError> {
        (**self).delete_secret(key)
    }
}

/// How long a finished pairing waits for the user's confirmation before it is discarded.
const PENDING_TTL_MS: i64 = 5 * 60 * 1_000;
const MAX_PENDING: usize = 8;
const MAX_CIDRS: usize = 64;
const FINGERPRINT_BYTES: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
pub enum MobileRouteMode {
    /// Mode 1: Tailscale or direct TLS to the paired address. Always on.
    Direct,
    /// Mode 2: the opt-in coordination relay.
    Coordination,
    /// Mode 3: direct public IP behind a CIDR allowlist.
    DirectPublic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileRouteKind {
    DirectTls,
    MeshNoise,
    Coord,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileRouteHop {
    pub kind: MobileRouteKind,
    pub endpoint: String,
}

impl From<MobileRouteHop> for RouteHop {
    fn from(hop: MobileRouteHop) -> Self {
        Self {
            kind: match hop.kind {
                MobileRouteKind::DirectTls => RouteKind::DirectTls,
                MobileRouteKind::MeshNoise => RouteKind::MeshNoise,
                MobileRouteKind::Coord => RouteKind::Coord,
            },
            endpoint: hop.endpoint,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobileHostStatus {
    Ready,
    /// The host's TLS key changed without a signed rotation, or this device lost its enrollment keys; pair
    /// again to re-confirm it.
    ReconfirmRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileHostModes {
    /// `None` for a host reached only through the coordination server.
    pub direct_endpoint: Option<String>,
    pub coordination_url: Option<String>,
    pub public_endpoint: Option<String>,
    pub public_allowed_cidrs: Vec<String>,
    /// True when the allowlist contains `0.0.0.0/0` or `::/0`.
    pub public_allows_any_address: bool,
    /// The operator's route order over the enabled modes.
    pub order: Vec<MobileRouteMode>,
    /// `order` as hops, the route a connected session dials.
    pub hops: Vec<MobileRouteHop>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileHost {
    pub env_id: String,
    /// `None` for a host reached only through the coordination server.
    pub address: Option<String>,
    pub device_id: String,
    /// This device's enrollment key on the host, for the owner to match when revoking.
    pub device_fingerprint: String,
    pub origin_fingerprint: String,
    pub spki_fingerprint: Option<String>,
    pub scopes: Vec<String>,
    pub paired_at_ms: i64,
    pub status: MobileHostStatus,
    pub modes: MobileHostModes,
    /// Actions queued under an enrollment that re-confirmation replaced. They are never sent: review them
    /// with `retired_intents` and cancel them with `discard_retired_intents`. `None` when they cannot be
    /// read, so unsent messages may exist; `retired_intents` then returns the storage error.
    pub retired_intent_count: Option<u64>,
}

/// A pairing the origin has authenticated but not enrolled: `confirm_pairing` enrolls `device_id`, and
/// rejecting just drops it. `confirm_by_ms` is a local deadline; the host decides offer expiry.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobilePendingPairing {
    pub pending_id: String,
    pub env_id: String,
    /// `None` when pairing through the coordination server.
    pub address: Option<String>,
    pub device_id: String,
    pub device_fingerprint: String,
    pub origin_fingerprint: String,
    pub spki_fingerprint: Option<String>,
    pub granted_scopes: Vec<String>,
    pub offer_expires_at_ms: i64,
    pub confirm_by_ms: i64,
    /// A host with this environment id is already stored under a different origin key.
    pub origin_key_changed: bool,
    pub replaces_existing: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoredPublic {
    endpoint: String,
    allowed_cidrs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredModes {
    #[serde(deserialize_with = "Option::deserialize")]
    coordination_url: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    public: Option<StoredPublic>,
    order: Vec<MobileRouteMode>,
}

impl Default for StoredModes {
    fn default() -> Self {
        Self {
            coordination_url: None,
            public: None,
            order: vec![MobileRouteMode::Direct],
        }
    }
}

/// Where a Mode 2 host's relay session and keys are: what `BackendMode::Coord` dials.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredCoord {
    tunnel_url: String,
    origin_node_pub: Vec<u8>,
    origin_noise_pub: Vec<u8>,
}

/// One enrollment's device key bytes; zeroized on drop and persisted only via `SecureSecretStore`.
#[derive(Clone, Default, PartialEq, Eq)]
struct KeyBytes(Vec<u8>);

impl Drop for KeyBytes {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
    }
}

/// Non-secret host metadata written to JSON; bearer tokens and private enrollment keys never appear here.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredHostMeta {
    env_id: String,
    address: String,
    device_id: String,
    origin_ed25519_pub: Vec<u8>,
    spki_sha256: Vec<u8>,
    rotation_record: Vec<u8>,
    rotation_signature: Vec<u8>,
    scopes: Vec<String>,
    paired_at_ms: i64,
    needs_reconfirm: bool,
    rotation_seq: u64,
    current_not_after_ms: u64,
    // Without this serde reads a missing `Option` field as `None`.
    #[serde(deserialize_with = "Option::deserialize")]
    coord: Option<StoredCoord>,
    modes: StoredModes,
    device_ed25519_pub: Vec<u8>,
    retired_device_ids: Vec<String>,
}

#[derive(Clone)]
struct StoredHost {
    env_id: String,
    address: String,
    device_id: String,
    origin_ed25519_pub: Vec<u8>,
    spki_sha256: Vec<u8>,
    rotation_record: Vec<u8>,
    rotation_signature: Vec<u8>,
    scopes: Vec<String>,
    bearer: Option<Zeroizing<String>>,
    paired_at_ms: i64,
    needs_reconfirm: bool,
    rotation_seq: u64,
    current_not_after_ms: u64,
    coord: Option<StoredCoord>,
    modes: StoredModes,
    enrollment_keys: KeyBytes,
    device_ed25519_pub: Vec<u8>,
    retired_device_ids: Vec<String>,
}

impl StoredHost {
    fn to_meta(&self) -> StoredHostMeta {
        StoredHostMeta {
            env_id: self.env_id.clone(),
            address: self.address.clone(),
            device_id: self.device_id.clone(),
            origin_ed25519_pub: self.origin_ed25519_pub.clone(),
            spki_sha256: self.spki_sha256.clone(),
            rotation_record: self.rotation_record.clone(),
            rotation_signature: self.rotation_signature.clone(),
            scopes: self.scopes.clone(),
            paired_at_ms: self.paired_at_ms,
            needs_reconfirm: self.needs_reconfirm,
            rotation_seq: self.rotation_seq,
            current_not_after_ms: self.current_not_after_ms,
            coord: self.coord.clone(),
            modes: self.modes.clone(),
            device_ed25519_pub: self.device_ed25519_pub.clone(),
            retired_device_ids: self.retired_device_ids.clone(),
        }
    }

    fn from_meta(
        meta: StoredHostMeta,
        bearer: Option<Zeroizing<String>>,
        enrollment_keys: KeyBytes,
    ) -> Self {
        Self {
            env_id: meta.env_id,
            address: meta.address,
            device_id: meta.device_id,
            origin_ed25519_pub: meta.origin_ed25519_pub,
            spki_sha256: meta.spki_sha256,
            rotation_record: meta.rotation_record,
            rotation_signature: meta.rotation_signature,
            scopes: meta.scopes,
            bearer,
            paired_at_ms: meta.paired_at_ms,
            needs_reconfirm: meta.needs_reconfirm,
            rotation_seq: meta.rotation_seq,
            current_not_after_ms: meta.current_not_after_ms,
            coord: meta.coord,
            modes: meta.modes,
            enrollment_keys,
            device_ed25519_pub: meta.device_ed25519_pub,
            retired_device_ids: meta.retired_device_ids,
        }
    }

    fn hops(&self) -> Vec<MobileRouteHop> {
        self.modes
            .order
            .iter()
            .filter_map(|mode| match mode {
                MobileRouteMode::Direct => Some((MobileRouteKind::DirectTls, self.address.clone())),
                MobileRouteMode::Coordination => self
                    .modes
                    .coordination_url
                    .clone()
                    .map(|url| (MobileRouteKind::Coord, url)),
                MobileRouteMode::DirectPublic => self
                    .modes
                    .public
                    .as_ref()
                    .map(|public| (MobileRouteKind::DirectTls, public.endpoint.clone())),
            })
            .map(|(kind, endpoint)| MobileRouteHop { kind, endpoint })
            .collect()
    }

    fn keys(&self) -> Result<Arc<DeviceKeys>, MobileError> {
        DeviceKeys::from_bytes(&self.enrollment_keys.0)
            .map(Arc::new)
            .map_err(|_| reconfirm_required())
    }

    fn has_tls_credentials(&self) -> bool {
        self.bearer
            .as_deref()
            .is_some_and(|bearer| !bearer.is_empty())
            && self.origin_ed25519_pub.len() == 32
            && !self.rotation_record.is_empty()
            && !self.rotation_signature.is_empty()
    }

    /// The first enabled mode, in the operator's order, that this host can actually dial; S1 forbids
    /// falling back to a later mode when that one fails.
    fn first_usable_route(&self) -> Option<MobileRouteMode> {
        self.modes.order.iter().copied().find(|mode| match mode {
            MobileRouteMode::Direct => !self.address.is_empty() && self.has_tls_credentials(),
            MobileRouteMode::DirectPublic => {
                self.modes.public.is_some() && self.has_tls_credentials()
            }
            MobileRouteMode::Coordination => {
                self.modes.coordination_url.is_some() && self.coord.is_some()
            }
        })
    }

    fn direct_address(&self) -> Option<String> {
        (!self.address.is_empty()).then(|| self.address.clone())
    }

    fn modes_record(&self) -> MobileHostModes {
        let public = self.modes.public.as_ref();
        MobileHostModes {
            direct_endpoint: self.direct_address(),
            coordination_url: self.modes.coordination_url.clone(),
            public_endpoint: public.map(|p| p.endpoint.clone()),
            public_allowed_cidrs: public.map(|p| p.allowed_cidrs.clone()).unwrap_or_default(),
            public_allows_any_address: public
                .is_some_and(|p| p.allowed_cidrs.iter().any(|c| c.ends_with("/0"))),
            order: self.modes.order.clone(),
            hops: self.hops(),
        }
    }

    fn record(&self, retired_intent_count: Option<u64>) -> MobileHost {
        MobileHost {
            env_id: self.env_id.clone(),
            address: self.direct_address(),
            device_id: self.device_id.clone(),
            device_fingerprint: fingerprint(&self.device_ed25519_pub),
            origin_fingerprint: fingerprint(&self.origin_ed25519_pub),
            spki_fingerprint: spki_fingerprint(&self.spki_sha256),
            scopes: self.scopes.clone(),
            paired_at_ms: self.paired_at_ms,
            status: if self.needs_reconfirm || self.keys().is_err() {
                MobileHostStatus::ReconfirmRequired
            } else {
                MobileHostStatus::Ready
            },
            modes: self.modes_record(),
            retired_intent_count,
        }
    }
}

struct Pending {
    pair: PendingPair,
    keys: Arc<DeviceKeys>,
    route: PairRoute,
    confirm_by_ms: i64,
}

#[derive(Default)]
struct Inner {
    hosts: BTreeMap<String, StoredHost>,
    pending: BTreeMap<String, Pending>,
}

struct Registered {
    env_id: String,
    /// The host's generation when this session's dial began.
    generation: u64,
    session: Weak<MobileSession>,
}

#[derive(Default)]
struct StoreState {
    sessions: Vec<Registered>,
    /// Per host: bumped by every change that makes a dial or session under an earlier value stale.
    generations: BTreeMap<String, u64>,
}

impl StoreState {
    fn generation(&self, env_id: &str) -> u64 {
        self.generations.get(env_id).copied().unwrap_or(0)
    }

    /// Starts a new generation of `env_id` and takes every session of an older one out of the registry, for
    /// the caller to shut down once the lock is released. `keep` is re-stamped instead: the session whose own
    /// change caused the bump.
    fn bump(&mut self, env_id: &str, keep: Option<&Arc<MobileSession>>) -> Vec<Arc<MobileSession>> {
        let next = self.generation(env_id) + 1;
        self.generations.insert(env_id.to_owned(), next);
        let mut stale = Vec::new();
        self.sessions.retain_mut(|entry| {
            if entry.env_id != env_id {
                return true;
            }
            let Some(session) = entry.session.upgrade() else {
                return false;
            };
            if keep.is_some_and(|kept| Arc::ptr_eq(kept, &session)) {
                entry.generation = next;
                return true;
            }
            stale.push(session);
            false
        });
        stale
    }
}

/// What one hosts file shares across every `MobileHosts` on it in this process. Taking the lock is the only
/// way to reach the registry and the generations, so a session is published and shut down only while the store
/// is held, and every read-modify-write reloads the file under it: two handles never overwrite each other.
struct Store {
    state: Mutex<StoreState>,
    /// One outbox for every session and handle on the store, so none reads a stale copy of another's.
    storage: Arc<MobileDeviceStorage>,
}

impl Store {
    fn new(storage: MobileDeviceStorage) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            storage: Arc::new(storage),
        })
    }

    fn lock(&self) -> parking_lot::MutexGuard<'_, StoreState> {
        self.state.lock()
    }
}

static STORE_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Store>>>> = LazyLock::new(Mutex::default);

/// How a pairing reaches the origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PairRoute {
    /// Direct TLS to `host:port` (Mode 1 or Mode 3).
    Direct(String),
    /// Through the coordination server at this `https://` URL (Mode 2).
    Coordination(Option<String>),
}

/// The two network edges of hosts: the pairing channel and the session connect.
pub(crate) trait HostDialer: Send + Sync {
    fn pair_start(
        &self,
        route: &PairRoute,
        input: PairingInput,
        signer: DeviceSigner,
    ) -> Rpc<PendingPair>;

    fn connect(
        &self,
        mode: BackendMode,
        credential: Option<String>,
        environment_id: String,
        principal_id: String,
        device_id: String,
        storage: Arc<MobileDeviceStorage>,
    ) -> Result<Arc<MobileSession>, MobileError>;
}

struct TlsDialer;

impl HostDialer for TlsDialer {
    fn pair_start(
        &self,
        route: &PairRoute,
        input: PairingInput,
        signer: DeviceSigner,
    ) -> Rpc<PendingPair> {
        match route {
            PairRoute::Direct(address) => {
                let address = address.clone();
                Box::pin(async move { GrpcTransport::pair_start_at(&address, input, signer).await })
            }
            PairRoute::Coordination(_) => Box::pin(async move {
                GrpcTransport::pair_via_coordination_start(&input, &signer).await
            }),
        }
    }

    fn connect(
        &self,
        mode: BackendMode,
        credential: Option<String>,
        environment_id: String,
        principal_id: String,
        device_id: String,
        storage: Arc<MobileDeviceStorage>,
    ) -> Result<Arc<MobileSession>, MobileError> {
        MobileSession::connect_backend_with(
            mode,
            credential,
            environment_id,
            principal_id,
            device_id,
            storage,
        )
    }
}

#[derive(uniffi::Object)]
pub struct MobileHosts {
    runtime: Runtime,
    /// The base id; each enrollment is `<device_id>.<key prefix>`.
    device_id: String,
    principal_id: String,
    label: String,
    hosts_path: Option<PathBuf>,
    secret_store: Arc<dyn SecureSecretStore>,
    /// Shared per hosts file; a handle without a directory keeps its own.
    store: Arc<Store>,
    dialer: Arc<dyn HostDialer>,
    inner: Mutex<Inner>,
}

#[uniffi::export]
impl MobileHosts {
    /// Opens host metadata under `storage_dir` while storing tokens and keys in `secret_store`.
    #[uniffi::constructor]
    pub fn open(
        storage_dir: Option<String>,
        device_id: String,
        principal_id: String,
        device_label: String,
        secret_store: Box<dyn SecureSecretStore>,
    ) -> Result<Arc<Self>, MobileError> {
        Self::open_with(
            storage_dir,
            device_id,
            principal_id,
            device_label,
            Arc::from(secret_store),
            Arc::new(TlsDialer),
        )
    }

    /// Pairs from a scanned `akort-pair-v1:` QR. `address` is the host's `host:port` (the QR has none);
    /// leave it empty to pair through the QR's coordination server (Mode 2).
    pub fn begin_pairing_qr(
        &self,
        qr_text: String,
        address: String,
    ) -> Result<MobilePendingPairing, MobileError> {
        let input = PairingInput::from_qr_text(&qr_text)?;
        let PairingInput::Qr(qr) = &input else {
            return Err(invalid("expected a pairing QR"));
        };
        refuse_untrusted_transport(&address)?;
        let route = if address.trim().is_empty() {
            if qr.coordination_url.is_none() {
                return Err(invalid(
                    "this QR has no coordination server; enter the host's address",
                ));
            }
            PairRoute::Coordination(qr.coordination_url.clone())
        } else {
            PairRoute::Direct(validate_authority(&address)?)
        };
        let home_env = qr.origin_env_id.clone();
        self.begin(input, route, home_env)
    }

    /// Pairs from a typed `LLLLLLLL-SSSSSSSSSS` code and either the host's `host:port` or, for Mode 2,
    /// the coordination server's `https://` URL.
    pub fn begin_pairing_typed(
        &self,
        address: String,
        code: String,
    ) -> Result<MobilePendingPairing, MobileError> {
        if !address.trim().starts_with("https://") {
            refuse_untrusted_transport(&address)?;
        }
        let route = if address.trim().starts_with("https://") {
            PairRoute::Coordination(Some(validate_coordination_url(&address)?))
        } else {
            PairRoute::Direct(validate_authority(&address)?)
        };
        let address = match &route {
            PairRoute::Direct(address) => address.clone(),
            PairRoute::Coordination(url) => url.clone().unwrap_or_default(),
        };
        let input = PairingInput::typed_code(&address, &code)?;
        self.begin(input, route, String::new())
    }

    /// Enrolls this device on the host, stores the host and makes it connectable. Pairing again with a
    /// stored environment re-confirms it and keeps its mode settings. After a transport error the
    /// pairing stays pending and `confirm_pairing` can be called again.
    pub fn confirm_pairing(&self, pending_id: String) -> Result<MobileHost, MobileError> {
        // The origin must not enroll a device this store could not save.
        drop(self.current()?);
        let mut pending = self
            .inner
            .lock()
            .pending
            .remove(&pending_id)
            .ok_or_else(|| MobileError::NotFound {
                message: "no such pending pairing".to_owned(),
            })?;
        if now_ms() >= pending.confirm_by_ms {
            return Err(MobileError::Pairing {
                failure: MobilePairingFailure::Expired,
            });
        }
        let device_id = pending.pair.device_id().to_owned();
        let coord = pending
            .pair
            .coord_route()
            .map(|(url, node)| (url.to_owned(), node));
        let result = match self.runtime.block_on(pending.pair.finish()) {
            Ok(result) => result,
            Err(error) => {
                if error.is_transport() {
                    self.inner.lock().pending.insert(pending_id, pending);
                }
                return Err(error.into());
            }
        };
        let pins = MeshPins::from_pairing(&result)?;
        let host_pins = result.host_pins.as_ref();
        let (address, coordination_url) = match &pending.route {
            PairRoute::Direct(address) => (address.clone(), None),
            PairRoute::Coordination(url) => (String::new(), url.clone()),
        };
        let coord = match (coord, host_pins) {
            (Some((tunnel_url, node)), Some(host_pins)) => Some(StoredCoord {
                tunnel_url,
                origin_node_pub: node.to_vec(),
                origin_noise_pub: host_pins.noise_x25519_pub.clone(),
            }),
            _ => None,
        };
        let rotation = host_pins
            .and_then(|p| p.spki_rotation.as_ref())
            .map_or((0, 0), |r| (r.rotation_seq, r.current_not_after_ms));
        let mut modes = StoredModes::default();
        if address.is_empty() {
            modes.order = vec![MobileRouteMode::Coordination];
            modes.coordination_url = coordination_url;
        }
        let host = StoredHost {
            env_id: pins.env_id,
            address,
            device_id,
            origin_ed25519_pub: pins.origin_ed25519_pub.to_vec(),
            spki_sha256: host_pins.map_or_else(Vec::new, |p| p.origin_direct_spki.clone()),
            rotation_record: pins.rotation_record,
            rotation_signature: pins.rotation_signature,
            scopes: result.cert.map(|c| c.scopes).unwrap_or_default(),
            bearer: result.bearer.map(Zeroizing::new),
            paired_at_ms: now_ms(),
            needs_reconfirm: false,
            rotation_seq: rotation.0,
            current_not_after_ms: rotation.1,
            coord,
            modes,
            enrollment_keys: KeyBytes(pending.keys.to_bytes().to_vec()),
            device_ed25519_pub: pending.keys.ed25519_public().to_vec(),
            retired_device_ids: Vec::new(),
        };
        let env_id = host.env_id.clone();
        self.mutate_at(
            None,
            |hosts| {
                let mut host = host;
                if let Some(previous) = hosts.get(&host.env_id) {
                    host.retired_device_ids = previous.retired_device_ids.clone();
                    if previous.device_id != host.device_id
                        && !host.retired_device_ids.contains(&previous.device_id)
                    {
                        host.retired_device_ids.push(previous.device_id.clone());
                    }
                    if previous.address == host.address {
                        host.modes = previous.modes.clone();
                    }
                }
                let record = self.record_of(&host);
                hosts.insert(host.env_id.clone(), host);
                Ok(record)
            },
            |_, state| state.bump(&env_id, None),
        )
    }

    /// Drops a pairing that was never confirmed; the host never enrolled this device.
    pub fn reject_pairing(&self, pending_id: String) {
        self.inner.lock().pending.remove(&pending_id);
    }

    pub fn hosts(&self) -> Result<Vec<MobileHost>, MobileError> {
        Ok(self
            .current()?
            .hosts
            .values()
            .map(|host| self.record_of(host))
            .collect())
    }

    pub fn host(&self, env_id: String) -> Result<Option<MobileHost>, MobileError> {
        Ok(self
            .current()?
            .hosts
            .get(&env_id)
            .map(|host| self.record_of(host)))
    }

    /// Removes the host, its credentials and its mode settings from this device, and closes its sessions.
    pub fn forget_host(&self, env_id: String) -> Result<(), MobileError> {
        let host = self.mutate_at(
            None,
            |hosts| hosts.remove(&env_id).ok_or_else(|| host_not_found(&env_id)),
            |_, state| state.bump(&env_id, None),
        )?;
        // Its sessions are closed by now, so none can write the missions again.
        for device_id in host.retired_device_ids.iter().chain([&host.device_id]) {
            let scope = self.retired_scope(&env_id, device_id);
            self.store.storage.forget_thread_missions(&scope)?;
        }
        self.inner
            .lock()
            .pending
            .retain(|_, p| p.pair.context().origin_env_id != env_id);
        Ok(())
    }

    /// Connects a paired host and applies its route order: pinned TLS for a direct host, the
    /// coordination relay for a Mode 2 host. A TLS key no signed record covers marks the host
    /// `ReconfirmRequired`; a covered rotation connects without any prompt. The dial belongs to the host's
    /// generation it started under: if the host changed meanwhile (disabled, re-paired, forgotten), the
    /// session is closed and the connect fails, and a pin mismatch it saw marks nothing.
    pub fn connect_host(&self, env_id: String) -> Result<Arc<MobileSession>, MobileError> {
        let Dial {
            mode,
            credential,
            device_id,
            generation,
        } = self.dial_spec(&env_id)?;
        let connected = self.dialer.connect(
            mode,
            credential,
            env_id.clone(),
            self.principal_id.clone(),
            device_id,
            self.store.storage.clone(),
        );
        let session = match connected {
            Ok(session) => session,
            Err(error) => {
                if matches!(error, MobileError::PinMismatch { .. }) {
                    self.mark_reconfirm(&env_id, generation)?;
                }
                return Err(error);
            }
        };
        self.register_session(&env_id, generation, &session)?;
        if let Some(pins) = session.host_pins() {
            let _ = self.adopt_pins(&env_id, generation, &session, pins);
        }
        Ok(session)
    }

    /// Actions queued under enrollments this host has since replaced: queued messages oldest first, then
    /// requests sent without a receipt, which show only their method as `body`. They are never sent under the
    /// current device: review them, then cancel them with `discard_retired_intents`.
    pub fn retired_intents(&self, env_id: String) -> Result<Vec<MobileOutboxEntry>, MobileError> {
        let retired = self
            .current()?
            .hosts
            .get(&env_id)
            .map(|host| host.retired_device_ids.clone())
            .ok_or_else(|| host_not_found(&env_id))?;
        self.retired_entries(&env_id, &retired)
    }

    /// Cancels the retired intents with these request ids and returns how many were removed.
    pub fn discard_retired_intents(
        &self,
        env_id: String,
        client_request_ids: Vec<String>,
    ) -> Result<u64, MobileError> {
        self.mutate(|hosts| {
            let host = hosts
                .get_mut(&env_id)
                .ok_or_else(|| host_not_found(&env_id))?;
            let storage = &self.store.storage;
            let mut removed = 0;
            for device_id in &host.retired_device_ids {
                let scope = self.retired_scope(&env_id, device_id);
                for entry in self.retired_entries(&env_id, std::slice::from_ref(device_id))? {
                    if !client_request_ids.contains(&entry.client_request_id) {
                        continue;
                    }
                    if storage.discard_request(&scope, &entry.client_request_id)? {
                        removed += 1;
                    }
                }
            }
            let mut kept = Vec::new();
            for device_id in std::mem::take(&mut host.retired_device_ids) {
                if !self
                    .retired_entries(&env_id, std::slice::from_ref(&device_id))?
                    .is_empty()
                {
                    kept.push(device_id);
                }
            }
            host.retired_device_ids = kept;
            Ok(removed)
        })
    }

    /// Mode 2: opts in to the coordination relay at `coordination_url`.
    pub fn enable_coordination(
        &self,
        env_id: String,
        coordination_url: String,
    ) -> Result<MobileHostModes, MobileError> {
        let url = validate_coordination_url(&coordination_url)?;
        self.update_modes(
            &env_id,
            |host| {
                host.modes.coordination_url = Some(url);
                enable(&mut host.modes.order, MobileRouteMode::Coordination);
                Ok(())
            },
            false,
        )
    }

    /// Mode 2 one-click disable: drops the relay hop and keeps Mode 1 and Mode 3.
    pub fn disable_coordination(&self, env_id: String) -> Result<MobileHostModes, MobileError> {
        self.update_modes(
            &env_id,
            |host| {
                host.modes.coordination_url = None;
                host.modes
                    .order
                    .retain(|m| *m != MobileRouteMode::Coordination);
                if host.first_usable_route().is_none() {
                    return Err(invalid(
                        "this host is reached only through the coordination server; forget it instead",
                    ));
                }
                Ok(())
            },
            true,
        )
    }

    /// Mode 3: exposes the host at a public `endpoint` behind a CIDR allowlist. Needs the explicit risk
    /// acknowledgement, a non-empty list of valid CIDRs, and `0.0.0.0/0` or `::/0` only with that ack.
    pub fn enable_direct_public(
        &self,
        env_id: String,
        endpoint: String,
        allowed_cidrs: Vec<String>,
        risk_acknowledged: bool,
    ) -> Result<MobileHostModes, MobileError> {
        if !risk_acknowledged {
            return Err(invalid(
                "direct public IP is not recommended for security; the risk must be acknowledged",
            ));
        }
        let endpoint = validate_authority(&endpoint)?;
        let cidrs = validate_cidr_list(&allowed_cidrs)?;
        self.update_modes(
            &env_id,
            |host| {
                if !host.has_tls_credentials() {
                    return Err(invalid(
                        "this host was enrolled through the coordination server and has no direct TLS credentials; pair it directly first",
                    ));
                }
                if endpoint == host.address {
                    return Err(invalid(
                        "the public endpoint must differ from the paired address",
                    ));
                }
                host.modes.public = Some(StoredPublic {
                    endpoint,
                    allowed_cidrs: cidrs,
                });
                enable(&mut host.modes.order, MobileRouteMode::DirectPublic);
                Ok(())
            },
            false,
        )
    }

    /// Closes Mode 3 and keeps Mode 1 and Mode 2.
    pub fn disable_direct_public(&self, env_id: String) -> Result<MobileHostModes, MobileError> {
        self.update_modes(
            &env_id,
            |host| {
                host.modes.public = None;
                host.modes
                    .order
                    .retain(|m| *m != MobileRouteMode::DirectPublic);
                if host.first_usable_route().is_none() {
                    return Err(invalid(
                        "this host has no other usable route; enable one before closing Mode 3",
                    ));
                }
                Ok(())
            },
            true,
        )
    }

    /// Sets the operator's route order; `order` must list each enabled mode exactly once.
    pub fn set_route_order(
        &self,
        env_id: String,
        order: Vec<MobileRouteMode>,
    ) -> Result<MobileHostModes, MobileError> {
        self.update_modes(
            &env_id,
            |host| {
                let mut wanted = order.clone();
                let mut enabled = host.modes.order.clone();
                wanted.sort_by_key(|m| *m as u8);
                enabled.sort_by_key(|m| *m as u8);
                if wanted != enabled {
                    return Err(invalid(
                        "the route order must list each enabled mode exactly once",
                    ));
                }
                host.modes.order = order.clone();
                Ok(())
            },
            false,
        )
    }
}

impl MobileHosts {
    pub(crate) fn open_with(
        storage_dir: Option<String>,
        device_id: String,
        principal_id: String,
        device_label: String,
        secret_store: Arc<dyn SecureSecretStore>,
        dialer: Arc<dyn HostDialer>,
    ) -> Result<Arc<Self>, MobileError> {
        if device_id.trim().is_empty() || principal_id.trim().is_empty() {
            return Err(invalid("device_id and principal_id must not be empty"));
        }
        let dir = storage_dir
            .as_deref()
            .filter(|dir| !dir.trim().is_empty())
            .map(PathBuf::from)
            .map(|dir| {
                fs::create_dir_all(&dir).map_err(|e| storage_error("create", &dir, &e))?;
                // One store per real directory: a symlink or `..` spelling must not get its own lock and sessions.
                fs::canonicalize(&dir).map_err(|e| storage_error("resolve", &dir, &e))
            })
            .transpose()?;
        let hosts_path = dir.as_ref().map(|dir| {
            dir.join(format!(
                "hosts__{}__{}.json",
                file_key(&principal_id),
                file_key(&device_id)
            ))
        });
        let hosts = match &hosts_path {
            Some(path) => {
                load_hosts_with_secrets(path, &principal_id, &device_id, secret_store.as_ref())?
            }
            None => BTreeMap::new(),
        };
        let store = match (&hosts_path, dir) {
            (Some(path), Some(dir)) => {
                let mut stores = STORE_LOCKS.lock();
                match stores.get(path) {
                    Some(store) => store.clone(),
                    None => {
                        let store = Store::new(MobileDeviceStorage::file_backed(dir)?);
                        stores.insert(path.clone(), store.clone());
                        store
                    }
                }
            }
            _ => Store::new(MobileDeviceStorage::in_memory()),
        };
        Ok(Arc::new(Self {
            runtime: build_runtime()?,
            device_id,
            principal_id,
            label: device_label,
            hosts_path,
            secret_store,
            store,
            dialer,
            inner: Mutex::new(Inner {
                hosts,
                ..Inner::default()
            }),
        }))
    }

    /// What `connect_host` dials: the first usable mode in the operator's order, never a fallback.
    fn dial_spec(&self, env_id: &str) -> Result<Dial, MobileError> {
        // Read before the hosts: a change in between makes this dial stale, never the other way round.
        let generation = self.store.lock().generation(env_id);
        let inner = self.current()?;
        let host = inner
            .hosts
            .get(env_id)
            .ok_or_else(|| host_not_found(env_id))?;
        if host.needs_reconfirm {
            return Err(reconfirm_required());
        }
        let signer = DeviceSigner::new(
            host.keys()?,
            host.device_id.clone(),
            self.principal_id.clone(),
            host.env_id.clone(),
        )
        .with_label(self.label.clone());
        let route = host
            .first_usable_route()
            .ok_or_else(|| invalid("no enabled route can reach this host"))?;
        let tls_to = |authority: &str| -> Result<BackendMode, MobileError> {
            let origin_ed25519_pub = <[u8; 32]>::try_from(host.origin_ed25519_pub.as_slice())
                .map_err(|_| MobileError::Storage {
                    message: "stored origin key is corrupt".to_owned(),
                })?;
            Ok(BackendMode::GrpcTls {
                authority: authority.to_owned(),
                pins: Some(MeshPins {
                    env_id: host.env_id.clone(),
                    origin_ed25519_pub,
                    rotation_record: host.rotation_record.clone(),
                    rotation_signature: host.rotation_signature.clone(),
                }),
                device: Some(signer.clone()),
            })
        };
        let (mode, credential) = match route {
            MobileRouteMode::Direct => (
                tls_to(&host.address)?,
                host.bearer.as_deref().map(ToOwned::to_owned),
            ),
            MobileRouteMode::DirectPublic => {
                let public = host
                    .modes
                    .public
                    .as_ref()
                    .ok_or_else(|| invalid("Mode 3 is off"))?;
                (
                    tls_to(&public.endpoint)?,
                    host.bearer.as_deref().map(ToOwned::to_owned),
                )
            }
            MobileRouteMode::Coordination => {
                let coord = host
                    .coord
                    .as_ref()
                    .ok_or_else(|| invalid("Mode 2 is off"))?;
                let key = |bytes: &[u8]| {
                    <[u8; 32]>::try_from(bytes).map_err(|_| MobileError::Storage {
                        message: "stored coordination keys are corrupt".to_owned(),
                    })
                };
                let mode = BackendMode::Coord {
                    tunnel_url: coord.tunnel_url.clone(),
                    peer: Some(CoordPeer {
                        environment_id: host.env_id.clone(),
                        origin_node_pub: key(&coord.origin_node_pub)?,
                        origin_noise_pub: key(&coord.origin_noise_pub)?,
                        device: signer,
                    }),
                    tls: None,
                };
                (mode, None)
            }
        };
        Ok(Dial {
            mode,
            credential,
            device_id: host.device_id.clone(),
            generation,
        })
    }

    /// The one place a session is published: under the store lock, against the hosts as they are on disk
    /// now, and only while the host is still in the generation the dial began in. Otherwise (disabled,
    /// re-paired, forgotten or marked meanwhile) the session is shut down and the connect fails.
    fn register_session(
        &self,
        env_id: &str,
        generation: u64,
        session: &Arc<MobileSession>,
    ) -> Result<(), MobileError> {
        let mut state = self.store.lock();
        let current = state.generation(env_id);
        match self.apply_route(env_id, generation == current, session) {
            Ok(()) => {
                state
                    .sessions
                    .retain(|entry| entry.session.strong_count() > 0);
                state.sessions.push(Registered {
                    env_id: env_id.to_owned(),
                    generation,
                    session: Arc::downgrade(session),
                });
                Ok(())
            }
            Err(error) => {
                session.close();
                Err(error)
            }
        }
    }

    /// Re-reads the hosts and gives the session the host's route order, both under the store lock.
    fn apply_route(
        &self,
        env_id: &str,
        current: bool,
        session: &MobileSession,
    ) -> Result<(), MobileError> {
        let mut inner = self.inner.lock();
        if let Some(path) = &self.hosts_path {
            inner.hosts = load_hosts_with_secrets(
                path,
                &self.principal_id,
                &self.device_id,
                self.secret_store.as_ref(),
            )?;
        }
        let host = inner
            .hosts
            .get(env_id)
            .ok_or_else(|| host_not_found(env_id))?;
        if host.needs_reconfirm {
            return Err(reconfirm_required());
        }
        if !current {
            return Err(stale_generation());
        }
        session.set_remote_route(env_id.to_owned(), host.hops())
    }

    /// The hosts as the store has them: reloaded from disk so a change another handle made is seen.
    fn current(&self) -> Result<parking_lot::MutexGuard<'_, Inner>, MobileError> {
        let _store = self.hosts_path.as_ref().map(|_| self.store.lock());
        let mut inner = self.inner.lock();
        if let Some(path) = &self.hosts_path {
            inner.hosts = load_hosts_with_secrets(
                path,
                &self.principal_id,
                &self.device_id,
                self.secret_store.as_ref(),
            )?;
        }
        Ok(inner)
    }

    fn record_of(&self, host: &StoredHost) -> MobileHost {
        let queued = self
            .retired_entries(&host.env_id, &host.retired_device_ids)
            .ok()
            .map(|entries| entries.len() as u64);
        host.record(queued)
    }

    fn retired_scope(&self, env_id: &str, device_id: &str) -> DeviceScope {
        DeviceScope {
            environment_id: env_id.to_owned(),
            principal_id: self.principal_id.clone(),
            device_id: device_id.to_owned(),
        }
    }

    /// What the retired enrollments left unsent: queued messages (oldest first), then requests persisted
    /// before sending whose receipt never came back. Nothing here is ever replayed under another identity.
    fn retired_entries(
        &self,
        env_id: &str,
        device_ids: &[String],
    ) -> Result<Vec<MobileOutboxEntry>, MobileError> {
        let storage = &self.store.storage;
        let mut entries = Vec::new();
        for device_id in device_ids {
            let scope = self.retired_scope(env_id, device_id);
            let mut queued = storage.list_offline_queue(&scope)?;
            queued.sort_by_key(|entry| entry.created_at_ms);
            let state = self
                .runtime
                .block_on(storage.load(scope))
                .map_err(MobileError::from)?;
            // A flush whose receipt was lost leaves the queued message and its intent: one request.
            let unreceipted = state
                .intents
                .into_values()
                .filter(|intent| {
                    !queued
                        .iter()
                        .any(|entry| entry.client_request_id == intent.client_request_id)
                })
                .map(|intent| MobileOutboxEntry {
                    client_request_id: intent.client_request_id,
                    thread_id: String::new(),
                    body: intent.method,
                    created_at_ms: 0,
                    environment_id: env_id.to_owned(),
                    device_id: device_id.clone(),
                    refused_code: None,
                    send_error: None,
                })
                .collect::<Vec<_>>();
            entries.extend(queued);
            entries.extend(unreceipted);
        }
        Ok(entries)
    }

    /// Persists `pins` (from the connect-time refresh) when they are signed by the stored origin and strictly
    /// newer than the stored record, so the stored pins never lapse; anything else leaves them alone. Only
    /// the session that began in `generation` may adopt. A real rotation (higher `rotation_seq`) starts a
    /// new generation: this session continues in it, every other session of the host is shut down. The
    /// origin's routine re-sign (same seq, later `not_after`) is persisted without disturbing any session.
    fn adopt_pins(
        &self,
        env_id: &str,
        generation: u64,
        session: &Arc<MobileSession>,
        pins: v1::HostPins,
    ) -> Result<bool, MobileError> {
        let (seq, not_after) = pins
            .spki_rotation
            .as_ref()
            .map(|r| (r.rotation_seq, r.current_not_after_ms))
            .ok_or_else(|| invalid("host pins carry no rotation record"))?;
        self.mutate_at(
            Some((env_id, generation)),
            |hosts| {
                let host = hosts
                    .get_mut(env_id)
                    .ok_or_else(|| host_not_found(env_id))?;
                if pins.env_id != host.env_id || pins.ed25519_pub != host.origin_ed25519_pub {
                    return Err(MobileError::Unauthorized {
                        message: "host pins are not from the paired origin".to_owned(),
                    });
                }
                let verified = MeshPins::from_pairing(&v1::PairingResult {
                    host_pins: Some(pins),
                    ..Default::default()
                })?;
                let rotated = seq > host.rotation_seq;
                let newer =
                    rotated || (seq == host.rotation_seq && not_after > host.current_not_after_ms);
                if newer {
                    host.rotation_record = verified.rotation_record;
                    host.rotation_signature = verified.rotation_signature;
                    host.rotation_seq = seq;
                    host.current_not_after_ms = not_after;
                }
                Ok((newer, rotated))
            },
            |&(_, rotated), state| {
                if rotated {
                    state.bump(env_id, Some(session))
                } else {
                    Vec::new()
                }
            },
        )
        .map(|(newer, _)| newer)
    }

    fn begin(
        &self,
        input: PairingInput,
        route: PairRoute,
        home_env_id: String,
    ) -> Result<MobilePendingPairing, MobileError> {
        drop(self.current()?);
        let keys = Arc::new(DeviceKeys::generate().map_err(|e| MobileError::Internal {
            message: format!("generate device keys: {e}"),
        })?);
        let ed25519 = keys.ed25519_public();
        let device_id = format!(
            "{}.{:02x}{:02x}{:02x}{:02x}",
            self.device_id, ed25519[0], ed25519[1], ed25519[2], ed25519[3]
        );
        let signer = DeviceSigner::new(
            keys.clone(),
            device_id,
            self.principal_id.clone(),
            home_env_id,
        )
        .with_label(self.label.clone());
        let pair = self
            .runtime
            .block_on(self.dialer.pair_start(&route, input, signer))?;
        let context = pair.context();
        let now = now_ms();
        let confirm_by_ms = now + PENDING_TTL_MS;
        let address = match &route {
            PairRoute::Direct(address) => Some(address.clone()),
            PairRoute::Coordination(_) => None,
        };
        let mut inner = self.current()?;
        let existing = inner.hosts.get(&context.origin_env_id);
        let record = MobilePendingPairing {
            pending_id: Uuid::now_v7().to_string(),
            env_id: context.origin_env_id.clone(),
            address,
            device_id: pair.device_id().to_owned(),
            device_fingerprint: fingerprint(&ed25519),
            origin_fingerprint: fingerprint(&context.origin_ed25519_pub),
            spki_fingerprint: spki_fingerprint(&context.origin_direct_spki),
            granted_scopes: context.scopes.clone(),
            offer_expires_at_ms: i64::try_from(context.expires_at_ms).unwrap_or(i64::MAX),
            confirm_by_ms,
            origin_key_changed: existing
                .is_some_and(|old| old.origin_ed25519_pub != context.origin_ed25519_pub),
            replaces_existing: existing.is_some(),
        };
        inner.pending.retain(|_, p| p.confirm_by_ms > now);
        while inner.pending.len() >= MAX_PENDING {
            let Some(oldest) = inner
                .pending
                .iter()
                .min_by_key(|(_, p)| p.confirm_by_ms)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            inner.pending.remove(&oldest);
        }
        inner.pending.insert(
            record.pending_id.clone(),
            Pending {
                pair,
                keys,
                route,
                confirm_by_ms,
            },
        );
        Ok(record)
    }

    /// Marks the host for re-confirmation, but only for a dial of its current generation: a pin mismatch a
    /// replaced enrollment's dial reports late says nothing about the new one.
    fn mark_reconfirm(&self, env_id: &str, generation: u64) -> Result<(), MobileError> {
        let marked = self.mutate_at(
            Some((env_id, generation)),
            |hosts| {
                if let Some(host) = hosts.get_mut(env_id) {
                    host.needs_reconfirm = true;
                }
                Ok(())
            },
            |_, state| state.bump(env_id, None),
        );
        match marked {
            Err(MobileError::Conflict { .. }) => Ok(()),
            other => other,
        }
    }

    /// Applies `change` to one host's modes; with `disables` the host also starts a new generation.
    fn update_modes(
        &self,
        env_id: &str,
        change: impl FnOnce(&mut StoredHost) -> Result<(), MobileError>,
        disables: bool,
    ) -> Result<MobileHostModes, MobileError> {
        self.mutate_at(
            None,
            |hosts| {
                let host = hosts
                    .get_mut(env_id)
                    .ok_or_else(|| host_not_found(env_id))?;
                change(host)?;
                Ok(host.modes_record())
            },
            |_, state| {
                if disables {
                    state.bump(env_id, None)
                } else {
                    Vec::new()
                }
            },
        )
    }

    fn mutate<R>(
        &self,
        change: impl FnOnce(&mut BTreeMap<String, StoredHost>) -> Result<R, MobileError>,
    ) -> Result<R, MobileError> {
        self.mutate_at(None, change, |_, _| Vec::new())
    }

    /// The only way hosts change: under the store's lock, reload the file, apply `change` to a copy, persist
    /// it, then publish it. A failed change or write leaves both the file and memory as they were. With
    /// `guard` it runs only if that host is still in that generation. A persisted change runs `closing`,
    /// which takes the sessions it retires out of the shared registry in the same critical section; they are
    /// shut down once the lock is released, because closing waits on observer callbacks that may themselves
    /// be waiting for this lock.
    fn mutate_at<R>(
        &self,
        guard: Option<(&str, u64)>,
        change: impl FnOnce(&mut BTreeMap<String, StoredHost>) -> Result<R, MobileError>,
        closing: impl FnOnce(&R, &mut StoreState) -> Vec<Arc<MobileSession>>,
    ) -> Result<R, MobileError> {
        let (out, closed) = {
            let mut registry = self.store.lock();
            if let Some((env_id, generation)) = guard
                && registry.generation(env_id) != generation
            {
                return Err(stale_generation());
            }
            let mut inner = self.inner.lock();
            let previous = match &self.hosts_path {
                Some(path) => load_hosts_with_secrets(
                    path,
                    &self.principal_id,
                    &self.device_id,
                    self.secret_store.as_ref(),
                )?,
                None => inner.hosts.clone(),
            };
            let mut hosts = previous.clone();
            let out = change(&mut hosts)?;
            let written_keys = sync_new_host_secrets(
                &self.principal_id,
                &self.device_id,
                self.secret_store.as_ref(),
                &previous,
                &hosts,
            )?;
            if let Some(path) = &self.hosts_path
                && let Err(error) = write_hosts_meta(path, &hosts)
            {
                for key in written_keys {
                    let _ = self.secret_store.delete_secret(key);
                }
                return Err(error);
            }
            cleanup_obsolete_host_secrets(
                &self.principal_id,
                &self.device_id,
                self.secret_store.as_ref(),
                &previous,
                &hosts,
            );
            inner.hosts = hosts;
            let closed = closing(&out, &mut registry);
            (out, closed)
        };
        close_all(closed);
        Ok(out)
    }
}

/// What `connect_host` dials for one host.
struct Dial {
    mode: BackendMode,
    credential: Option<String>,
    device_id: String,
    /// The host's generation the dial began in.
    generation: u64,
}

/// Takes every transport down before waiting on any session's observers: one blocked callback must not
/// leave the sessions behind it connected.
fn close_all(sessions: Vec<Arc<MobileSession>>) {
    for session in &sessions {
        session.shutdown_transport();
    }
    for session in sessions {
        session.close();
    }
}

fn stale_generation() -> MobileError {
    MobileError::Conflict {
        message: "the host changed while connecting; connect again".to_owned(),
    }
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn invalid(message: &str) -> MobileError {
    MobileError::InvalidArgument {
        message: message.to_owned(),
    }
}

fn host_not_found(env_id: &str) -> MobileError {
    MobileError::NotFound {
        message: format!("no paired host for environment `{env_id}`"),
    }
}

fn reconfirm_required() -> MobileError {
    MobileError::from(ClientError::SpkiPinMismatch)
}

fn enable(order: &mut Vec<MobileRouteMode>, mode: MobileRouteMode) {
    if !order.contains(&mode) {
        order.push(mode);
    }
}

/// `ABCD-EF01-…`: the leading bytes of a public key, enough for a side-by-side comparison.
fn fingerprint(key: &[u8]) -> String {
    key.iter()
        .take(FINGERPRINT_BYTES)
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .chunks(2)
        .map(|pair| pair.concat())
        .collect::<Vec<_>>()
        .join("-")
}

/// An all-zero SPKI means the host has no direct listener (Mode 2 only).
fn spki_fingerprint(spki: &[u8]) -> Option<String> {
    (!spki.is_empty() && spki.iter().any(|b| *b != 0)).then(|| fingerprint(spki))
}

/// Pairing runs only over pinned or observed TLS (channel binding) or the Mode 2 relay. A plaintext,
/// `unix://` or path address is refused as an invalid pairing before anything is dialed.
fn refuse_untrusted_transport(address: &str) -> Result<(), MobileError> {
    let address = address.trim();
    if address.contains("://") || address.starts_with('/') {
        return Err(MobileError::Pairing {
            failure: MobilePairingFailure::Invalid,
        });
    }
    Ok(())
}

/// `host:port`, `[v6]:port` or `v4:port`: no scheme, path or whitespace, and a real port.
pub(crate) fn validate_authority(raw: &str) -> Result<String, MobileError> {
    let authority = raw.trim();
    let bad = || invalid("address must be `host:port`");
    if authority.is_empty()
        || authority.contains("://")
        || authority.contains(['/', '?', '#', '@'])
        || authority.chars().any(char::is_whitespace)
    {
        return Err(bad());
    }
    let (host, port) = authority.rsplit_once(':').ok_or_else(bad)?;
    if port.parse::<u16>().ok().filter(|p| *p > 0).is_none() {
        return Err(bad());
    }
    let host_ok = match host.strip_prefix('[') {
        Some(inner) => inner
            .strip_suffix(']')
            .is_some_and(|v6| v6.parse::<Ipv6Addr>().is_ok()),
        None => !host.is_empty() && !host.contains([':', '[', ']']),
    };
    if !host_ok {
        return Err(bad());
    }
    Ok(authority.to_owned())
}

/// Mode 2 relays are `https://` or `wss://` URLs.
fn validate_coordination_url(raw: &str) -> Result<String, MobileError> {
    let url = raw.trim();
    let bad = || invalid("coordination URL must be `https://host[/path]` or `wss://host[/path]`");
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("wss://"))
        .ok_or_else(bad)?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if host.is_empty() || url.chars().any(char::is_whitespace) || host.contains('@') {
        return Err(bad());
    }
    Ok(url.to_owned())
}

/// Parses `addr/prefix` for IPv4 or IPv6 and returns its canonical text.
pub(crate) fn validate_cidr(raw: &str) -> Result<String, MobileError> {
    let bad = || MobileError::InvalidArgument {
        message: format!(
            "`{}` is not a CIDR like 203.0.113.0/24 or 2001:db8::/32",
            raw.trim()
        ),
    };
    let (addr, prefix) = raw.trim().split_once('/').ok_or_else(bad)?;
    let addr: IpAddr = addr.parse().map_err(|_| bad())?;
    let prefix: u8 = prefix.parse().map_err(|_| bad())?;
    let max = if addr.is_ipv4() { 32 } else { 128 };
    if prefix > max {
        return Err(bad());
    }
    Ok(format!("{addr}/{prefix}"))
}

fn validate_cidr_list(raw: &[String]) -> Result<Vec<String>, MobileError> {
    if raw.is_empty() || raw.len() > MAX_CIDRS {
        return Err(invalid(
            "direct public IP needs a CIDR allowlist of 1 to 64 entries",
        ));
    }
    let mut out: Vec<String> = Vec::with_capacity(raw.len());
    for cidr in raw {
        let cidr = validate_cidr(cidr)?;
        if !out.contains(&cidr) {
            out.push(cidr);
        }
    }
    Ok(out)
}

fn file_key(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn storage_error(action: &str, path: &Path, error: &std::io::Error) -> MobileError {
    MobileError::Storage {
        message: format!("{action} {}: {error}", path.display()),
    }
}

fn secret_key(
    principal_id: &str,
    base_device_id: &str,
    env_id: &str,
    enrollment_device_id: &str,
    slot: &str,
) -> String {
    format!(
        "akort.v1.host.{}:{}.{}:{}.{}:{}.{}:{}.{}",
        principal_id.len(),
        principal_id,
        base_device_id.len(),
        base_device_id,
        env_id.len(),
        env_id,
        enrollment_device_id.len(),
        enrollment_device_id,
        slot
    )
}

fn encode_hex(bytes: &[u8]) -> Zeroizing<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Zeroizing::new(out)
}

fn decode_hex(raw: &str) -> Result<Vec<u8>, MobileError> {
    let bytes = raw.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err(MobileError::Storage {
            message: "stored secret key has odd hex length".to_owned(),
        });
    }
    let nibble = |b: u8| match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(MobileError::Storage {
            message: "stored secret key contains non-hex characters".to_owned(),
        }),
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for &[hi, lo] in bytes.as_chunks::<2>().0 {
        out.push((nibble(hi)? << 4) | nibble(lo)?);
    }
    Ok(out)
}

/// Persists added or changed host secrets into `SecureSecretStore` before JSON write; rolls back on error.
fn sync_new_host_secrets(
    principal_id: &str,
    base_device_id: &str,
    secret_store: &dyn SecureSecretStore,
    previous: &BTreeMap<String, StoredHost>,
    next: &BTreeMap<String, StoredHost>,
) -> Result<Vec<String>, MobileError> {
    let mut written = Vec::new();
    for (env_id, host) in next {
        let prev = previous.get(env_id);
        let keys_changed = prev.is_none_or(|p| {
            p.device_id != host.device_id || p.enrollment_keys.0 != host.enrollment_keys.0
        });
        if keys_changed && !host.enrollment_keys.0.is_empty() {
            let key = secret_key(
                principal_id,
                base_device_id,
                env_id,
                &host.device_id,
                "enrollment_keys",
            );
            let encoded = encode_hex(&host.enrollment_keys.0);
            if let Err(error) = secret_store.set_secret(key.clone(), (*encoded).clone()) {
                for rollback in written {
                    let _ = secret_store.delete_secret(rollback);
                }
                return Err(error);
            }
            written.push(key);
        }
        let bearer_changed = prev.is_none_or(|p| {
            p.device_id != host.device_id || p.bearer.as_deref() != host.bearer.as_deref()
        });
        if bearer_changed && let Some(bearer) = host.bearer.as_deref() {
            let key = secret_key(
                principal_id,
                base_device_id,
                env_id,
                &host.device_id,
                "bearer",
            );
            if let Err(error) = secret_store.set_secret(key.clone(), bearer.to_owned()) {
                for rollback in written {
                    let _ = secret_store.delete_secret(rollback);
                }
                return Err(error);
            }
            written.push(key);
        }
    }
    Ok(written)
}

/// Removes secrets for forgotten hosts, retired enrollments, or cleared bearer slots.
fn cleanup_obsolete_host_secrets(
    principal_id: &str,
    base_device_id: &str,
    secret_store: &dyn SecureSecretStore,
    previous: &BTreeMap<String, StoredHost>,
    next: &BTreeMap<String, StoredHost>,
) {
    for (env_id, prev) in previous {
        match next.get(env_id) {
            None => {
                let _ = secret_store.delete_secret(secret_key(
                    principal_id,
                    base_device_id,
                    env_id,
                    &prev.device_id,
                    "enrollment_keys",
                ));
                let _ = secret_store.delete_secret(secret_key(
                    principal_id,
                    base_device_id,
                    env_id,
                    &prev.device_id,
                    "bearer",
                ));
            }
            Some(curr) if curr.device_id != prev.device_id => {
                let _ = secret_store.delete_secret(secret_key(
                    principal_id,
                    base_device_id,
                    env_id,
                    &prev.device_id,
                    "enrollment_keys",
                ));
                let _ = secret_store.delete_secret(secret_key(
                    principal_id,
                    base_device_id,
                    env_id,
                    &prev.device_id,
                    "bearer",
                ));
            }
            Some(curr) => {
                if prev.bearer.is_some() && curr.bearer.is_none() {
                    let _ = secret_store.delete_secret(secret_key(
                        principal_id,
                        base_device_id,
                        env_id,
                        &curr.device_id,
                        "bearer",
                    ));
                }
                if !prev.enrollment_keys.0.is_empty() && curr.enrollment_keys.0.is_empty() {
                    let _ = secret_store.delete_secret(secret_key(
                        principal_id,
                        base_device_id,
                        env_id,
                        &curr.device_id,
                        "enrollment_keys",
                    ));
                }
            }
        }
    }
}

fn write_hosts_meta(path: &Path, hosts: &BTreeMap<String, StoredHost>) -> Result<(), MobileError> {
    let meta_map: BTreeMap<&str, StoredHostMeta> = hosts
        .iter()
        .map(|(k, v)| (k.as_str(), v.to_meta()))
        .collect();
    let encoded = serde_json::to_vec(&meta_map).map_err(|e| MobileError::Storage {
        message: format!("encode hosts: {e}"),
    })?;
    write_atomic_private(path, &encoded)
}

fn load_hosts_with_secrets(
    path: &Path,
    principal_id: &str,
    base_device_id: &str,
    secret_store: &dyn SecureSecretStore,
) -> Result<BTreeMap<String, StoredHost>, MobileError> {
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(storage_error("read", path, &error)),
    };
    let disk: BTreeMap<String, StoredHostMeta> =
        serde_json::from_slice(&raw).map_err(|e| MobileError::Storage {
            message: format!("decode {}: {e}", path.display()),
        })?;
    let mut hosts = BTreeMap::new();
    for (env_id, meta) in disk {
        if meta.device_ed25519_pub.len() != 32 {
            return Err(MobileError::Storage {
                message: format!(
                    "decode {}: host {env_id} has a device_ed25519_pub of {} bytes, not 32",
                    path.display(),
                    meta.device_ed25519_pub.len()
                ),
            });
        }
        let secret = |name: &str| {
            secret_store
                .get_secret(secret_key(
                    principal_id,
                    base_device_id,
                    &env_id,
                    &meta.device_id,
                    name,
                ))
                .map(|value| value.map(Zeroizing::new))
        };
        let enrollment_keys = match secret("enrollment_keys")? {
            Some(hex_keys) => KeyBytes(decode_hex(&hex_keys)?),
            None => KeyBytes::default(),
        };
        let bearer = secret("bearer")?;
        let host = StoredHost::from_meta(meta, bearer, enrollment_keys);
        hosts.insert(env_id, host);
    }
    Ok(hosts)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use std::time::Duration;

    use akort_client::{
        AkortClient, BackendMode, LocalBatch, ScenarioInput, ShadowBackend, ShadowControls, v1,
    };

    use super::*;

    const PRINCIPAL: &str = "principal-owner";
    const DEVICE: &str = "device-ios-1";
    const ADDRESS: &str = "100.64.0.7:7443";

    struct TestDialer {
        shadow: Mutex<(ShadowBackend, ShadowControls)>,
        secrets: Arc<InMemorySecretStore>,
        pairs: AtomicUsize,
        connects: AtomicUsize,
        connect_error: Mutex<Option<MobileError>>,
        last_mode: Mutex<Option<BackendMode>>,
        /// Runs once inside `connect`, before it reports an outcome: a change that lands mid-dial.
        during_connect: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        /// Every session it dialed with the count of `shutdown` calls its transport received.
        opened: Mutex<Vec<Opened>>,
    }

    /// A session the dialer returned, with what its transport saw.
    struct Opened {
        session: Arc<MobileSession>,
        /// How many times its transport was shut down.
        shutdowns: Arc<AtomicUsize>,
        /// One event per shutdown, to wait on instead of polling.
        events: Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
    }

    impl HostDialer for TestDialer {
        fn pair_start(
            &self,
            route: &PairRoute,
            input: PairingInput,
            signer: DeviceSigner,
        ) -> Rpc<PendingPair> {
            assert!(
                matches!(route, PairRoute::Direct(_)),
                "the shadow pairs directly"
            );
            self.pairs.fetch_add(1, Ordering::SeqCst);
            let keys = DeviceKeys::from_bytes(&signer.keys().to_bytes()[..]).expect("device keys");
            let shadow = self
                .shadow()
                .with_device_id(signer.device_id())
                .with_device_keys(Arc::new(keys));
            let pending = shadow.pair_start(input);
            Box::pin(async move { pending })
        }

        fn connect(
            &self,
            mode: BackendMode,
            _credential: Option<String>,
            environment_id: String,
            principal_id: String,
            device_id: String,
            storage: Arc<MobileDeviceStorage>,
        ) -> Result<Arc<MobileSession>, MobileError> {
            self.connects.fetch_add(1, Ordering::SeqCst);
            let hook = self.during_connect.lock().take();
            if let Some(hook) = hook {
                hook();
            }
            let mode_kind = if matches!(mode, BackendMode::GrpcTls { .. }) {
                MobileRouteKind::DirectTls
            } else {
                MobileRouteKind::Coord
            };
            *self.last_mode.lock() = Some(mode);
            if let Some(error) = self.connect_error.lock().clone() {
                return Err(error);
            }
            // Stands in for the client's connect-time `GetHostPins` refresh of a pinned TLS host.
            let client = self.shadow().with_device_id(device_id.clone());
            let host_pins = matches!(mode_kind, MobileRouteKind::DirectTls)
                .then(|| {
                    build_runtime()
                        .ok()?
                        .block_on(client.get_host_pins(v1::GetHostPinsRequest {}))
                        .ok()?
                        .pins
                })
                .flatten();
            let shutdowns = Arc::new(AtomicUsize::new(0));
            let (events_tx, events_rx) = std::sync::mpsc::channel();
            let connected = akort_client::ConnectedClient {
                client: Arc::new(
                    akort_client::ShutdownProbe::new(Arc::new(client), shutdowns.clone())
                        .notifying(events_tx),
                ),
                shadow: None,
                host_pins,
                mesh: None,
            };
            let scope = akort_client::DeviceScope {
                environment_id,
                principal_id,
                device_id,
            };
            let session = MobileSession::from_connected(connected, scope, storage, 50)?;
            self.opened.lock().push(Opened {
                session: session.clone(),
                shutdowns,
                events: Arc::new(Mutex::new(events_rx)),
            });
            Ok(session)
        }
    }

    impl TestDialer {
        fn shadow(&self) -> ShadowBackend {
            self.shadow.lock().0.clone()
        }

        /// A fresh host with the same identity: nothing is enrolled on it, as after a re-key or revoke.
        fn new_world(&self) {
            *self.shadow.lock() = ShadowBackend::atlas();
        }
    }

    struct Fixture {
        hosts: Arc<MobileHosts>,
        dialer: Arc<TestDialer>,
        rt: Runtime,
    }

    fn mode_of(hosts: &MobileHosts, env_id: &str) -> Result<BackendMode, MobileError> {
        hosts.dial_spec(env_id).map(|dial| dial.mode)
    }

    fn open(dir: Option<&Path>, dialer: &Arc<TestDialer>) -> Arc<MobileHosts> {
        MobileHosts::open_with(
            dir.map(|d| d.to_string_lossy().into_owned()),
            DEVICE.to_owned(),
            PRINCIPAL.to_owned(),
            "Pixel 9".to_owned(),
            dialer.secrets.clone(),
            dialer.clone(),
        )
        .expect("open hosts")
    }

    fn enqueue(session: &MobileSession, body: &str) -> MobileOutboxEntry {
        let storage = session.storage();
        storage
            .enqueue_offline_queue_fenced(session.scope(), "thread-1", body, 0, 1)
            .unwrap()
    }

    fn fixture() -> Fixture {
        let dialer = Arc::new(TestDialer {
            shadow: Mutex::new(ShadowBackend::atlas()),
            secrets: Arc::new(InMemorySecretStore::new()),
            pairs: AtomicUsize::new(0),
            connects: AtomicUsize::new(0),
            connect_error: Mutex::new(None),
            last_mode: Mutex::new(None),
            during_connect: Mutex::new(None),
            opened: Mutex::new(Vec::new()),
        });
        Fixture {
            hosts: open(None, &dialer),
            dialer,
            rt: build_runtime().expect("runtime"),
        }
    }

    impl Fixture {
        fn offer(&self) -> v1::CreatePairingOfferResponse {
            self.rt
                .block_on(self.dialer.shadow().create_pairing_offer(
                    v1::CreatePairingOfferRequest {
                        requested_scopes: vec!["read".into(), "write".into()],
                        ..Default::default()
                    },
                ))
                .expect("offer")
        }

        fn qr_text(&self, offer: &v1::CreatePairingOfferResponse) -> String {
            let qr = offer.qr.as_ref().expect("qr");
            qr_text(qr)
        }

        fn pair_qr(&self) -> MobilePendingPairing {
            let offer = self.offer();
            self.hosts
                .begin_pairing_qr(self.qr_text(&offer), ADDRESS.to_owned())
                .expect("begin pairing")
        }

        fn paired(&self) -> MobileHost {
            let pending = self.pair_qr();
            confirm(&self.hosts, pending.pending_id)
        }
    }

    /// The shadow enrolls a device without a bearer; the daemon issues one to every direct-TLS device.
    fn confirm(hosts: &MobileHosts, pending_id: String) -> MobileHost {
        let host = hosts.confirm_pairing(pending_id).expect("confirm");
        hosts
            .mutate(|all| {
                all.get_mut(&host.env_id).expect("stored").bearer =
                    Some(Zeroizing::new("bearer".to_owned()));
                Ok(())
            })
            .expect("grant the bearer");
        host
    }

    fn qr_text(qr: &v1::PairingQr) -> String {
        use akort_mesh::pake::{QrPayload, format_qr_payload};
        let key = |bytes: &[u8]| <[u8; 32]>::try_from(bytes).expect("32-byte key");
        format_qr_payload(&QrPayload {
            offer_id: qr.offer_id.clone(),
            origin_env_id: qr.origin_env_id.clone(),
            origin_ed25519_pub: key(&qr.origin_ed25519_pub),
            origin_noise_x25519_pub: key(&qr.origin_noise_x25519_pub),
            origin_sealing_x25519_pub: key(&qr.origin_sealing_x25519_pub),
            tls_spki_sha256: key(&qr.tls_spki_sha256),
            coordination: None,
            secret: Zeroizing::new(key(&qr.secret)),
        })
        .expect("format qr")
    }

    #[test]
    fn cidr_validation_accepts_v4_and_v6_and_rejects_malformed() {
        assert_eq!(validate_cidr("203.0.113.0/24").unwrap(), "203.0.113.0/24");
        assert_eq!(validate_cidr(" 10.1.2.3/32 ").unwrap(), "10.1.2.3/32");
        assert_eq!(validate_cidr("2001:DB8::/32").unwrap(), "2001:db8::/32");
        assert_eq!(validate_cidr("0.0.0.0/0").unwrap(), "0.0.0.0/0");
        for bad in [
            "",
            "10.0.0.0",
            "10.0.0.0/33",
            "::1/129",
            "10.0.0.0/-1",
            "10.0.0.0/ 8",
            "abc/8",
            "10.0.0/8",
            "10.0.0.0/8/8",
            "/8",
            "10.0.0.0/",
        ] {
            assert!(
                matches!(validate_cidr(bad), Err(MobileError::InvalidArgument { .. })),
                "{bad}"
            );
        }
    }

    #[test]
    fn authority_validation_needs_a_host_and_a_port() {
        for good in ["host.ts.net:7443", "100.64.0.7:7443", "[fd7a::1]:7443"] {
            assert_eq!(validate_authority(good).unwrap(), good);
        }
        for bad in [
            "",
            "host",
            "host:0",
            "host:99999",
            "https://host:1",
            "host:1/x",
            "[::1:7443",
            "::1:7443",
            "a b:1",
            ":7443",
            "user@host:1",
        ] {
            assert!(validate_authority(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pairing_confirmation_stores_a_connectable_host() {
        let fx = fixture();
        let pending = fx.pair_qr();
        assert_eq!(pending.address.as_deref(), Some(ADDRESS));
        assert!(
            pending.device_id.starts_with(&format!("{DEVICE}.")),
            "each pairing enrolls a fresh identity"
        );
        assert!(!pending.device_fingerprint.is_empty());
        assert_eq!(pending.granted_scopes, ["read", "write"]);
        assert_eq!(pending.origin_fingerprint.split('-').count(), 5);
        assert_eq!(pending.spki_fingerprint.as_deref().map(str::len), Some(24));
        assert!(pending.confirm_by_ms > now_ms() && !pending.replaces_existing);
        assert!(
            fx.hosts.hosts().unwrap().is_empty(),
            "nothing is stored before confirmation"
        );
        assert!(matches!(
            mode_of(&fx.hosts, &pending.env_id),
            Err(MobileError::NotFound { .. })
        ));

        let host = confirm(&fx.hosts, pending.pending_id.clone());
        assert_eq!(host.status, MobileHostStatus::Ready);
        assert_eq!(host.origin_fingerprint, pending.origin_fingerprint);
        assert_eq!(host.modes.hops, [direct_hop()]);
        assert!(matches!(
            fx.hosts.confirm_pairing(pending.pending_id),
            Err(MobileError::NotFound { .. })
        ));

        let BackendMode::GrpcTls {
            ref authority,
            pins: Some(ref core),
            device: Some(ref device),
        } = mode_of(&fx.hosts, &host.env_id).unwrap()
        else {
            panic!("expected a pinned TLS mode");
        };
        assert_eq!(authority, ADDRESS);
        assert_eq!(core.env_id, host.env_id);
        assert_eq!(device.device_id(), host.device_id);
        assert!(host.device_id.starts_with(&format!("{DEVICE}.")));
        core.rotation_policy().expect("the stored record installs");
    }

    #[test]
    fn rejecting_discards_the_pairing() {
        let fx = fixture();
        let pending = fx.pair_qr();
        fx.hosts.reject_pairing(pending.pending_id.clone());
        assert!(fx.hosts.hosts().unwrap().is_empty());
        assert!(matches!(
            fx.hosts.confirm_pairing(pending.pending_id),
            Err(MobileError::NotFound { .. })
        ));
        assert!(fx.hosts.host(pending.env_id).unwrap().is_none());
        fx.paired();
    }

    #[test]
    fn confirming_after_the_offer_expired_reports_expired() {
        let fx = fixture();
        let pending = fx.pair_qr();
        let controls = fx.dialer.shadow.lock().1.clone();
        fx.rt
            .block_on(controls.inject(ScenarioInput::AdvanceClock { seconds: 3_600 }))
            .expect("advance clock");
        assert_eq!(
            fx.hosts.confirm_pairing(pending.pending_id).unwrap_err(),
            MobileError::Pairing {
                failure: MobilePairingFailure::Expired
            }
        );
        assert!(fx.hosts.hosts().unwrap().is_empty());
    }

    #[test]
    fn an_unconfirmed_pairing_expires() {
        let fx = fixture();
        let pending = fx.pair_qr();
        fx.hosts
            .inner
            .lock()
            .pending
            .get_mut(&pending.pending_id)
            .unwrap()
            .confirm_by_ms = 0;
        assert_eq!(
            fx.hosts.confirm_pairing(pending.pending_id).unwrap_err(),
            MobileError::Pairing {
                failure: MobilePairingFailure::Expired
            }
        );
        assert!(fx.hosts.hosts().unwrap().is_empty());
        fx.paired();
    }

    #[test]
    fn typed_code_pairing_validates_the_format_before_dialing() {
        let fx = fixture();
        for bad in [
            "",
            "ABCDEFGH",
            "ABCDEFGH-12345",
            "ABCDEFGH-12345678901",
            "UUUUUUUU-UUUUUUUUUU",
        ] {
            let outcome = fx
                .hosts
                .begin_pairing_typed(ADDRESS.to_owned(), bad.to_owned());
            assert!(
                matches!(outcome, Err(MobileError::InvalidArgument { .. })),
                "{bad:?}: {outcome:?}"
            );
        }
        let no_address = fx.hosts.begin_pairing_typed(
            "not an address".to_owned(),
            "ABCDEFGH-1234567890".to_owned(),
        );
        assert!(matches!(
            no_address,
            Err(MobileError::InvalidArgument { .. })
        ));
        assert_eq!(
            fx.dialer.pairs.load(Ordering::SeqCst),
            0,
            "nothing was dialed"
        );

        let offer = fx.offer();
        let pending = fx
            .hosts
            .begin_pairing_typed(ADDRESS.to_owned(), offer.typed_code.to_lowercase())
            .expect("a valid typed code pairs");
        assert_eq!(pending.env_id, offer.qr.unwrap().origin_env_id);
        assert_eq!(fx.dialer.pairs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_wrong_code_or_burned_offer_maps_to_pairing_failures() {
        let fx = fixture();
        let offer = fx.offer();
        let (locator, secret) = offer.typed_code.split_once('-').unwrap();
        let flipped = if secret.ends_with('0') { '1' } else { '0' };
        let wrong = format!("{locator}-{}{flipped}", &secret[..secret.len() - 1]);
        let first = fx
            .hosts
            .begin_pairing_typed(ADDRESS.to_owned(), wrong)
            .unwrap_err();
        assert_eq!(
            first,
            MobileError::Pairing {
                failure: MobilePairingFailure::WrongCode
            }
        );
        let burned = fx
            .hosts
            .begin_pairing_typed(ADDRESS.to_owned(), offer.typed_code)
            .unwrap_err();
        assert_eq!(
            burned,
            MobileError::Pairing {
                failure: MobilePairingFailure::NotFound
            }
        );
        assert!(fx.hosts.hosts().unwrap().is_empty());
    }

    #[test]
    fn mode3_needs_the_ack_and_a_valid_allowlist() {
        let fx = fixture();
        let env = fx.paired().env_id;
        let enable = |cidrs: &[&str], ack: bool| {
            fx.hosts.enable_direct_public(
                env.clone(),
                "203.0.113.9:7443".to_owned(),
                cidrs.iter().map(|c| (*c).to_owned()).collect(),
                ack,
            )
        };
        for (cidrs, ack) in [
            (&["198.51.100.0/24"][..], false),
            (&["0.0.0.0/0"], false),
            (&["::/0"], false),
            (&[], true),
            (&["198.51.100.0/33"], true),
            (&["198.51.100.0/24", "nonsense"], true),
        ] {
            assert!(
                matches!(enable(cidrs, ack), Err(MobileError::InvalidArgument { .. })),
                "{cidrs:?} ack={ack}"
            );
        }
        assert_eq!(
            fx.hosts
                .host(env.clone())
                .unwrap()
                .unwrap()
                .modes
                .public_endpoint,
            None
        );

        let modes = enable(
            &["198.51.100.0/24", "2001:DB8::/32", "198.51.100.0/24"],
            true,
        )
        .unwrap();
        assert_eq!(
            modes.public_allowed_cidrs,
            ["198.51.100.0/24", "2001:db8::/32"]
        );
        assert!(!modes.public_allows_any_address);
        assert_eq!(modes.hops.len(), 2);
        assert!(enable(&["::/0"], true).unwrap().public_allows_any_address);
    }

    #[test]
    fn disabling_mode2_clears_relay_hops_and_keeps_mode1_and_mode3() {
        let fx = fixture();
        let env = fx.paired().env_id;
        assert!(
            fx.hosts
                .enable_coordination(env.clone(), "http://relay".into())
                .is_err()
        );
        assert!(
            fx.hosts
                .enable_coordination(env.clone(), "wss://".into())
                .is_err()
        );
        fx.hosts
            .enable_direct_public(
                env.clone(),
                "203.0.113.9:7443".into(),
                vec!["198.51.100.0/24".into()],
                true,
            )
            .unwrap();
        let on = fx
            .hosts
            .enable_coordination(env.clone(), "wss://relay.example/v1/tunnel".into())
            .unwrap();
        assert_eq!(
            on.order,
            [
                MobileRouteMode::Direct,
                MobileRouteMode::DirectPublic,
                MobileRouteMode::Coordination
            ]
        );
        assert!(on.hops.iter().any(|h| h.kind == MobileRouteKind::Coord));

        let off = fx.hosts.disable_coordination(env.clone()).unwrap();
        assert_eq!(off.coordination_url, None);
        assert!(off.hops.iter().all(|h| h.kind != MobileRouteKind::Coord));
        assert_eq!(off.hops.len(), 2);
        assert_eq!(off.hops[0], direct_hop());
        assert_eq!(off.public_endpoint.as_deref(), Some("203.0.113.9:7443"));
        assert_eq!(
            fx.hosts.disable_coordination(env).unwrap(),
            off,
            "disabling twice is a no-op"
        );
    }

    #[test]
    fn route_order_is_the_operators_and_must_name_each_enabled_mode_once() {
        let fx = fixture();
        let env = fx.paired().env_id;
        fx.hosts
            .enable_coordination(env.clone(), "https://relay.example".into())
            .unwrap();
        let swapped = fx
            .hosts
            .set_route_order(
                env.clone(),
                vec![MobileRouteMode::Coordination, MobileRouteMode::Direct],
            )
            .unwrap();
        assert_eq!(swapped.hops[0].kind, MobileRouteKind::Coord);
        assert_eq!(swapped.hops[1], direct_hop());
        for bad in [
            vec![MobileRouteMode::Direct],
            vec![MobileRouteMode::Direct, MobileRouteMode::Direct],
            vec![
                MobileRouteMode::Direct,
                MobileRouteMode::Coordination,
                MobileRouteMode::DirectPublic,
            ],
        ] {
            assert!(fx.hosts.set_route_order(env.clone(), bad).is_err());
        }
        assert_eq!(
            fx.hosts.host(env).unwrap().unwrap().modes.order,
            swapped.order
        );
    }

    #[test]
    fn connect_applies_the_stored_route_to_the_session() {
        let fx = fixture();
        let env = fx.paired().env_id;
        fx.hosts
            .enable_coordination(env.clone(), "https://relay.example".into())
            .unwrap();
        let session = fx.hosts.connect_host(env.clone()).expect("connect");
        assert_eq!(fx.dialer.connects.load(Ordering::SeqCst), 1);
        let hops = fx.hosts.host(env.clone()).unwrap().unwrap().modes.hops;
        session
            .set_remote_route(env, hops)
            .expect("route is accepted again");
        session.close();
    }

    #[test]
    fn an_uncovered_spki_change_requires_reconfirmation_until_repaired() {
        let fx = fixture();
        let old = fx.paired();
        let env = old.env_id.clone();
        fx.hosts
            .enable_coordination(env.clone(), "https://relay.example".into())
            .unwrap();
        let live = fx.hosts.connect_host(env.clone()).unwrap();
        *fx.dialer.connect_error.lock() = Some(MobileError::from(ClientError::SpkiPinMismatch));

        assert!(matches!(
            fx.hosts.connect_host(env.clone()),
            Err(MobileError::PinMismatch { .. })
        ));
        assert!(
            live.is_closed(),
            "a host that needs re-confirming keeps no session"
        );
        assert_eq!(
            fx.hosts.host(env.clone()).unwrap().unwrap().status,
            MobileHostStatus::ReconfirmRequired
        );
        let dialed = fx.dialer.connects.load(Ordering::SeqCst);
        assert!(matches!(
            fx.hosts.connect_host(env.clone()),
            Err(MobileError::PinMismatch { .. })
        ));
        assert!(matches!(
            mode_of(&fx.hosts, &env),
            Err(MobileError::PinMismatch { .. })
        ));
        assert_eq!(
            fx.dialer.connects.load(Ordering::SeqCst),
            dialed,
            "fails closed without dialing"
        );

        *fx.dialer.connect_error.lock() = None;
        // The origin keeps the old enrollment (revoked or not), so re-confirming must not reuse its id or key.
        let pending = fx.pair_qr_for_existing(&env);
        assert!(pending.replaces_existing && !pending.origin_key_changed);
        assert_ne!(pending.device_id, old.device_id);
        assert_ne!(pending.device_fingerprint, old.device_fingerprint);
        let host = confirm(&fx.hosts, pending.pending_id);
        assert_eq!(host.status, MobileHostStatus::Ready);
        assert_eq!(host.device_id, pending.device_id);
        assert_eq!(
            host.modes.coordination_url.as_deref(),
            Some("https://relay.example"),
            "modes survive re-confirmation"
        );
        fx.hosts
            .connect_host(env)
            .expect("connectable again")
            .close();
    }

    #[test]
    fn forgetting_a_host_removes_it_and_its_settings() {
        let fx = fixture();
        let env = fx.paired().env_id;
        let pending = fx.pair_qr_for_existing(&env);
        fx.hosts.forget_host(env.clone()).unwrap();
        assert!(fx.hosts.hosts().unwrap().is_empty());
        for outcome in [
            fx.hosts.connect_host(env.clone()).map(drop),
            fx.hosts.retired_intents(env.clone()).map(drop),
            fx.hosts.forget_host(env.clone()),
            fx.hosts.confirm_pairing(pending.pending_id).map(drop),
        ] {
            assert!(
                matches!(outcome, Err(MobileError::NotFound { .. })),
                "{outcome:?}"
            );
        }
        fx.dialer.new_world();
        let fresh = fx.paired();
        assert_eq!(
            fresh.modes.hops,
            [direct_hop()],
            "a re-paired host starts from defaults"
        );
    }

    #[test]
    fn forgetting_a_host_forgets_the_missions_of_its_threads() {
        let fx = fixture();
        let env = fx.paired().env_id;
        let session = fx.hosts.connect_host(env.clone()).unwrap();
        let storage = fx.hosts.store.storage.clone();
        let scope = session.scope().clone();
        let shown = || {
            vec![crate::outbox::StoredThreadMission {
                thread_id: "thread-1".to_owned(),
                mission_id: "mission-1".to_owned(),
                owner_epoch: 3,
            }]
        };
        storage
            .remember_thread_missions(&scope, shown(), || session.is_closed())
            .unwrap();
        let known = || storage.thread_mission(&scope, "thread-1").unwrap();
        assert_eq!(known().unwrap().owner_epoch, 3);

        fx.hosts.forget_host(env).unwrap();
        assert_eq!(known(), None);
        storage
            .remember_thread_missions(&scope, shown(), || session.is_closed())
            .unwrap();
        assert_eq!(known(), None, "a closed session writes nothing");
    }

    #[test]
    fn keys_and_hosts_persist_privately_across_restarts() {
        let dir = std::env::temp_dir().join(format!("akort-hosts-{}", Uuid::now_v7()));
        let dialer = fixture().dialer;
        let first = open(Some(&dir), &dialer);
        let offer = fixture_offer(&dialer);
        let pending = first
            .begin_pairing_qr(qr_text(offer.qr.as_ref().unwrap()), ADDRESS.to_owned())
            .unwrap();
        let confirmed = confirm(&first, pending.pending_id);
        let (env, fingerprint) = (confirmed.env_id, confirmed.device_fingerprint);
        assert!(!fingerprint.is_empty());
        first
            .enable_coordination(env.clone(), "wss://relay.example".to_owned())
            .unwrap();
        drop(first);

        let second = open(Some(&dir), &dialer);
        let host = second
            .host(env.clone())
            .unwrap()
            .expect("host survives a restart");
        assert_eq!(
            host.device_fingerprint, fingerprint,
            "and so do its enrollment keys"
        );
        assert_eq!(
            host.modes.coordination_url.as_deref(),
            Some("wss://relay.example")
        );
        assert!(matches!(
            mode_of(&second, &env),
            Ok(BackendMode::GrpcTls { .. })
        ));
        second.forget_host(env.clone()).unwrap();
        drop(second);
        assert!(
            open(Some(&dir), &dialer).host(env).unwrap().is_none(),
            "forgetting persists"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for entry in fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "{:?}", entry.file_name());
            }
        }
        let hosts_file = dir.join(format!(
            "hosts__{}__{}.json",
            file_key(PRINCIPAL),
            file_key(DEVICE)
        ));
        fs::write(&hosts_file, b"garbage").unwrap();
        let corrupt = MobileHosts::open_with(
            Some(dir.to_string_lossy().into_owned()),
            DEVICE.to_owned(),
            PRINCIPAL.to_owned(),
            "Pixel 9".to_owned(),
            dialer.secrets.clone(),
            dialer,
        );
        assert!(
            matches!(corrupt, Err(MobileError::Storage { .. })),
            "a corrupt store is an error, never a silent reset that would orphan every enrollment"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn plaintext_and_unix_addresses_are_refused_as_invalid_pairings_before_dialing() {
        let fx = fixture();
        let offer = fx.offer();
        let invalid = MobileError::Pairing {
            failure: MobilePairingFailure::Invalid,
        };
        for address in [
            "grpc://127.0.0.1:7443",
            "http://host:80",
            "unix:///run/akortd.sock",
            "/run/akortd.sock",
            "grpcs://host:7443",
        ] {
            assert_eq!(
                fx.hosts
                    .begin_pairing_qr(fx.qr_text(&offer), address.to_owned())
                    .unwrap_err(),
                invalid,
                "{address}"
            );
            assert_eq!(
                fx.hosts
                    .begin_pairing_typed(address.to_owned(), offer.typed_code.clone())
                    .unwrap_err(),
                invalid,
                "{address}"
            );
        }
        assert_eq!(
            fx.dialer.pairs.load(Ordering::SeqCst),
            0,
            "nothing was dialed"
        );
    }

    /// A Mode 2 enrollment: no direct address, no bearer, no signed rotation record.
    fn relay_only_host(env: &str) -> StoredHost {
        let keys = DeviceKeys::generate().unwrap();
        StoredHost {
            env_id: env.to_owned(),
            address: String::new(),
            device_id: DEVICE.to_owned(),
            origin_ed25519_pub: vec![1; 32],
            spki_sha256: vec![0; 32],
            rotation_record: Vec::new(),
            rotation_signature: Vec::new(),
            scopes: vec!["read".into()],
            bearer: None,
            paired_at_ms: 0,
            needs_reconfirm: false,
            rotation_seq: 0,
            current_not_after_ms: 0,
            coord: Some(StoredCoord {
                tunnel_url: "wss://relay.example/v1/tunnel".into(),
                origin_node_pub: vec![2; 32],
                origin_noise_pub: vec![3; 32],
            }),
            modes: StoredModes {
                coordination_url: Some("https://relay.example".into()),
                public: None,
                order: vec![MobileRouteMode::Coordination],
            },
            enrollment_keys: KeyBytes(keys.to_bytes().to_vec()),
            device_ed25519_pub: keys.ed25519_public().to_vec(),
            retired_device_ids: Vec::new(),
        }
    }

    fn grant_tls_credentials(host: &mut StoredHost) {
        host.bearer = Some(Zeroizing::new("bearer".to_owned()));
        host.rotation_record = vec![1];
        host.rotation_signature = vec![1];
    }

    #[test]
    fn a_relay_only_host_has_no_tls_route_to_enable_or_to_fall_back_on() {
        let fx = fixture();
        let env = "env-relay".to_owned();
        fx.hosts
            .inner
            .lock()
            .hosts
            .insert(env.clone(), relay_only_host(&env));
        let before = fx.hosts.host(env.clone()).unwrap().unwrap().modes;

        let enable = fx.hosts.enable_direct_public(
            env.clone(),
            "203.0.113.7:7443".into(),
            vec!["198.51.100.0/24".into()],
            true,
        );
        assert!(matches!(enable, Err(MobileError::InvalidArgument { .. })));
        assert!(matches!(
            fx.hosts.disable_coordination(env.clone()),
            Err(MobileError::InvalidArgument { .. })
        ));
        assert_eq!(fx.hosts.host(env.clone()).unwrap().unwrap().modes, before);

        // Data written before this rule: a Mode 3 entry the host cannot dial is not a route to fall back on.
        {
            let mut inner = fx.hosts.inner.lock();
            let host = inner.hosts.get_mut(&env).unwrap();
            host.modes.public = Some(StoredPublic {
                endpoint: "203.0.113.7:7443".into(),
                allowed_cidrs: vec!["198.51.100.0/24".into()],
            });
            host.modes.order.push(MobileRouteMode::DirectPublic);
            assert_eq!(
                host.first_usable_route(),
                Some(MobileRouteMode::Coordination)
            );
        }
        assert!(matches!(
            fx.hosts.disable_coordination(env.clone()),
            Err(MobileError::InvalidArgument { .. })
        ));

        grant_tls_credentials(fx.hosts.inner.lock().hosts.get_mut(&env).unwrap());
        fx.hosts
            .disable_coordination(env)
            .expect("with TLS credentials Mode 3 is a real route");
    }

    #[test]
    fn a_coordination_only_host_connects_through_the_relay_and_cannot_drop_its_last_route() {
        let fx = fixture();
        let env = "env-relay".to_owned();
        fx.hosts
            .inner
            .lock()
            .hosts
            .insert(env.clone(), relay_only_host(&env));
        let host = fx.hosts.host(env.clone()).unwrap().unwrap();
        assert_eq!((host.address, host.spki_fingerprint), (None, None));
        assert_eq!(host.modes.direct_endpoint, None);
        assert_eq!(host.modes.hops.len(), 1);
        assert!(matches!(
            mode_of(&fx.hosts, &env),
            Ok(BackendMode::Coord { .. })
        ));
        assert!(matches!(
            fx.hosts.disable_coordination(env.clone()),
            Err(MobileError::InvalidArgument { .. })
        ));

        fx.hosts.connect_host(env.clone()).expect("connect").close();
        let Some(BackendMode::Coord {
            tunnel_url,
            peer: Some(peer),
            ..
        }) = fx.dialer.last_mode.lock().take()
        else {
            panic!("expected the Coord backend");
        };
        assert_eq!(tunnel_url, "wss://relay.example/v1/tunnel");
        assert_eq!(
            (
                peer.environment_id,
                peer.origin_node_pub,
                peer.origin_noise_pub
            ),
            (env.clone(), [2; 32], [3; 32])
        );

        // Adding Mode 3 gives a host with TLS credentials another route, so Mode 2 can close with its session.
        grant_tls_credentials(fx.hosts.inner.lock().hosts.get_mut(&env).unwrap());
        let relay_session = fx.hosts.connect_host(env.clone()).expect("relay connect");
        fx.hosts
            .enable_direct_public(
                env.clone(),
                "203.0.113.7:7443".into(),
                vec!["198.51.100.0/24".into()],
                true,
            )
            .unwrap();
        fx.hosts.disable_coordination(env.clone()).unwrap();
        assert!(
            relay_session.is_closed(),
            "disabling Mode 2 closes its sessions"
        );
        assert!(matches!(
            mode_of(&fx.hosts, &env),
            Ok(BackendMode::GrpcTls { ref authority, .. }) if authority == "203.0.113.7:7443"
        ));
    }

    #[test]
    fn connect_follows_the_operator_route_order_and_disabling_a_mode_closes_its_sessions() {
        let fx = fixture();
        let env = fx.paired().env_id;
        fx.hosts
            .enable_direct_public(
                env.clone(),
                "203.0.113.7:7443".into(),
                vec!["198.51.100.0/24".into()],
                true,
            )
            .unwrap();
        fx.hosts
            .set_route_order(
                env.clone(),
                vec![MobileRouteMode::DirectPublic, MobileRouteMode::Direct],
            )
            .unwrap();
        let public = fx.hosts.connect_host(env.clone()).unwrap();
        assert!(matches!(
            fx.dialer.last_mode.lock().take(),
            Some(BackendMode::GrpcTls { ref authority, .. }) if authority == "203.0.113.7:7443"
        ));
        fx.hosts.disable_direct_public(env.clone()).unwrap();
        assert!(
            public.is_closed(),
            "the Mode 3 session closes with its mode"
        );
        fx.hosts.connect_host(env.clone()).unwrap().close();
        assert!(matches!(
            fx.dialer.last_mode.lock().take(),
            Some(BackendMode::GrpcTls { ref authority, .. }) if authority == ADDRESS
        ));
    }

    #[test]
    fn two_stores_on_one_directory_never_overwrite_each_other() {
        let dir = std::env::temp_dir().join(format!("akort-hosts-{}", Uuid::now_v7()));
        let dialer = fixture().dialer;
        let (a, b) = (open(Some(&dir), &dialer), open(Some(&dir), &dialer));
        let pair = |hosts: &Arc<MobileHosts>| {
            let offer = fixture_offer(&dialer);
            let pending = hosts
                .begin_pairing_qr(qr_text(offer.qr.as_ref().unwrap()), ADDRESS.to_owned())
                .unwrap();
            confirm(hosts, pending.pending_id)
        };
        let first = pair(&a);
        let env = first.env_id.clone();
        // `b` opened before `a` paired; its change must merge with `a`'s, not replace it.
        b.enable_coordination(env.clone(), "https://relay.example".into())
            .expect("b sees a's host through the shared store");
        let reopened = open(Some(&dir), &dialer)
            .host(env)
            .unwrap()
            .expect("both changes persisted");
        assert_eq!(reopened.device_id, first.device_id);
        assert_eq!(
            reopened.modes.coordination_url.as_deref(),
            Some("https://relay.example")
        );
        let _ = fs::remove_dir_all(dir);
    }

    fn pair_via(hosts: &Arc<MobileHosts>, dialer: &Arc<TestDialer>) -> MobileHost {
        let offer = fixture_offer(dialer);
        let pending = hosts
            .begin_pairing_qr(qr_text(offer.qr.as_ref().unwrap()), ADDRESS.to_owned())
            .unwrap();
        confirm(hosts, pending.pending_id)
    }

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("akort-hosts-{}", Uuid::now_v7()))
    }

    /// Mode 3 enabled and first in the route order, so a connect dials the public endpoint.
    fn public_first(hosts: &MobileHosts, env: &str) {
        hosts
            .enable_direct_public(
                env.to_owned(),
                "203.0.113.7:7443".into(),
                vec!["198.51.100.0/24".into()],
                true,
            )
            .unwrap();
        hosts
            .set_route_order(
                env.to_owned(),
                vec![MobileRouteMode::DirectPublic, MobileRouteMode::Direct],
            )
            .unwrap();
    }

    #[test]
    fn a_session_is_closed_by_a_disable_or_forget_through_any_handle_on_the_store() {
        let dir = temp_dir();
        let dialer = fixture().dialer;
        let (a, b) = (open(Some(&dir), &dialer), open(Some(&dir), &dialer));
        let env = pair_via(&a, &dialer).env_id;
        public_first(&b, &env);

        let public = a.connect_host(env.clone()).expect("connect through a");
        assert!(matches!(
            dialer.last_mode.lock().take(),
            Some(BackendMode::GrpcTls { ref authority, .. }) if authority == "203.0.113.7:7443"
        ));
        b.disable_direct_public(env.clone()).unwrap();
        assert!(
            public.is_closed(),
            "b's disable closes the session a opened"
        );

        let direct = a.connect_host(env.clone()).expect("the surviving route");
        b.forget_host(env).unwrap();
        assert!(direct.is_closed(), "b's forget closes it too");
        assert!(a.store.lock().sessions.is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_disable_between_the_dial_and_the_registration_fails_the_connect() {
        let dir = temp_dir();
        let dialer = fixture().dialer;
        let (a, b) = (open(Some(&dir), &dialer), open(Some(&dir), &dialer));
        let env = pair_via(&a, &dialer).env_id;
        public_first(&b, &env);

        let (hook_hosts, hook_env) = (b.clone(), env.clone());
        *dialer.during_connect.lock() = Some(Box::new(move || {
            hook_hosts.disable_direct_public(hook_env).unwrap();
        }));
        let error = a.connect_host(env.clone()).err().expect("connect fails");
        assert!(matches!(error, MobileError::Conflict { .. }), "{error:?}");
        let opened = dialer.opened.lock();
        assert!(
            opened[0].session.is_closed(),
            "the dialed session is closed, not leaked"
        );
        assert_eq!(
            opened[0].shutdowns.load(Ordering::SeqCst),
            1,
            "and its transport shut down"
        );
        drop(opened);
        assert!(a.store.lock().sessions.is_empty(), "and never registered");

        a.connect_host(env).expect("the surviving route connects");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_forget_or_repair_between_the_dial_and_the_registration_fails_the_connect() {
        let dir = temp_dir();
        let dialer = fixture().dialer;
        let (a, b) = (open(Some(&dir), &dialer), open(Some(&dir), &dialer));
        let env = pair_via(&a, &dialer).env_id;

        let (hook_hosts, hook_env) = (b.clone(), env.clone());
        *dialer.during_connect.lock() = Some(Box::new(move || {
            hook_hosts.forget_host(hook_env).unwrap();
        }));
        assert!(matches!(
            a.connect_host(env.clone()),
            Err(MobileError::NotFound { .. })
        ));
        assert!(dialer.opened.lock()[0].session.is_closed());

        pair_via(&a, &dialer);
        let (hook_hosts, hook_dialer) = (b.clone(), dialer.clone());
        *dialer.during_connect.lock() = Some(Box::new(move || {
            pair_via(&hook_hosts, &hook_dialer);
        }));
        let error = a.connect_host(env).err().expect("connect fails");
        assert!(
            matches!(error, MobileError::Conflict { .. }),
            "a session on a replaced enrollment is refused: {error:?}"
        );
        assert!(dialer.opened.lock()[1].session.is_closed());
        assert!(a.store.lock().sessions.is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn re_confirming_retires_the_enrollment_and_its_queued_intents_are_never_sent() {
        use crate::records::MobileConnectionState;

        let dir = temp_dir();
        let dialer = fixture().dialer;
        let hosts = open(Some(&dir), &dialer);
        let first = pair_via(&hosts, &dialer);
        let env = first.env_id.clone();
        assert_eq!(first.retired_intent_count, Some(0));

        let old = hosts.connect_host(env.clone()).unwrap();
        old.set_offline(true);
        enqueue(&old, "hello");
        assert_eq!(old.storage().offline_pending_count(old.scope()), 1);

        let second = pair_via(&hosts, &dialer);
        assert_ne!(second.device_id, first.device_id);
        assert!(
            old.is_closed(),
            "re-confirming closes the old enrollment's sessions"
        );
        assert_eq!(second.retired_intent_count, Some(1));
        assert_eq!(
            hosts
                .host(env.clone())
                .unwrap()
                .unwrap()
                .retired_intent_count,
            Some(1)
        );

        let session = hosts.connect_host(env.clone()).unwrap();
        assert_eq!(session.scope().device_id, second.device_id);
        session
            .wait_until(
                |s| s.connection == MobileConnectionState::Live,
                std::time::Duration::from_secs(10),
            )
            .unwrap();
        assert_eq!(session.storage().offline_pending_count(session.scope()), 0);
        assert!(
            session.flush_outbox().unwrap().is_empty(),
            "the new device sends nothing the old identity queued"
        );

        let retired = hosts.retired_intents(env.clone()).unwrap();
        assert_eq!(retired.len(), 1, "the intent waits for the user's review");
        assert_eq!(
            (retired[0].body.as_str(), retired[0].device_id.as_str()),
            ("hello", first.device_id.as_str())
        );
        assert_eq!(
            hosts
                .discard_retired_intents(env.clone(), vec!["unknown".into()])
                .unwrap(),
            0
        );
        assert_eq!(
            hosts
                .host(env.clone())
                .unwrap()
                .unwrap()
                .retired_intent_count,
            Some(1)
        );

        let id = retired[0].client_request_id.clone();
        assert_eq!(
            hosts
                .discard_retired_intents(env.clone(), vec![id.clone()])
                .unwrap(),
            1
        );
        assert!(hosts.retired_intents(env.clone()).unwrap().is_empty());
        assert_eq!(
            hosts
                .host(env.clone())
                .unwrap()
                .unwrap()
                .retired_intent_count,
            Some(0)
        );
        assert_eq!(hosts.discard_retired_intents(env, vec![id]).unwrap(), 0);
        let _ = fs::remove_dir_all(dir);
    }

    fn shutdowns(dialer: &TestDialer, index: usize) -> usize {
        dialer.opened.lock()[index].shutdowns.load(Ordering::SeqCst)
    }

    #[test]
    fn closing_or_disabling_shuts_the_transport_down_not_just_the_store_stream() {
        let fx = fixture();
        let env = fx.paired().env_id;
        let direct = fx.hosts.connect_host(env.clone()).unwrap();
        public_first(&fx.hosts, &env);
        let public = fx.hosts.connect_host(env.clone()).unwrap();
        assert_eq!((shutdowns(&fx.dialer, 0), shutdowns(&fx.dialer, 1)), (0, 0));

        fx.hosts.disable_direct_public(env.clone()).unwrap();
        assert!(direct.is_closed() && public.is_closed());
        assert_eq!(
            (shutdowns(&fx.dialer, 0), shutdowns(&fx.dialer, 1)),
            (1, 1),
            "a disable reaches every session of the host, whatever route it dialed"
        );

        let again = fx.hosts.connect_host(env).unwrap();
        again.close();
        again.close();
        assert_eq!(shutdowns(&fx.dialer, 2), 1, "a plain close shuts down once");
    }

    struct Blocking {
        entered: std::sync::mpsc::Sender<()>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl crate::session::MobileObserver for Blocking {
        fn on_snapshot(&self, _snapshot: crate::records::MobileSnapshot) {
            let _ = self.entered.send(());
            let _ = self.release.lock().recv();
        }
    }

    #[test]
    fn a_blocked_observer_on_one_retired_session_does_not_delay_the_next_transport_shutdown() {
        let fx = fixture();
        let env = fx.paired().env_id;
        let first = fx.hosts.connect_host(env.clone()).unwrap();
        let _second = fx.hosts.connect_host(env.clone()).unwrap();
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release_tx, release) = std::sync::mpsc::channel();
        let observer = Box::new(Blocking {
            entered: entered_tx,
            release: Mutex::new(release),
        });
        let subscriber = std::thread::spawn(move || first.subscribe(observer));
        entered
            .recv_timeout(Duration::from_secs(5))
            .expect("the first session's observer is inside its callback");

        let (hosts, forgotten) = (fx.hosts.clone(), env.clone());
        let forgetting = std::thread::spawn(move || hosts.forget_host(forgotten));
        let second_down = fx.dialer.opened.lock()[1].events.clone();
        let reached = second_down.lock().recv_timeout(Duration::from_secs(3));
        release_tx.send(()).unwrap();
        subscriber.join().unwrap().unwrap();
        forgetting.join().unwrap().unwrap();
        assert!(
            reached.is_ok(),
            "the second transport was shut down while the first session waited on its observer"
        );
    }

    #[cfg(unix)]
    #[test]
    fn handles_through_a_symlinked_directory_share_one_store() {
        let dir = temp_dir();
        let dialer = fixture().dialer;
        let a = open(Some(&dir), &dialer);
        let link = temp_dir();
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        let b = open(Some(&link), &dialer);
        let env = pair_via(&a, &dialer).env_id;
        public_first(&b, &env);

        let session = a.connect_host(env.clone()).expect("connect through a");
        assert!(
            Arc::ptr_eq(&a.store, &b.store),
            "one store per real directory"
        );
        b.disable_direct_public(env).unwrap();
        assert!(
            session.is_closed(),
            "b's disable closes the session a opened"
        );
        let _ = fs::remove_file(link);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_lost_flush_receipt_is_one_retired_request_and_discarding_it_removes_both_records() {
        let fx = fixture();
        let first = fx.paired();
        let env = first.env_id.clone();
        let old = fx.hosts.connect_host(env.clone()).unwrap();
        old.set_offline(true);
        let queued = enqueue(&old, "hello");
        let mut batch = LocalBatch::new(old.scope().clone());
        batch.put_intents.push(akort_client::PendingIntent {
            client_request_id: queued.client_request_id.clone(),
            method: "send".into(),
            payload: vec![1],
        });
        fx.rt
            .block_on(fx.hosts.store.storage.commit(batch))
            .unwrap();

        let pending = fx.pair_qr_for_existing(&env);
        let second = confirm(&fx.hosts, pending.pending_id);
        assert_eq!(
            second.retired_intent_count,
            Some(1),
            "one request, not two rows"
        );
        let retired = fx.hosts.retired_intents(env.clone()).unwrap();
        assert_eq!(retired.len(), 1);
        assert_eq!(retired[0].body, "hello");

        let id = queued.client_request_id;
        assert_eq!(
            fx.hosts
                .discard_retired_intents(env.clone(), vec![id])
                .unwrap(),
            1
        );
        let scope = old.scope().clone();
        let storage = &fx.hosts.store.storage;
        assert!(storage.list_offline_queue(&scope).unwrap().is_empty());
        assert!(
            fx.rt
                .block_on(storage.load(scope))
                .unwrap()
                .intents
                .is_empty(),
            "the intent cannot resurrect the discarded request"
        );
        assert_eq!(
            fx.hosts.host(env).unwrap().unwrap().retired_intent_count,
            Some(0)
        );
    }

    #[test]
    fn a_late_pin_mismatch_from_a_replaced_enrollment_marks_nothing() {
        let dir = temp_dir();
        let dialer = fixture().dialer;
        let hosts = open(Some(&dir), &dialer);
        let env = pair_via(&hosts, &dialer).env_id;

        let fresh = Arc::new(Mutex::new(None));
        let (hook_hosts, hook_dialer, hook_env, slot) =
            (hosts.clone(), dialer.clone(), env.clone(), fresh.clone());
        *dialer.during_connect.lock() = Some(Box::new(move || {
            pair_via(&hook_hosts, &hook_dialer);
            *slot.lock() = Some(hook_hosts.connect_host(hook_env).unwrap());
            *hook_dialer.connect_error.lock() =
                Some(MobileError::from(ClientError::SpkiPinMismatch));
        }));
        let error = hosts
            .connect_host(env.clone())
            .err()
            .expect("the dial fails");
        assert!(matches!(error, MobileError::PinMismatch { .. }));

        assert_eq!(
            hosts.host(env).unwrap().unwrap().status,
            MobileHostStatus::Ready,
            "the old dial's verdict is not about the new enrollment"
        );
        let fresh = fresh.lock().take().unwrap();
        assert!(!fresh.is_closed(), "and its healthy session stays up");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn only_a_real_rotation_starts_a_generation_and_only_its_own_session_survives() {
        let fx = fixture();
        let env = fx.paired().env_id;
        let first = fx.hosts.connect_host(env.clone()).unwrap();
        advance(&fx, 7 * 24 * 3_600);
        let second = fx.hosts.connect_host(env.clone()).unwrap();
        assert!(
            !first.is_closed() && !second.is_closed(),
            "the origin's routine re-sign (same seq, later not_after) disturbs no session"
        );

        // Stored pins one rotation behind what the host serves: the next adoption is a real rotation.
        fx.hosts
            .mutate(|hosts| {
                hosts.get_mut(&env).unwrap().rotation_seq = 0;
                Ok(())
            })
            .unwrap();
        let third = fx.hosts.connect_host(env.clone()).unwrap();
        assert!(
            first.is_closed() && second.is_closed(),
            "sessions dialed under the replaced record are shut down"
        );
        assert!(!third.is_closed());
        assert_eq!(stored_rotation(&fx, &env).0, 1);

        let generation = fx.hosts.store.lock().generation(&env);
        let stale = fx
            .hosts
            .adopt_pins(&env, generation - 1, &third, host_pins(&fx))
            .unwrap_err();
        assert!(matches!(stale, MobileError::Conflict { .. }), "{stale:?}");
        let state = fx.hosts.store.lock();
        assert_eq!(
            state
                .sessions
                .iter()
                .map(|s| s.generation)
                .collect::<Vec<_>>(),
            [generation],
            "only the rotating session moved to the new generation"
        );
    }

    #[test]
    fn retired_intents_survive_without_a_storage_dir_and_include_unreceipted_requests() {
        let fx = fixture();
        let first = fx.paired();
        let env = first.env_id.clone();
        let old = fx.hosts.connect_host(env.clone()).unwrap();
        old.set_offline(true);
        enqueue(&old, "hello");
        let mut batch = LocalBatch::new(old.scope().clone());
        batch.put_intents.push(akort_client::PendingIntent {
            client_request_id: "req-uncertain".into(),
            method: "pause_tree".into(),
            payload: vec![1],
        });
        fx.rt
            .block_on(fx.hosts.store.storage.commit(batch))
            .unwrap();

        let pending = fx.pair_qr_for_existing(&env);
        let second = confirm(&fx.hosts, pending.pending_id);
        assert_ne!(second.device_id, first.device_id);
        assert!(old.is_closed());
        assert_eq!(second.retired_intent_count, Some(2));

        let retired = fx.hosts.retired_intents(env.clone()).unwrap();
        assert_eq!(
            retired
                .iter()
                .map(|e| (e.body.as_str(), e.device_id.as_str()))
                .collect::<Vec<_>>(),
            [
                ("hello", first.device_id.as_str()),
                ("pause_tree", first.device_id.as_str())
            ]
        );

        let session = fx.hosts.connect_host(env.clone()).unwrap();
        assert!(
            fx.rt
                .block_on(fx.hosts.store.storage.load(session.scope().clone()))
                .unwrap()
                .intents
                .is_empty(),
            "the new identity inherits no intent"
        );
        let ids = retired.into_iter().map(|e| e.client_request_id).collect();
        assert_eq!(
            fx.hosts.discard_retired_intents(env.clone(), ids).unwrap(),
            2
        );
        assert!(fx.hosts.retired_intents(env.clone()).unwrap().is_empty());
        assert_eq!(
            fx.hosts.host(env).unwrap().unwrap().retired_intent_count,
            Some(0)
        );
    }

    fn stored_rotation(fx: &Fixture, env: &str) -> (u64, u64, Vec<u8>) {
        let inner = fx.hosts.inner.lock();
        let host = &inner.hosts[env];
        (
            host.rotation_seq,
            host.current_not_after_ms,
            host.rotation_record.clone(),
        )
    }

    fn host_pins(fx: &Fixture) -> v1::HostPins {
        fx.rt
            .block_on(fx.dialer.shadow().get_host_pins(v1::GetHostPinsRequest {}))
            .expect("pins")
            .pins
            .expect("pins")
    }

    fn advance(fx: &Fixture, seconds: i64) {
        let controls = fx.dialer.shadow.lock().1.clone();
        fx.rt
            .block_on(controls.inject(ScenarioInput::AdvanceClock { seconds }))
            .expect("advance clock");
    }

    #[test]
    fn connect_persists_a_resigned_record_with_a_later_not_after() {
        let fx = fixture();
        let env = fx.paired().env_id;
        let first = stored_rotation(&fx, &env);
        assert!(first.1 > 0, "pairing records the rotation order");

        advance(&fx, 7 * 24 * 3_600);
        fx.hosts.connect_host(env.clone()).expect("connect").close();
        let second = stored_rotation(&fx, &env);
        assert_eq!(second.0, first.0);
        assert!(second.1 > first.1, "not_after moved forward");
        assert_ne!(
            second.2, first.2,
            "the newer signed record replaced the old one"
        );
        let Ok(BackendMode::GrpcTls {
            pins: Some(pins), ..
        }) = mode_of(&fx.hosts, &env)
        else {
            panic!("expected pinned TLS");
        };
        assert_eq!(pins.rotation_record, second.2);
    }

    #[test]
    fn an_older_or_forged_record_is_never_persisted() {
        let fx = fixture();
        let env = fx.paired().env_id;
        let old = host_pins(&fx);
        advance(&fx, 7 * 24 * 3_600);
        let session = fx.hosts.connect_host(env.clone()).expect("connect");
        let kept = stored_rotation(&fx, &env);
        let adopt = |pins| {
            let generation = fx.hosts.store.lock().generation(&env);
            fx.hosts.adopt_pins(&env, generation, &session, pins)
        };

        assert_eq!(adopt(old.clone()), Ok(false), "stale");
        assert_eq!(adopt(host_pins(&fx)), Ok(false), "same record");

        let mut newer = host_pins(&fx);
        let rotation = newer.spki_rotation.as_mut().unwrap();
        rotation.current_not_after_ms += 1_000;
        assert!(
            adopt(newer.clone()).is_err(),
            "edited fields break the signature"
        );
        newer.spki_rotation.as_mut().unwrap().origin_ed25519_sig[0] ^= 1;
        assert!(adopt(newer).is_err());
        let mut stranger = host_pins(&fx);
        stranger.ed25519_pub = vec![9; 32];
        assert!(matches!(
            adopt(stranger),
            Err(MobileError::Unauthorized { .. })
        ));
        assert_eq!(stored_rotation(&fx, &env), kept);
    }

    #[test]
    fn a_failed_refresh_leaves_the_connection_up_and_the_stored_pins_alone() {
        let fx = fixture();
        let env = fx.paired().env_id;
        let kept = stored_rotation(&fx, &env);
        advance(&fx, 7 * 24 * 3_600);
        fx.hosts
            .inner
            .lock()
            .hosts
            .get_mut(&env)
            .unwrap()
            .origin_ed25519_pub = vec![9; 32];

        let session = fx
            .hosts
            .connect_host(env.clone())
            .expect("the connect still succeeds");
        assert!(!session.is_closed());
        session.close();
        assert_eq!(stored_rotation(&fx, &env), kept);
    }

    #[test]
    fn a_direct_host_connects_over_pinned_tls() {
        let fx = fixture();
        let env = fx.paired().env_id;
        fx.hosts.connect_host(env).expect("connect").close();
        assert!(matches!(
            fx.dialer.last_mode.lock().take(),
            Some(BackendMode::GrpcTls { pins: Some(_), .. })
        ));
    }

    #[test]
    fn client_errors_map_to_the_pairing_and_pin_kinds() {
        assert!(matches!(
            MobileError::from(ClientError::SpkiPinMismatch),
            MobileError::PinMismatch { .. }
        ));
        for (client, mobile) in [
            (
                akort_client::PairingFailure::WrongCode,
                MobilePairingFailure::WrongCode,
            ),
            (
                akort_client::PairingFailure::Expired,
                MobilePairingFailure::Expired,
            ),
            (
                akort_client::PairingFailure::LockedOut,
                MobilePairingFailure::LockedOut,
            ),
            (
                akort_client::PairingFailure::NotFound,
                MobilePairingFailure::NotFound,
            ),
            (
                akort_client::PairingFailure::Invalid,
                MobilePairingFailure::Invalid,
            ),
        ] {
            assert_eq!(
                MobileError::from(ClientError::Pairing(client)),
                MobileError::Pairing { failure: mobile }
            );
        }
    }

    fn direct_hop() -> MobileRouteHop {
        MobileRouteHop {
            kind: MobileRouteKind::DirectTls,
            endpoint: ADDRESS.to_owned(),
        }
    }

    fn fixture_offer(dialer: &Arc<TestDialer>) -> v1::CreatePairingOfferResponse {
        build_runtime()
            .unwrap()
            .block_on(
                dialer
                    .shadow()
                    .create_pairing_offer(v1::CreatePairingOfferRequest {
                        requested_scopes: vec!["read".into(), "write".into()],
                        ..Default::default()
                    }),
            )
            .unwrap()
    }

    struct FailingSecretStore {
        fail_writes: bool,
    }

    impl SecureSecretStore for FailingSecretStore {
        fn get_secret(&self, _key: String) -> Result<Option<String>, MobileError> {
            Ok(None)
        }

        fn set_secret(&self, _key: String, _value: String) -> Result<(), MobileError> {
            if self.fail_writes {
                Err(MobileError::Storage {
                    message: "keychain locked".to_owned(),
                })
            } else {
                Ok(())
            }
        }

        fn delete_secret(&self, _key: String) -> Result<(), MobileError> {
            Ok(())
        }
    }

    #[test]
    fn persisted_hosts_json_contains_zero_secrets_and_loads_from_secret_store() {
        let dir = temp_dir();
        let dialer = fixture().dialer;
        let first = open(Some(&dir), &dialer);
        let offer = fixture_offer(&dialer);
        let pending = first
            .begin_pairing_qr(qr_text(offer.qr.as_ref().unwrap()), ADDRESS.to_owned())
            .unwrap();
        let host = first.confirm_pairing(pending.pending_id).unwrap();
        let secret_bearer = "sk-akort-super-secret-bearer-token-9f8e7d6c";
        first
            .mutate(|all| {
                all.get_mut(&host.env_id).expect("stored").bearer =
                    Some(Zeroizing::new(secret_bearer.to_owned()));
                Ok(())
            })
            .unwrap();

        let hosts_file = dir.join(format!(
            "hosts__{}__{}.json",
            file_key(PRINCIPAL),
            file_key(DEVICE)
        ));
        let raw_json = fs::read_to_string(&hosts_file).unwrap();
        assert!(
            !raw_json.contains(secret_bearer),
            "bearer token must never be written to JSON"
        );
        assert!(
            !raw_json.contains("\"bearer\""),
            "bearer field must not be serialized to JSON"
        );
        assert!(
            !raw_json.contains("\"enrollment_keys\""),
            "private enrollment keys must not be serialized to JSON"
        );
        assert_eq!(
            dialer.secrets.len(),
            2,
            "enrollment_keys and bearer live in SecureSecretStore"
        );

        let second = open(Some(&dir), &dialer);
        let dial = second.dial_spec(&host.env_id).unwrap();
        assert_eq!(dial.credential.as_deref(), Some(secret_bearer));

        // Opening with an empty secret store must fail closed (cannot dial without Keychain secrets).
        let empty_secrets = Arc::new(InMemorySecretStore::new());
        let without_secrets = MobileHosts::open_with(
            Some(dir.to_string_lossy().into_owned()),
            DEVICE.to_owned(),
            PRINCIPAL.to_owned(),
            "Pixel 9".to_owned(),
            empty_secrets,
            dialer.clone(),
        )
        .unwrap();
        assert!(matches!(
            without_secrets.dial_spec(&host.env_id),
            Err(MobileError::PinMismatch { .. })
        ));

        // Re-confirming deletes old enrollment's secrets, and forgetting deletes the active ones.
        let offer2 = fixture_offer(&dialer);
        let pending2 = second
            .begin_pairing_qr(qr_text(offer2.qr.as_ref().unwrap()), ADDRESS.to_owned())
            .unwrap();
        let _reconfirmed = confirm(&second, pending2.pending_id);
        assert_eq!(
            dialer.secrets.len(),
            2,
            "old enrollment secrets were removed on re-confirmation"
        );
        second.forget_host(host.env_id).unwrap();
        assert!(
            dialer.secrets.is_empty(),
            "all secrets deleted on forget_host"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn secret_store_write_failure_fails_closed_without_persisting_host() {
        let dir = temp_dir();
        let dialer = fixture().dialer;
        let failing = Arc::new(FailingSecretStore { fail_writes: true });
        let hosts = MobileHosts::open_with(
            Some(dir.to_string_lossy().into_owned()),
            DEVICE.to_owned(),
            PRINCIPAL.to_owned(),
            "Pixel 9".to_owned(),
            failing,
            dialer.clone(),
        )
        .unwrap();
        let offer = fixture_offer(&dialer);
        let pending = hosts
            .begin_pairing_qr(qr_text(offer.qr.as_ref().unwrap()), ADDRESS.to_owned())
            .unwrap();
        let err = hosts.confirm_pairing(pending.pending_id).unwrap_err();
        assert!(matches!(err, MobileError::Storage { .. }));
        assert!(hosts.hosts().unwrap().is_empty());
        let hosts_file = dir.join(format!(
            "hosts__{}__{}.json",
            file_key(PRINCIPAL),
            file_key(DEVICE)
        ));
        assert!(
            !hosts_file.exists(),
            "JSON must not be written when SecureSecretStore fails"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn hosts_json_with_a_missing_or_unknown_field_is_refused_and_left_untouched() {
        let dir = temp_dir();
        let dialer = fixture().dialer;
        let env = pair_via(&open(Some(&dir), &dialer), &dialer).env_id;
        let hosts_file = dir.join(format!(
            "hosts__{}__{}.json",
            file_key(PRINCIPAL),
            file_key(DEVICE)
        ));
        let written: serde_json::Value =
            serde_json::from_slice(&fs::read(&hosts_file).unwrap()).unwrap();
        let refusal = |change: &dyn Fn(&mut serde_json::Map<String, serde_json::Value>)| {
            let mut hosts = written.clone();
            change(hosts[&env].as_object_mut().unwrap());
            let bytes = serde_json::to_vec(&hosts).unwrap();
            fs::write(&hosts_file, &bytes).unwrap();
            let opened = MobileHosts::open_with(
                Some(dir.to_string_lossy().into_owned()),
                DEVICE.to_owned(),
                PRINCIPAL.to_owned(),
                "Pixel 9".to_owned(),
                dialer.secrets.clone(),
                dialer.clone(),
            );
            assert_eq!(fs::read(&hosts_file).unwrap(), bytes);
            match opened.map(drop) {
                Err(MobileError::Storage { message }) => message,
                other => panic!("expected a refused hosts file, got {other:?}"),
            }
        };

        let fields: Vec<String> = written[&env].as_object().unwrap().keys().cloned().collect();
        assert_eq!(fields.len(), 16);
        for field in &fields {
            let message = refusal(&|host| drop(host.remove(field)));
            assert!(
                message.contains(&format!("missing field `{field}`")),
                "{message}"
            );
        }
        for field in ["coordination_url", "public", "order"] {
            let message = refusal(&|host| {
                drop(host["modes"].as_object_mut().unwrap().remove(field));
            });
            assert!(
                message.contains(&format!("missing field `{field}`")),
                "{message}"
            );
        }
        for field in ["bearer", "enrollment_keys"] {
            let message = refusal(&|host| drop(host.insert(field.to_owned(), "x".into())));
            assert!(
                message.contains(&format!("unknown field `{field}`")),
                "{message}"
            );
        }
        let message =
            refusal(&|host| drop(host.insert("device_ed25519_pub".into(), vec![1u8; 31].into())));
        assert!(
            message.contains("device_ed25519_pub of 31 bytes"),
            "{message}"
        );

        fs::write(&hosts_file, serde_json::to_vec(&written).unwrap()).unwrap();
        assert!(open(Some(&dir), &dialer).host(env).unwrap().is_some());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_open_handle_refuses_a_hosts_file_that_became_undecodable() {
        let dir = temp_dir();
        let dialer = fixture().dialer;
        let hosts = open(Some(&dir), &dialer);
        let env = pair_via(&hosts, &dialer).env_id;
        let offer = fixture_offer(&dialer);
        let pending = hosts
            .begin_pairing_qr(qr_text(offer.qr.as_ref().unwrap()), ADDRESS.to_owned())
            .unwrap();
        let hosts_file = dir.join(format!(
            "hosts__{}__{}.json",
            file_key(PRINCIPAL),
            file_key(DEVICE)
        ));
        let good = fs::read(&hosts_file).unwrap();
        fs::write(&hosts_file, b"{").unwrap();

        let pairs = dialer.pairs.load(Ordering::SeqCst);
        for refused in [
            hosts.hosts().map(drop),
            hosts.host(env.clone()).map(drop),
            hosts.connect_host(env.clone()).map(drop),
            hosts.retired_intents(env.clone()).map(drop),
            hosts
                .begin_pairing_qr(qr_text(offer.qr.as_ref().unwrap()), ADDRESS.to_owned())
                .map(drop),
            hosts.confirm_pairing(pending.pending_id.clone()).map(drop),
        ] {
            assert!(
                matches!(&refused, Err(MobileError::Storage { message }) if message.contains("decode")),
                "{refused:?}"
            );
        }
        assert_eq!(
            dialer.connects.load(Ordering::SeqCst),
            0,
            "nothing is dialled"
        );
        assert_eq!(dialer.pairs.load(Ordering::SeqCst), pairs);

        fs::write(&hosts_file, good).unwrap();
        assert!(hosts.host(env).unwrap().is_some());
        hosts
            .confirm_pairing(pending.pending_id)
            .expect("a refused confirm keeps the pairing pending");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_undecodable_retired_outbox_is_reported_as_unreadable() {
        let dir = temp_dir();
        let dialer = fixture().dialer;
        let hosts = open(Some(&dir), &dialer);
        let first = pair_via(&hosts, &dialer);
        let env = first.env_id;
        let outbox = MobileDeviceStorage::scope_file(
            &dir,
            &DeviceScope {
                environment_id: env.clone(),
                principal_id: PRINCIPAL.to_owned(),
                device_id: first.device_id,
            },
        );
        fs::write(&outbox, b"{").unwrap();

        assert_eq!(pair_via(&hosts, &dialer).retired_intent_count, None);
        assert_eq!(
            hosts
                .host(env.clone())
                .unwrap()
                .unwrap()
                .retired_intent_count,
            None
        );
        assert_eq!(hosts.hosts().unwrap()[0].retired_intent_count, None);
        assert!(matches!(
            hosts.retired_intents(env.clone()),
            Err(MobileError::Storage { .. })
        ));

        fs::remove_file(&outbox).unwrap();
        assert_eq!(
            hosts.host(env).unwrap().unwrap().retired_intent_count,
            Some(0)
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_host_without_its_enrollment_keys_needs_reconfirmation() {
        let dir = temp_dir();
        let dialer = fixture().dialer;
        let host = pair_via(&open(Some(&dir), &dialer), &dialer);
        assert_eq!(host.status, MobileHostStatus::Ready);
        let without_secrets = MobileHosts::open_with(
            Some(dir.to_string_lossy().into_owned()),
            DEVICE.to_owned(),
            PRINCIPAL.to_owned(),
            "Pixel 9".to_owned(),
            Arc::new(InMemorySecretStore::new()),
            dialer,
        )
        .unwrap();
        assert_eq!(
            without_secrets.host(host.env_id).unwrap().unwrap().status,
            MobileHostStatus::ReconfirmRequired
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn unexpected_callback_error_converts_to_storage_error() {
        let converted: MobileError = uniffi::UnexpectedUniFFICallbackError {
            reason: "KeyStoreException: user not authenticated".into(),
        }
        .into();
        match converted {
            MobileError::Storage { message } => {
                assert!(message.contains("secret store:"));
                assert!(message.contains("KeyStoreException"));
            }
            other => panic!("expected MobileError::Storage, got {other:?}"),
        }
    }

    impl Fixture {
        fn pair_qr_for_existing(&self, env_id: &str) -> MobilePendingPairing {
            let pending = self.pair_qr();
            assert_eq!(pending.env_id, env_id);
            pending
        }
    }
}
