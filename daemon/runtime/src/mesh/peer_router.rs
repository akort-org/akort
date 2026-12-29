//! The one outbound peer client: a per-destination, single-flight cache of pinned TLS + IK sessions.

use std::collections::HashMap;
use std::sync::Arc;

use akort_mesh::canon;
use akort_mesh::tls::{RotationPolicy, SpkiPolicy};
use akort_rpc::v1::environment_service_client::EnvironmentServiceClient;
use akort_rpc::v1::peer_mesh_service_client::PeerMeshServiceClient;
use prost::Message;
use rusqlite::{OptionalExtension, params};
use tonic::Status;
use tonic::transport::Channel;

use super::dialer::{self, DialTarget, Route, RouteKind};
use super::read_auth::{
    self, CacheRow, GatewayRead, GatewayReadRequest, ReadAuthorized, ReadRequest,
};
use super::{ConnCtx, MeshPeer, MeshRuntime, PEER_DEVICE_PREFIX, Scope, credentials, pairing};
use crate::error::DaemonError;
use crate::identity::Actor;
use crate::mesh::DaemonCore;
use crate::v1;
use sha2::Digest;

/// A live session to one destination; cloning shares the same h2 connection.
#[derive(Clone, Debug)]
pub struct PeerSession {
    pub ctx: ConnCtx,
    pub channel: Channel,
}

impl PeerSession {
    pub fn client(&self) -> PeerMeshServiceClient<Channel> {
        PeerMeshServiceClient::new(self.channel.clone())
    }
}

#[derive(Clone)]
struct Cached {
    session: PeerSession,
    authz_epoch: u64,
}

type Slot = Arc<tokio::sync::Mutex<Option<Cached>>>;

/// Lives on `MeshHost`; entries die on revoke or any `peer:<env>` epoch move and redial lazily.
#[derive(Default)]
pub struct PeerRouter {
    slots: parking_lot::Mutex<HashMap<String, Slot>>,
    bootstraps: parking_lot::Mutex<HashMap<String, Backoff>>,
    connected: parking_lot::RwLock<ConnectedHooks>,
}

/// Runs after a new peer session is admitted (dialed or accepted, direct or relay), never on a cache hit.
pub type PeerConnectedHook = Box<HookFn>;
type HookFn = dyn Fn(&Arc<DaemonCore>, &str) + Send + Sync;

#[derive(Default)]
struct ConnectedHooks {
    daemon: std::sync::Weak<DaemonCore>,
    hooks: Vec<Arc<HookFn>>,
}

pub fn on_peer_connected(daemon: &Arc<DaemonCore>, hook: PeerConnectedHook) {
    let mut connected = daemon.mesh().peer_router().connected.write();
    connected.daemon = Arc::downgrade(daemon);
    connected.hooks.push(Arc::from(hook));
}

#[derive(Default)]
struct Backoff {
    in_flight: bool,
    failures: u32,
    retry_at_ms: i64,
}

pub const BOOTSTRAP_BACKOFF_BASE_MS: i64 = 1_000;
pub const BOOTSTRAP_BACKOFF_MAX_MS: i64 = 5 * 60 * 1_000;

/// One SPKI bootstrap in flight per peer; dropping it unsucceeded (error or cancel) arms the backoff.
struct BootstrapAttempt<'a> {
    router: &'a PeerRouter,
    runtime: &'a MeshRuntime,
    env_id: String,
    succeeded: bool,
}

impl BootstrapAttempt<'_> {
    fn succeeded(&mut self) {
        self.succeeded = true;
    }
}

impl Drop for BootstrapAttempt<'_> {
    fn drop(&mut self) {
        let mut bootstraps = self.router.bootstraps.lock();
        let backoff = bootstraps.entry(self.env_id.clone()).or_default();
        backoff.in_flight = false;
        if self.succeeded {
            *backoff = Backoff::default();
        } else {
            backoff.failures = backoff.failures.saturating_add(1);
            let delay = BOOTSTRAP_BACKOFF_BASE_MS
                .saturating_mul(1 << backoff.failures.min(20).saturating_sub(1))
                .min(BOOTSTRAP_BACKOFF_MAX_MS);
            backoff.retry_at_ms = self.runtime.clock().now_ms().saturating_add(delay);
        }
    }
}

impl PeerRouter {
    pub fn new() -> Self {
        Self::default()
    }

    fn slot(&self, env_id: &str) -> Slot {
        self.slots
            .lock()
            .entry(env_id.to_owned())
            .or_default()
            .clone()
    }

    fn begin_bootstrap<'a>(
        &'a self,
        runtime: &'a MeshRuntime,
        env_id: &str,
    ) -> Result<BootstrapAttempt<'a>, Status> {
        let mut bootstraps = self.bootstraps.lock();
        let backoff = bootstraps.entry(env_id.to_owned()).or_default();
        if backoff.in_flight || runtime.clock().now_ms() < backoff.retry_at_ms {
            return Err(Status::unavailable("peer SPKI bootstrap is backing off"));
        }
        backoff.in_flight = true;
        Ok(BootstrapAttempt {
            router: self,
            runtime,
            env_id: env_id.to_owned(),
            succeeded: false,
        })
    }

    /// Drops the cached session (e.g. after a transport error); the next call redials.
    pub fn invalidate(&self, env_id: &str) {
        self.slots.lock().remove(env_id);
    }

    /// The cached session if still authorized, else one `connect` shared by every concurrent caller.
    pub async fn session<F>(
        &self,
        runtime: &MeshRuntime,
        env_id: &str,
        connect: impl FnOnce() -> F,
    ) -> Result<PeerSession, Status>
    where
        F: Future<Output = Result<PeerSession, Status>>,
    {
        let slot = self.slot(env_id);
        let mut cached = slot.lock().await;
        let device_id = format!("{PEER_DEVICE_PREFIX}{env_id}");
        if let Some(entry) = cached.as_ref() {
            let live = entry
                .session
                .ctx
                .mesh_peer
                .as_ref()
                .is_some_and(|peer| runtime.is_live_peer(peer));
            if live && runtime.authz_epoch(&device_id) == entry.authz_epoch {
                return Ok(entry.session.clone());
            }
            *cached = None;
        }
        let authz_epoch = runtime.authz_epoch(&device_id);
        let session = connect().await?;
        *cached = Some(Cached {
            session: session.clone(),
            authz_epoch,
        });
        self.peer_connected(&session.ctx);
        Ok(session)
    }

    /// Spawns every hook for a newly admitted peer session; a panicking hook only ends its own task.
    pub(crate) fn peer_connected(&self, ctx: &ConnCtx) {
        let Some(peer) = ctx.mesh_peer.as_ref() else {
            return;
        };
        let (daemon, hooks) = {
            let connected = self.connected.read();
            (connected.daemon.upgrade(), connected.hooks.clone())
        };
        let (Some(daemon), Ok(runtime)) = (daemon, tokio::runtime::Handle::try_current()) else {
            return;
        };
        for hook in hooks {
            let (daemon, env_id) = (daemon.clone(), peer.env_id.clone());
            runtime.spawn(async move { hook(&daemon, &env_id) });
        }
    }
}

fn dial_status(error: DaemonError) -> Status {
    match error {
        DaemonError::SpkiPinMismatch => Status::permission_denied(error.to_string()),
        other => Status::unavailable(format!("dial failed: {other}")),
    }
}

/// Dials only a destination whose pin is live for exactly `target.remote_static`.
async fn dial_live(
    runtime: &MeshRuntime,
    env_id: &str,
    target: &DialTarget,
) -> Result<PeerSession, DaemonError> {
    let peer = MeshPeer {
        env_id: env_id.to_owned(),
        noise_static: target.remote_static,
    };
    if target.env_id != env_id || !runtime.is_live_peer(&peer) {
        return Err(DaemonError::Invalid(NOT_LINKED.into()));
    }
    let dialed = dialer::dial(target).await?;
    Ok(PeerSession {
        ctx: dialed.ctx,
        channel: dialed.channel,
    })
}

const NOT_LINKED: &str = "peer is not linked or its pin is revoked";

fn connect_status(error: DaemonError) -> Status {
    match error {
        DaemonError::Invalid(message) if message == NOT_LINKED => {
            Status::permission_denied(NOT_LINKED)
        }
        other => dial_status(other),
    }
}

/// TLS that accepts any leaf: only for fetching signed pins, the session is authenticated by the pinned IK static.
#[derive(Debug)]
struct IkAuthenticated;

impl SpkiPolicy for IkAuthenticated {
    fn accepts(&self, _spki_sha256: &[u8; 32], _now_ms: u64) -> bool {
        true
    }
}

/// The route rows' SPKI pins (current and next); no pin accepts nothing.
#[derive(Debug)]
struct RoutePins(Vec<[u8; 32]>);

impl SpkiPolicy for RoutePins {
    fn accepts(&self, spki_sha256: &[u8; 32], _now_ms: u64) -> bool {
        self.0.contains(spki_sha256)
    }
}

struct LivePin {
    ed25519_pub: [u8; 32],
    noise_x25519_pub: [u8; 32],
    rotation_record: Option<Vec<u8>>,
    rotation_seq: u64,
}

struct Resolved {
    target: DialTarget,
    pin: LivePin,
    route_spkis: Vec<[u8; 32]>,
}

fn key32(bytes: Vec<u8>) -> rusqlite::Result<[u8; 32]> {
    bytes.try_into().map_err(|_| {
        rusqlite::Error::InvalidColumnType(0, "key".into(), rusqlite::types::Type::Blob)
    })
}

fn decode_spki(hex: Option<&str>) -> Option<[u8; 32]> {
    hex.and_then(|hex| hex::decode(hex).ok())
        .and_then(|bytes| bytes.try_into().ok())
}

/// A signed rotation record (prost `SpkiRotationRecord`) upgrades the route pins; a bad one fails closed.
fn spki_policy(
    env_id: &str,
    pin: &LivePin,
    rows: &[v1::ConnectionRoute],
) -> Result<Arc<dyn SpkiPolicy>, Status> {
    if let Some(blob) = pin.rotation_record.as_deref() {
        let record = v1::SpkiRotationRecord::decode(blob)
            .map_err(|_| Status::permission_denied("stored rotation record is malformed"))?;
        let policy = RotationPolicy::new(env_id, pin.ed25519_pub);
        policy
            .install(
                pairing::rotation_message(&record).as_bytes(),
                &record.origin_ed25519_sig,
            )
            .map_err(|error| Status::permission_denied(format!("rotation record: {error}")))?;
        return Ok(Arc::new(policy));
    }
    let pins = route_spkis(rows);
    if pins.is_empty() {
        return Err(Status::failed_precondition(
            "no SPKI pin recorded for the peer",
        ));
    }
    Ok(Arc::new(RoutePins(pins)))
}

fn route_spkis(rows: &[v1::ConnectionRoute]) -> Vec<[u8; 32]> {
    rows.iter()
        .flat_map(|route| {
            [
                decode_spki(route.tls_spki_sha256.as_deref()),
                decode_spki(route.next_spki_sha256.as_deref()),
            ]
        })
        .flatten()
        .collect()
}

fn routes(rows: &[v1::ConnectionRoute]) -> Vec<Route> {
    rows.iter()
        .filter_map(|route| {
            let kind = match route.kind() {
                v1::ConnectionRouteKind::Local
                | v1::ConnectionRouteKind::Lan
                | v1::ConnectionRouteKind::Tailscale
                | v1::ConnectionRouteKind::DirectPublic => RouteKind::Direct,
                v1::ConnectionRouteKind::SelfHostedRelay => RouteKind::Tunnel,
                v1::ConnectionRouteKind::Ssh => return None,
            };
            Some(Route {
                kind,
                address: route.address.clone(),
            })
        })
        .collect()
}

/// The single dial recipe: live pin for the IK static, route rows (preferred first) for addresses and SPKI.
pub async fn dial_target(daemon: &DaemonCore, env_id: &str) -> Result<DialTarget, Status> {
    plan(daemon, env_id)
        .await?
        .direct
        .map(|resolved| resolved.target)
        .ok_or_else(|| Status::unavailable("no direct route to the peer"))
}

async fn live_pin(daemon: &DaemonCore, env_id: &str) -> Result<LivePin, Status> {
    let lookup = env_id.to_owned();
    daemon
        .query_ledger(move |sql| {
            Ok(sql
                .prepare_cached(
                    "SELECT ed25519_pub, noise_x25519_pub, rotation_record, rotation_seq
                     FROM mesh_peer_pins WHERE env_id = ?1 AND revoked = 0",
                )?
                .query_row(params![lookup], |row| {
                    Ok(LivePin {
                        ed25519_pub: key32(row.get(0)?)?,
                        noise_x25519_pub: key32(row.get(1)?)?,
                        rotation_record: row.get(2)?,
                        rotation_seq: row.get::<_, i64>(3)?.max(0) as u64,
                    })
                })
                .optional()?)
        })
        .await?
        .ok_or_else(|| Status::permission_denied(NOT_LINKED))
}

/// Direct routes (pinned TLS + IK) when the operator recorded any, and whether a relay route exists.
struct Plan {
    direct: Option<Resolved>,
    tunnel: bool,
}

async fn plan(daemon: &DaemonCore, env_id: &str) -> Result<Plan, Status> {
    if daemon.mesh().host_keys().is_none() {
        return Err(Status::unavailable("host keys are not installed"));
    }
    let pin = live_pin(daemon, env_id).await?;
    let mut rows: Vec<v1::ConnectionRoute> = daemon.read(|state| {
        state
            .rows::<v1::ConnectionRoute>()
            .values()
            .filter(|route| route.environment_id == env_id)
            .cloned()
            .collect()
    });
    rows.sort_by_key(|route| !route.preferred);
    let tunnel = rows
        .iter()
        .any(|route| route.kind() == v1::ConnectionRouteKind::SelfHostedRelay);
    let routes: Vec<Route> = routes(&rows)
        .into_iter()
        .filter(|route| route.kind == RouteKind::Direct)
        .collect();
    if routes.is_empty() {
        return match tunnel {
            true => Ok(Plan {
                direct: None,
                tunnel,
            }),
            false => Err(Status::unavailable("no route to the peer")),
        };
    }
    let target = DialTarget {
        env_id: env_id.to_owned(),
        routes,
        mesh: daemon.mesh().clone(),
        remote_static: pin.noise_x25519_pub,
        spki: spki_policy(env_id, &pin, &rows)?,
    };
    Ok(Plan {
        direct: Some(Resolved {
            target,
            pin,
            route_spkis: route_spkis(&rows),
        }),
        tunnel,
    })
}

/// A session to a linked peer for any service (`PeerMeshService`, `EventStreamService`, ...).
pub async fn peer_session(daemon: &Arc<DaemonCore>, env_id: &str) -> Result<PeerSession, Status> {
    let runtime = daemon.mesh();
    runtime
        .peer_router()
        .session(runtime, env_id, || connect(daemon, env_id))
        .await
}

/// Dial; route-row pins get upgraded to the peer's signed rotation record, and a rotated leaf recovers through it.
async fn connect(daemon: &Arc<DaemonCore>, env_id: &str) -> Result<PeerSession, Status> {
    let runtime = daemon.mesh();
    let plan = plan(daemon, env_id).await?;
    let Some(resolved) = plan.direct else {
        return via_relay(daemon, env_id).await;
    };
    match dial_live(runtime, env_id, &resolved.target).await {
        Ok(session) => {
            if resolved.pin.rotation_record.is_none()
                && let Err(status) = seed_rotation(daemon, env_id, &resolved, &session).await
            {
                tracing::warn!(env = %env_id, %status, "peer rotation record not stored");
            }
            Ok(session)
        }
        Err(DaemonError::SpkiPinMismatch) => recover_rotation(daemon, env_id, &resolved).await,
        Err(error) if relay_fallback(plan.tunnel, &error) => via_relay(daemon, env_id).await,
        Err(error) => Err(connect_status(error)),
    }
}

/// Only an unreachable direct route (refused, network error, connect timeout) may fall back to the relay.
fn relay_fallback(tunnel: bool, error: &DaemonError) -> bool {
    tunnel && dialer::is_unreachable(error)
}

/// Mode 2: the relay carries a fresh IK against the pinned static; the session is admitted like a direct one.
async fn via_relay(daemon: &Arc<DaemonCore>, env_id: &str) -> Result<PeerSession, Status> {
    let (channel, ctx) = super::coord_tunnel::dial_peer_via_relay(daemon, env_id).await?;
    Ok(PeerSession { ctx, channel })
}

/// On a route-pinned session the record must name a leaf the route rows pinned.
async fn seed_rotation(
    daemon: &DaemonCore,
    env_id: &str,
    resolved: &Resolved,
    session: &PeerSession,
) -> Result<u64, Status> {
    let pins = fetch_host_pins(session.channel.clone()).await?;
    let (record, _) = verified_record(env_id, &resolved.pin, &pins)?;
    let pinned = |spki: &[u8]| {
        resolved
            .route_spkis
            .iter()
            .any(|pin| pin.as_slice() == spki)
    };
    if !pinned(&record.current_spki) && !record.next_spki.as_deref().is_some_and(pinned) {
        return Err(Status::permission_denied(
            "rotation record names no route-pinned leaf",
        ));
    }
    persist_rotation(daemon, env_id, &resolved.pin, &record).await
}

/// SPKI mismatch: one bootstrap fetch, and the record is stored only once a redial pinned to it succeeds.
async fn recover_rotation(
    daemon: &DaemonCore,
    env_id: &str,
    resolved: &Resolved,
) -> Result<PeerSession, Status> {
    let runtime = daemon.mesh();
    let mut attempt = runtime.peer_router().begin_bootstrap(runtime, env_id)?;
    let pins = bootstrap_host_pins(runtime, env_id, &resolved.target).await?;
    let (record, policy) = verified_record(env_id, &resolved.pin, &pins)?;
    let pinned = DialTarget {
        spki: Arc::new(policy),
        ..resolved.target.clone()
    };
    let session = dial_live(runtime, env_id, &pinned)
        .await
        .map_err(connect_status)?;
    persist_rotation(daemon, env_id, &resolved.pin, &record).await?;
    attempt.succeeded();
    Ok(session)
}

/// Exactly one `GetHostPins` on a connection never cached or reused; `dial_live` has completed IK
/// against the pinned static (and admission) before the request is sent, and the session drops on return.
async fn bootstrap_host_pins(
    runtime: &MeshRuntime,
    env_id: &str,
    target: &DialTarget,
) -> Result<v1::HostPins, Status> {
    let bootstrap = DialTarget {
        spki: Arc::new(IkAuthenticated),
        ..target.clone()
    };
    let session = dial_live(runtime, env_id, &bootstrap)
        .await
        .map_err(connect_status)?;
    fetch_host_pins(session.channel).await
}

async fn fetch_host_pins(channel: Channel) -> Result<v1::HostPins, Status> {
    EnvironmentServiceClient::new(channel)
        .get_host_pins(v1::GetHostPinsRequest {})
        .await?
        .into_inner()
        .pins
        .ok_or_else(|| Status::permission_denied("peer returned no host pins"))
}

/// Pins signed by the pinned ed25519 key for this env and IK static, carrying a strictly newer record.
fn verified_record(
    env_id: &str,
    pin: &LivePin,
    pins: &v1::HostPins,
) -> Result<(v1::SpkiRotationRecord, RotationPolicy), Status> {
    let forged = || Status::permission_denied("host pins do not verify against the peer pin");
    let message = pairing::host_pins_message(pins)?;
    let fields = canon::verify_host_pins(
        message.as_bytes(),
        &pins.origin_ed25519_sig,
        &pin.ed25519_pub,
    )
    .map_err(|_| forged())?;
    if fields.env_id != env_id || *fields.noise_x25519_pub != pin.noise_x25519_pub {
        return Err(forged());
    }
    let record = pins.spki_rotation.clone().ok_or_else(forged)?;
    let policy = RotationPolicy::new(env_id, pin.ed25519_pub);
    policy
        .install(
            pairing::rotation_message(&record).as_bytes(),
            &record.origin_ed25519_sig,
        )
        .map_err(|_| forged())?;
    if record.rotation_seq <= pin.rotation_seq {
        return Err(Status::failed_precondition(
            "rotation record is not newer than the stored one",
        ));
    }
    Ok((record, policy))
}

/// One writer CAS: stored only if the pin is unchanged and `rotation_seq` strictly increases.
async fn persist_rotation(
    daemon: &DaemonCore,
    env_id: &str,
    pin: &LivePin,
    record: &v1::SpkiRotationRecord,
) -> Result<u64, Status> {
    let seq = record.rotation_seq;
    let (env, ed25519, noise) = (env_id.to_owned(), pin.ed25519_pub, pin.noise_x25519_pub);
    let blob = record.encode_to_vec();
    let moved = daemon
        .host(move |tx| {
            tx.sql()
                .execute(
                    "UPDATE mesh_peer_pins SET rotation_record = ?1, rotation_seq = ?2
                     WHERE env_id = ?3 AND revoked = 0 AND ed25519_pub = ?4 AND noise_x25519_pub = ?5
                       AND rotation_seq < ?2",
                    params![blob, seq as i64, env, ed25519, noise],
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))
        })
        .await?
        .map_err(crate::error::issue_status)?;
    match moved {
        1 => Ok(seq),
        _ => Err(Status::failed_precondition(
            "rotation record is not newer than the stored one",
        )),
    }
}

pub async fn peer_client(
    daemon: &Arc<DaemonCore>,
    env_id: &str,
) -> Result<PeerMeshServiceClient<Channel>, Status> {
    Ok(peer_session(daemon, env_id).await?.client())
}

/// A dead connection drops the cached session (its channel never redials) and is retryable UNAVAILABLE.
fn after_call<T>(
    daemon: &DaemonCore,
    env_id: &str,
    result: Result<tonic::Response<T>, Status>,
) -> Result<T, Status> {
    result.map(tonic::Response::into_inner).map_err(|status| {
        if !connection_failed(&status) {
            return status;
        }
        daemon.mesh().peer_router().invalidate(env_id);
        match status.code() {
            tonic::Code::Unavailable => status,
            _ => Status::unavailable(format!("peer connection lost: {}", status.message())),
        }
    })
}

/// A status the peer sent carries no source error; a local transport failure (h2, IO) does.
fn connection_failed(status: &Status) -> bool {
    status.code() == tonic::Code::Unavailable || std::error::Error::source(status).is_some()
}

/// Gateway relay of an ingress-checked `ForwardSignedCommand`; the destination re-proves everything.
pub async fn relay_forward(
    daemon: &Arc<DaemonCore>,
    envelope: v1::ForwardedCommandEnvelope,
) -> Result<v1::Receipt, Status> {
    let env_id = envelope.target_env_id.clone();
    let mut client = peer_client(daemon, &env_id).await?;
    after_call(
        daemon,
        &env_id,
        client.forward_signed_command(envelope).await,
    )
}

/// Bound on caller-supplied message ids; no shared `client_request_id` bound exists to reuse.
pub const MAX_MESSAGE_ID_LEN: usize = 256;

/// Signs and delivers a `PeerEnvelope`; `message_id` comes from the caller's durable state so retries dedupe.
pub async fn send_peer_message(
    daemon: &Arc<DaemonCore>,
    env_id: &str,
    message_id: &str,
    payload: v1::PeerPayload,
) -> Result<v1::Receipt, Status> {
    let request = signed_delivery(daemon, env_id, message_id, &payload)?;
    deliver(daemon, env_id, request).await
}

#[doc(hidden)]
pub fn signed_delivery(
    daemon: &DaemonCore,
    env_id: &str,
    message_id: &str,
    payload: &v1::PeerPayload,
) -> Result<v1::DeliverPeerMessageRequest, Status> {
    if message_id.is_empty()
        || message_id.len() > MAX_MESSAGE_ID_LEN
        || message_id.chars().any(char::is_control)
    {
        return Err(Status::invalid_argument(
            "message_id must be 1..=256 bytes without control characters",
        ));
    }
    let message_id = message_id.to_owned();
    let keys = daemon
        .mesh()
        .host_keys()
        .ok_or_else(|| Status::unavailable("host keys are not installed"))?;
    let origin = daemon.environment_id().to_owned();
    let sent_at_ms = u64::try_from(daemon.mesh().clock().now_ms()).unwrap_or(0);
    let payload = payload.encode_to_vec();
    let message = canon::peer_envelope(&canon::PeerEnvelopeFields {
        origin_env_id: &origin,
        destination_env_id: env_id,
        message_id: &message_id,
        sent_at_ms,
        payload: &payload,
    });
    let envelope = v1::PeerEnvelope {
        origin_env_id: origin.clone(),
        destination_env_id: env_id.to_owned(),
        message_id: message_id.clone(),
        sent_at: Some(
            canon::timestamp_from_ms(sent_at_ms).map_err(|e| Status::internal(e.to_string()))?,
        ),
        payload,
        origin_ed25519_sig: canon::sign(&keys.ed25519, &message).to_vec(),
    };
    Ok(v1::DeliverPeerMessageRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: peer_client_request_id(&envelope),
            device_id: format!("{PEER_DEVICE_PREFIX}{origin}"),
            target: Some(v1::Target {
                environment_id: env_id.to_owned(),
                ..Default::default()
            }),
            expected_revision: 0,
        }),
        origin_id: origin,
        message_id: message_id.clone(),
        payload_ref: Some(v1::Ref {
            kind: PEER_PAYLOAD_KIND.to_owned(),
            id: message_id,
            revision: 1,
            environment_id: env_id.to_owned(),
        }),
        envelope: Some(envelope),
    })
}

#[doc(hidden)]
pub async fn deliver(
    daemon: &Arc<DaemonCore>,
    env_id: &str,
    request: v1::DeliverPeerMessageRequest,
) -> Result<v1::Receipt, Status> {
    let session = peer_session(daemon, env_id).await?;
    let mut client = EnvironmentServiceClient::new(session.channel);
    let receipt = after_call(daemon, env_id, client.deliver_peer_message(request).await)?;
    delivered(receipt)
}

/// Only a Completed receipt means applied; a rejection is final, anything else is retried with the same message_id.
fn delivered(receipt: v1::Receipt) -> Result<v1::Receipt, Status> {
    match receipt.phase() {
        v1::ReceiptPhase::Completed => Ok(receipt),
        v1::ReceiptPhase::Rejected => {
            let code = receipt
                .issue
                .as_ref()
                .and_then(|issue| issue.code)
                .and_then(|code| v1::IssueCode::try_from(code).ok())
                .map_or("ISSUE_CODE_UNKNOWN", |code| code.as_str_name());
            Err(Status::failed_precondition(code))
        }
        _ => Err(Status::unavailable(
            "peer message is not applied yet; retry with the same message_id",
        )),
    }
}

/// One signed envelope's command id (v7-shaped for `parse_request_id`; its timestamp bits are meaningless).
/// A re-signed retry gets a new id and dedupes on the receiver's `(origin, message_id)` inbox row instead.
pub fn peer_client_request_id(envelope: &v1::PeerEnvelope) -> String {
    let mut digest = sha2::Sha256::new();
    let parts: [&[u8]; 5] = [
        b"akort-peer-msg-v1",
        envelope.origin_env_id.as_bytes(),
        envelope.destination_env_id.as_bytes(),
        envelope.message_id.as_bytes(),
        &envelope.origin_ed25519_sig,
    ];
    for part in parts {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part);
    }
    let bytes: [u8; 16] = digest.finalize()[..16].try_into().unwrap_or_default();
    uuid::Builder::from_bytes(bytes)
        .with_version(uuid::Version::SortRand)
        .with_variant(uuid::Variant::RFC4122)
        .into_uuid()
        .to_string()
}

/// Applies an accepted inbox row, then completes it; `receipt` must be the inbox command's own answer to `request`.
pub async fn settle_delivered(
    daemon: &Arc<DaemonCore>,
    request: &v1::DeliverPeerMessageRequest,
    receipt: v1::Receipt,
) -> Result<v1::Receipt, Status> {
    if receipt.phase() != v1::ReceiptPhase::Accepted {
        return Ok(receipt);
    }
    apply_peer_payload(daemon, request).await?;
    let (origin, message_id) = (request.origin_id.clone(), request.message_id.clone());
    daemon
        .host(move |tx| {
            super::peer_envelope::complete_peer_message(tx, &origin, &message_id).map(drop)
        })
        .await?
        .map_err(crate::error::issue_status)?;
    Ok(v1::Receipt {
        phase: Some(v1::ReceiptPhase::Completed as i32),
        ..receipt
    })
}

/// Idempotent effects of a verified envelope; an already-applied effect (`Stale`) counts as done.
async fn apply_peer_payload(
    daemon: &Arc<DaemonCore>,
    request: &v1::DeliverPeerMessageRequest,
) -> Result<(), Status> {
    crate::failpoint_async!(
        daemon.mesh(),
        super::failpoint::Point::PeerMessageAfterInbox
    )
    .map_err(|error| Status::unavailable(error.to_string()))?;
    let envelope = request
        .envelope
        .as_ref()
        .ok_or_else(|| Status::invalid_argument("envelope is required"))?;
    let payload = v1::PeerPayload::decode(envelope.payload.as_slice())
        .map_err(|_| Status::invalid_argument("malformed PeerPayload"))?;
    match payload.kind {
        Some(v1::peer_payload::Kind::OwnerChanged(message)) => {
            match credentials::apply_owner_changed(daemon, &envelope.origin_env_id, message).await {
                Ok(()) | Err(credentials::CredentialError::Stale(_)) => Ok(()),
                Err(error) => Err(error.into()),
            }
        }
        // Applied by `remote::deliver_peer_message` inside the inbox writer tx, before this runs.
        Some(
            v1::peer_payload::Kind::CancelAck(_) | v1::peer_payload::Kind::DispatchHeartbeat(_),
        )
        | None => Ok(()),
    }
}

/// `IssueReadChallenge`: issued here for this host; for a linked peer, a device's own request is relayed one hop.
pub async fn issue_read_challenge(
    daemon: &Arc<DaemonCore>,
    actor: &Actor,
    ctx: &ConnCtx,
    request: v1::IssueReadChallengeRequest,
) -> Result<v1::IssueReadChallengeResponse, Status> {
    if request.destination_env_id == daemon.environment_id() {
        return read_auth::issue_read_challenge(daemon, ctx, request).await;
    }
    if ctx.mesh_peer.is_some() {
        return Err(Status::permission_denied(
            "a relayed challenge request is not relayed again",
        ));
    }
    if actor.device != request.device_id {
        return Err(Status::permission_denied(
            "a device requests only its own read challenge",
        ));
    }
    let env_id = request.destination_env_id.clone();
    let session = peer_session(daemon, &env_id).await?;
    let mut client = EnvironmentServiceClient::new(session.channel);
    after_call(daemon, &env_id, client.issue_read_challenge(request).await)
}

pub const PEER_PAYLOAD_KIND: &str = "peer_payload";
pub const GET_RECEIPT_METHOD: &str = "/akort.v1.MissionService/GetReceipt";

/// Gateway half of `ForwardSignedRead`; `actor` must be the authenticated caller on `ctx`.
pub async fn gateway_read(
    daemon: &Arc<DaemonCore>,
    ctx: &ConnCtx,
    actor: &Actor,
    request: v1::ForwardSignedReadRequest,
) -> Result<v1::ForwardSignedReadResponse, Status> {
    let request_sha256 = canon::sha256(&request.request_payload);
    let scope_digest = read_scope(&request.service_method, &request.request_payload)?;
    let read = ReadRequest {
        method: &request.service_method,
        request_sha256: &request_sha256,
        scope: Scope::Read,
        scope_digest: &scope_digest,
    };
    let gateway = GatewayReadRequest {
        gateway_read_proof: request.gateway_read_proof.as_ref(),
        read_proof: request.read_proof.as_ref(),
        read,
        live_tail: true,
    };
    let authorized = match read_auth::authorize_gateway_read(daemon, ctx, actor, gateway).await? {
        GatewayRead::Upstream { authorized } => authorized,
        GatewayRead::Hit { .. } => {
            return Err(Status::internal(
                "forwarded reads are never served from cache",
            ));
        }
    };
    let env_id = authorized.destination_env_id.clone();
    let method = request.service_method.clone();
    let relayed = v1::ForwardSignedReadRequest {
        gateway_read_proof: None,
        ..request
    };
    let mut client = peer_client(daemon, &env_id).await?;
    let response = after_call(daemon, &env_id, client.forward_signed_read(relayed).await)?;
    let grant = response
        .cache_grant
        .as_ref()
        .ok_or_else(|| Status::permission_denied("destination returned no cache read grant"))?;
    let row = CacheRow {
        kind: &method,
        entity_id: &hex::encode(request_sha256),
        stream_epoch: response
            .at
            .as_ref()
            .map_or("", |at| at.stream_epoch.as_str()),
        cursor: response.at.as_ref().map_or(0, |at| at.cursor),
        body: &response.response_payload,
    };
    read_auth::store_upstream_grant(daemon, &authorized, grant, row).await?;
    Ok(response)
}

/// Destination half of `ForwardSignedRead`; `relay` must be the live pinned peer on `ctx`, and `get_receipt` runs only as the proof's verified actor.
pub async fn destination_read<F>(
    daemon: &Arc<DaemonCore>,
    ctx: &ConnCtx,
    relay: &Actor,
    request: v1::ForwardSignedReadRequest,
    get_receipt: impl FnOnce(Actor, v1::ReceiptQuery) -> F,
) -> Result<v1::ForwardSignedReadResponse, Status>
where
    F: Future<Output = Result<v1::ReceiptLookup, Status>>,
{
    let proof = request
        .read_proof
        .as_ref()
        .ok_or_else(|| Status::unauthenticated("read_proof is required"))?;
    let request_sha256 = canon::sha256(&request.request_payload);
    let scope_digest = read_scope(&request.service_method, &request.request_payload)?;
    let read = ReadRequest {
        method: &request.service_method,
        request_sha256: &request_sha256,
        scope: Scope::Read,
        scope_digest: &scope_digest,
    };
    let authorized = read_auth::verify_read_proof(daemon, ctx, relay, proof, read).await?;
    let response_payload = execute_read(
        &authorized,
        &request.service_method,
        &request.request_payload,
        get_receipt,
    )
    .await?;
    let keys = daemon
        .mesh()
        .host_keys()
        .ok_or_else(|| Status::unavailable("host keys are not installed"))?;
    let now = u64::try_from(daemon.mesh().clock().now_ms()).unwrap_or(0);
    Ok(v1::ForwardSignedReadResponse {
        response_payload,
        at: None,
        cache_grant: Some(read_auth::sign_cache_read_grant(
            &keys.ed25519,
            &authorized,
            0,
            now,
        )?),
    })
}

/// The scope a forwarded read's proofs must sign; the same allowlist as `execute_read`.
#[doc(hidden)]
pub fn read_scope(service_method: &str, payload: &[u8]) -> Result<[u8; 32], Status> {
    match service_method {
        GET_RECEIPT_METHOD => v1::ReceiptQuery::decode(payload)
            .map(|query| read_auth::receipt_scope_digest(&query))
            .map_err(|_| Status::invalid_argument("malformed ReceiptQuery")),
        _ => Err(Status::permission_denied("read is not forwardable")),
    }
}

/// The forwardable read surface: each arm runs as exactly the proof's device and principal.
#[doc(hidden)]
pub async fn execute_read<F>(
    authorized: &ReadAuthorized,
    service_method: &str,
    payload: &[u8],
    get_receipt: impl FnOnce(Actor, v1::ReceiptQuery) -> F,
) -> Result<Vec<u8>, Status>
where
    F: Future<Output = Result<v1::ReceiptLookup, Status>>,
{
    let actor = Actor::device(
        authorized.principal_id.clone(),
        authorized.device_id.clone(),
    );
    match service_method {
        GET_RECEIPT_METHOD => {
            let query = v1::ReceiptQuery::decode(payload)
                .map_err(|_| Status::invalid_argument("malformed ReceiptQuery"))?;
            Ok(get_receipt(actor, query).await?.encode_to_vec())
        }
        _ => Err(Status::permission_denied("read is not forwardable")),
    }
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    use super::test_support::*;
    use super::*;
    use crate::mesh::host_keys::HostKeys;
    use crate::mesh::open_core::open_core;
    use crate::mesh::test_host::CoreConfig;
    use crate::mesh::transport::test_support::{FixedSpki, pin};
    use crate::mesh::transport::{accept_connection, acceptor};
    use crate::mesh::{MeshEffect, MeshHost, PeerPin, clock, pin_peer};
    use crate::test_support::TempDir;

    fn open(dir: &TempDir, env: &str) -> Arc<DaemonCore> {
        open_core(CoreConfig::new(&dir.0).with_environment(env, env)).expect("open core")
    }

    fn runtime_with_keys() -> MeshHost {
        let runtime = MeshHost::new(Arc::new(clock::FakeBootClock::new(0)));
        runtime
            .install_host_keys(Arc::new(HostKeys::generate().expect("keys")))
            .expect("install");
        runtime
    }

    fn noise_pub(runtime: &MeshHost) -> [u8; 32] {
        runtime.host_keys().expect("keys").noise.public
    }

    /// A bare TLS + IK h2 acceptor that counts admitted connections.
    /// Counts admitted connections, h2 requests, and connections that ended.
    struct Peer {
        runtime: MeshHost,
        addr: std::net::SocketAddr,
        accepted: Arc<AtomicUsize>,
        requests: Arc<AtomicUsize>,
        closed: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<()>>,
    }

    async fn peer() -> Peer {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let runtime = runtime_with_keys();
        let accepted = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let (closed_tx, closed) = tokio::sync::mpsc::unbounded_channel();
        let (srv, count, seen) = (runtime.clone(), accepted.clone(), requests.clone());
        tokio::spawn(async move {
            let keys = srv.host_keys().expect("keys");
            let acceptor = acceptor(&keys).expect("acceptor");
            while let Ok((tcp, _)) = listener.accept().await {
                if let Ok(io) = accept_connection(tcp, &acceptor, &keys, &srv).await {
                    count.fetch_add(1, Ordering::SeqCst);
                    let (seen, closed_tx) = (seen.clone(), closed_tx.clone());
                    tokio::spawn(async move {
                        let service = hyper::service::service_fn(move |_req| {
                            seen.fetch_add(1, Ordering::SeqCst);
                            async {
                                Ok::<_, std::convert::Infallible>(http::Response::new(
                                    http_body_util::Empty::<bytes::Bytes>::new(),
                                ))
                            }
                        });
                        let _ = hyper::server::conn::http2::Builder::new(
                            hyper_util::rt::TokioExecutor::new(),
                        )
                        .serve_connection(TokioIo::new(io), service)
                        .await;
                        let _ = closed_tx.send(());
                    });
                }
            }
        });
        Peer {
            runtime,
            addr,
            accepted,
            requests,
            closed: tokio::sync::Mutex::new(closed),
        }
    }

    /// The dialer's runtime pins the peer as `env-b`; the peer pins it as `env-a`.
    fn linked(peer: &Peer) -> (MeshHost, DialTarget) {
        let local = runtime_with_keys();
        pin(&peer.runtime, "env-a", noise_pub(&local));
        pin(&local, "env-b", noise_pub(&peer.runtime));
        let keys = peer.runtime.host_keys().expect("keys");
        let target = DialTarget {
            env_id: "env-b".into(),
            routes: vec![Route {
                kind: RouteKind::Direct,
                address: peer.addr.to_string(),
            }],
            mesh: local.clone(),
            remote_static: keys.noise.public,
            spki: Arc::new(FixedSpki(keys.tls_leaf.spki_sha256)),
        };
        (local, target)
    }

    async fn session(
        router: &PeerRouter,
        runtime: &MeshRuntime,
        target: &DialTarget,
        resolves: &AtomicUsize,
    ) -> Result<PeerSession, Status> {
        router
            .session(runtime, "env-b", || async {
                resolves.fetch_add(1, Ordering::SeqCst);
                dial_live(runtime, "env-b", target)
                    .await
                    .map_err(connect_status)
            })
            .await
    }

    #[tokio::test]
    async fn reuses_one_session_and_concurrent_callers_share_one_dial() {
        let peer = peer().await;
        let (runtime, target) = linked(&peer);
        let router = PeerRouter::new();
        let resolves = AtomicUsize::new(0);
        let call = || session(&router, &runtime, &target, &resolves);
        let sessions = tokio::join!(call(), call(), call(), call(), call(), call());
        for result in [
            sessions.0, sessions.1, sessions.2, sessions.3, sessions.4, sessions.5,
        ] {
            result.expect("concurrent session");
        }
        session(&router, &runtime, &target, &resolves)
            .await
            .expect("cached");
        assert_eq!(resolves.load(Ordering::SeqCst), 1);
        assert_eq!(peer.accepted.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn revoke_and_epoch_moves_invalidate_then_redial_lazily() {
        let peer = peer().await;
        let (runtime, target) = linked(&peer);
        let router = PeerRouter::new();
        let resolves = AtomicUsize::new(0);
        session(&router, &runtime, &target, &resolves)
            .await
            .expect("dial");

        runtime.bump_authz_epoch("peer:env-b");
        session(&router, &runtime, &target, &resolves)
            .await
            .expect("redial after epoch move");
        assert_eq!(peer.accepted.load(Ordering::SeqCst), 2);

        runtime.apply_for_test(MeshEffect::PeerRevoked("env-b".into()));
        let err = session(&router, &runtime, &target, &resolves)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        assert_eq!(
            peer.accepted.load(Ordering::SeqCst),
            2,
            "a revoked peer is never dialed"
        );

        pin(&runtime, "env-b", noise_pub(&peer.runtime));
        session(&router, &runtime, &target, &resolves)
            .await
            .expect("relinked");
        router.invalidate("env-b");
        session(&router, &runtime, &target, &resolves)
            .await
            .expect("after invalidate");
        assert_eq!(peer.accepted.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn unknown_or_mismatched_peers_fail_closed_without_dialing() {
        let peer = peer().await;
        let (runtime, mut target) = linked(&peer);
        let router = PeerRouter::new();
        let resolves = AtomicUsize::new(0);
        target.remote_static = [0xee; 32];
        let err = session(&router, &runtime, &target, &resolves)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        let err = router
            .session(&runtime, "env-z", || async {
                Err(Status::permission_denied("unknown"))
            })
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        assert_eq!(peer.accepted.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn dial_target_fails_closed_for_unknown_revoked_unrouted_or_bad_rotation() {
        let (dir_a, dir_b) = (TempDir::new("peer-router"), TempDir::new("peer-router"));
        let (a, b) = (open(&dir_a, "env-a"), open(&dir_b, "env-b"));
        assert_eq!(
            dial_target(&a, "env-b").await.unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
        link(&a, &b, None).await;
        assert_eq!(
            dial_target(&a, "env-b").await.unwrap_err().code(),
            tonic::Code::Unavailable
        );
        link(&a, &b, Some("127.0.0.1:9".into())).await;
        dial_target(&a, "env-b").await.expect("routed target");

        a.host(|tx| {
            tx.sql()
                .execute("UPDATE mesh_peer_pins SET rotation_record = x'0a03656e76' WHERE env_id = 'env-b'", [])
                .expect("bad rotation");
            Ok(())
        })
        .await
        .expect("host")
        .expect("tamper");
        assert_eq!(
            dial_target(&a, "env-b").await.unwrap_err().code(),
            tonic::Code::PermissionDenied
        );

        a.host(|tx| crate::mesh::revoke_peer_pin(tx, "env-b"))
            .await
            .expect("host")
            .expect("revoke");
        assert_eq!(
            peer_client(&a, "env-b").await.unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
    }

    #[test]
    fn peer_client_request_ids_are_deterministic_uuid_v7() {
        let envelope = v1::PeerEnvelope {
            origin_env_id: "env-a".into(),
            destination_env_id: "env-b".into(),
            message_id: "cancel_ack:d1:1".into(),
            origin_ed25519_sig: vec![1; 64],
            ..Default::default()
        };
        let id = peer_client_request_id(&envelope);
        assert_eq!(id, peer_client_request_id(&envelope.clone()));
        let resigned = v1::PeerEnvelope {
            origin_ed25519_sig: vec![2; 64],
            ..envelope
        };
        assert_ne!(id, peer_client_request_id(&resigned));
        akort_proto::parse_request_id("client_request_id", &id).expect("v7");
    }

    /// `a` pins `env-b` as `noise` with a route to `address` pinned to `spki`.
    async fn pin_route(a: &Arc<DaemonCore>, pin: PeerPin, address: String, spki: [u8; 32]) {
        a.host(move |tx| {
            pin_peer(tx, &pin, 0)?;
            tx.put(v1::ConnectionRoute {
                r#ref: Some(tx.make_ref("routes", "route-env-b-lan", 1)),
                environment_id: "env-b".into(),
                kind: Some(v1::ConnectionRouteKind::Lan as i32),
                address,
                preferred: true,
                tls_spki_sha256: Some(hex::encode(spki)),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("route");
    }

    #[tokio::test]
    async fn a_mitm_with_another_leaf_and_static_gets_no_request_and_the_pin_is_unchanged() {
        let dir_b = TempDir::new("peer-router");
        let b = open(&dir_b, "env-b");
        let mitm = peer().await;
        let dir_a = TempDir::new("peer-router");
        let a = open(&dir_a, "env-a");
        let b_spki = b.mesh().host_keys().expect("keys").tls_leaf.spki_sha256;
        pin_route(&a, peer_pin(&b, "env-b"), mitm.addr.to_string(), b_spki).await;

        assert!(peer_session(&a, "env-b").await.is_err());
        assert_eq!(
            mitm.accepted.load(Ordering::SeqCst),
            0,
            "IK fails before any request"
        );
        assert_eq!(mitm.requests.load(Ordering::SeqCst), 0);
        assert_eq!(stored_rotation(&a).await, (0, None));
    }

    #[tokio::test]
    async fn a_bootstrap_sends_one_request_drops_its_connection_and_backs_off() {
        let dir_a = TempDir::new("peer-router");
        let a = open(&dir_a, "env-a");
        let target = peer().await;
        pin(
            &target.runtime,
            "env-a",
            a.mesh().host_keys().expect("keys").noise.public,
        );
        let identity = PeerPin {
            env_id: "env-b".into(),
            ed25519_pub: target
                .runtime
                .host_keys()
                .expect("keys")
                .ed25519
                .verifying_key()
                .to_bytes(),
            noise_x25519_pub: noise_pub(&target.runtime),
            sealing_x25519_pub: [3; 32],
            revoked: false,
        };
        pin_route(&a, identity, target.addr.to_string(), [9; 32]).await;

        assert!(
            peer_session(&a, "env-b").await.is_err(),
            "no valid pins served"
        );
        assert_eq!(target.accepted.load(Ordering::SeqCst), 1);
        assert_eq!(
            target.requests.load(Ordering::SeqCst),
            1,
            "exactly one GetHostPins"
        );
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            target.closed.lock().await.recv(),
        )
        .await
        .expect("bootstrap connection dropped")
        .expect("closed");

        let backing_off = peer_session(&a, "env-b").await.unwrap_err();
        assert_eq!(
            backing_off.code(),
            tonic::Code::Unavailable,
            "{backing_off}"
        );
        assert_eq!(target.accepted.load(Ordering::SeqCst), 1);
        assert_eq!(target.requests.load(Ordering::SeqCst), 1);
        assert_eq!(stored_rotation(&a).await, (0, None));
    }

    #[test]
    fn only_a_completed_receipt_counts_as_delivered() {
        let receipt = |phase: v1::ReceiptPhase, issue: Option<v1::IssueCode>| v1::Receipt {
            phase: Some(phase as i32),
            issue: issue.map(|code| v1::Issue {
                code: Some(code as i32),
                ..Default::default()
            }),
            ..Default::default()
        };
        delivered(receipt(v1::ReceiptPhase::Completed, None)).expect("delivered");
        for pending in [v1::ReceiptPhase::Accepted, v1::ReceiptPhase::Failed] {
            let err = delivered(receipt(pending, None)).unwrap_err();
            assert_eq!(
                err.code(),
                tonic::Code::Unavailable,
                "{pending:?} is retryable"
            );
        }
        let conflict = delivered(receipt(
            v1::ReceiptPhase::Rejected,
            Some(v1::IssueCode::IdempotencyConflict),
        ))
        .unwrap_err();
        assert_eq!(conflict.code(), tonic::Code::FailedPrecondition);
        assert_eq!(conflict.message(), "ISSUE_CODE_IDEMPOTENCY_CONFLICT");
    }

    async fn add_route(
        daemon: &DaemonCore,
        kind: v1::ConnectionRouteKind,
        address: &str,
        spki: Option<[u8; 32]>,
    ) {
        let address = address.to_owned();
        daemon
            .host(move |tx| {
                let id = format!("route-env-b-{}", kind.as_str_name());
                tx.put(v1::ConnectionRoute {
                    r#ref: Some(tx.make_ref("routes", &id, 1)),
                    environment_id: "env-b".into(),
                    kind: Some(kind as i32),
                    preferred: kind != v1::ConnectionRouteKind::SelfHostedRelay,
                    coordination_url: (kind == v1::ConnectionRouteKind::SelfHostedRelay)
                        .then(|| address.clone()),
                    address,
                    tls_spki_sha256: spki.map(hex::encode),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("route");
    }

    async fn pinned_b(a: &DaemonCore, noise: [u8; 32]) {
        let pin = PeerPin {
            env_id: "env-b".into(),
            ed25519_pub: [1; 32],
            noise_x25519_pub: noise,
            sealing_x25519_pub: [3; 32],
            revoked: false,
        };
        a.host(move |tx| pin_peer(tx, &pin, 0))
            .await
            .expect("host")
            .expect("pin");
    }

    fn mode_2_off(status: &Status) -> bool {
        status.code() == tonic::Code::Unavailable && status.message().contains("Mode 2")
    }

    #[tokio::test]
    async fn a_tunnel_only_or_unreachable_direct_peer_goes_through_the_relay() {
        let dir = TempDir::new("peer-router");
        let a = open(&dir, "env-a");
        pinned_b(&a, [7; 32]).await;
        add_route(
            &a,
            v1::ConnectionRouteKind::SelfHostedRelay,
            "https://coord.invalid",
            None,
        )
        .await;
        let err = peer_session(&a, "env-b").await.unwrap_err();
        assert!(mode_2_off(&err), "tunnel-only dials the relay: {err}");

        let closed = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = closed.local_addr().expect("addr").to_string();
        drop(closed);
        add_route(&a, v1::ConnectionRouteKind::Lan, &address, Some([9; 32])).await;
        let err = peer_session(&a, "env-b").await.unwrap_err();
        assert!(
            mode_2_off(&err),
            "an unreachable direct route falls back: {err}"
        );
    }

    #[tokio::test]
    async fn an_spki_mismatch_or_revocation_never_falls_back_to_the_relay() {
        let dir = TempDir::new("peer-router");
        let a = open(&dir, "env-a");
        let target = peer().await;
        pin(
            &target.runtime,
            "env-a",
            a.mesh().host_keys().expect("keys").noise.public,
        );
        pinned_b(&a, noise_pub(&target.runtime)).await;
        add_route(
            &a,
            v1::ConnectionRouteKind::Lan,
            &target.addr.to_string(),
            Some([9; 32]),
        )
        .await;
        add_route(
            &a,
            v1::ConnectionRouteKind::SelfHostedRelay,
            "https://coord.invalid",
            None,
        )
        .await;

        let err = peer_session(&a, "env-b").await.unwrap_err();
        assert!(
            !mode_2_off(&err),
            "SPKI mismatch recovers or fails, never relays: {err}"
        );
        assert_eq!(
            target.requests.load(Ordering::SeqCst),
            1,
            "it took the rotation bootstrap"
        );

        a.host(|tx| crate::mesh::revoke_peer_pin(tx, "env-b"))
            .await
            .expect("host")
            .expect("revoke");
        let err = peer_session(&a, "env-b").await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err}");
    }

    #[test]
    fn only_an_unreachable_direct_route_falls_back_to_the_relay() {
        use std::io::{Error, ErrorKind};
        let timeout = || DaemonError::Io(Error::new(ErrorKind::TimedOut, "connect timed out"));
        assert!(
            relay_fallback(true, &timeout()),
            "a connect timeout falls back"
        );
        assert!(relay_fallback(
            true,
            &DaemonError::Io(ErrorKind::ConnectionRefused.into())
        ));
        assert!(
            !relay_fallback(false, &timeout()),
            "no relay route, no fallback"
        );
        for never in [
            DaemonError::SpkiPinMismatch,
            DaemonError::MeshHandshake("IK failed".into()),
            DaemonError::Invalid(NOT_LINKED.into()),
        ] {
            assert!(!relay_fallback(true, &never), "{never}");
        }
    }

    #[test]
    fn only_local_transport_failures_drop_the_cached_session() {
        assert!(connection_failed(&Status::unavailable(
            "peer is restarting"
        )));
        let io = std::io::Error::new(std::io::ErrorKind::BrokenPipe, "session closed");
        assert!(connection_failed(&Status::from_error(Box::new(io))));
        assert!(!connection_failed(&Status::permission_denied("refused")));
        assert!(!connection_failed(&Status::unknown("a handler said so")));
    }
}
