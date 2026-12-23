//! The one outbound peer client: a per-destination, single-flight cache of pinned TLS + IK sessions.

use std::collections::HashMap;
use std::sync::Arc;

use akort_mesh::canon;
use akort_mesh::tls::{RotationPolicy, SpkiPolicy};
use akort_proto::v1::environment_service_client::EnvironmentServiceClient;
use akort_proto::v1::peer_mesh_service_client::PeerMeshServiceClient;
use prost::Message;
use rusqlite::{OptionalExtension, params};
use tonic::Status;
use tonic::transport::Channel;

use super::dialer::{self, DialTarget, Route, RouteKind};
use super::read_auth::{
    self, CacheRow, GatewayRead, GatewayReadRequest, ReadAuthorized, ReadRequest,
};
use super::{
    ConnCtx, MeshPeer, MeshRuntime, PEER_DEVICE_PREFIX, Scope, conn_ctx, credentials, pairing,
};
use crate::daemon::Actor;
use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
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

/// Lives on `MeshRuntime`; entries die on revoke or any `peer:<env>` epoch move and redial lazily.
#[derive(Default)]
pub struct PeerRouter {
    slots: parking_lot::Mutex<HashMap<String, Slot>>,
    bootstraps: parking_lot::Mutex<HashMap<String, Backoff>>,
    connected: parking_lot::RwLock<ConnectedHooks>,
}

/// Runs after a new peer session is admitted (dialed or accepted, direct or relay), never on a cache hit.
pub type PeerConnectedHook = Box<HookFn>;
type HookFn = dyn Fn(&Arc<AkortDaemon>, &str) + Send + Sync;

#[derive(Default)]
struct ConnectedHooks {
    daemon: std::sync::Weak<AkortDaemon>,
    hooks: Vec<Arc<HookFn>>,
}

pub fn on_peer_connected(daemon: &Arc<AkortDaemon>, hook: PeerConnectedHook) {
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
pub async fn dial_target(daemon: &AkortDaemon, env_id: &str) -> Result<DialTarget, Status> {
    plan(daemon, env_id)
        .await?
        .direct
        .map(|resolved| resolved.target)
        .ok_or_else(|| Status::unavailable("no direct route to the peer"))
}

async fn live_pin(daemon: &AkortDaemon, env_id: &str) -> Result<LivePin, Status> {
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

async fn plan(daemon: &AkortDaemon, env_id: &str) -> Result<Plan, Status> {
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
pub async fn peer_session(daemon: &Arc<AkortDaemon>, env_id: &str) -> Result<PeerSession, Status> {
    let runtime = daemon.mesh();
    runtime
        .peer_router()
        .session(runtime, env_id, || connect(daemon, env_id))
        .await
}

/// Dial; route-row pins get upgraded to the peer's signed rotation record, and a rotated leaf recovers through it.
async fn connect(daemon: &Arc<AkortDaemon>, env_id: &str) -> Result<PeerSession, Status> {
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
async fn via_relay(daemon: &Arc<AkortDaemon>, env_id: &str) -> Result<PeerSession, Status> {
    let (channel, ctx) = super::coord_tunnel::dial_peer_via_relay(daemon, env_id).await?;
    Ok(PeerSession { ctx, channel })
}

/// On a route-pinned session the record must name a leaf the route rows pinned.
async fn seed_rotation(
    daemon: &AkortDaemon,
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
    daemon: &AkortDaemon,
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
    daemon: &AkortDaemon,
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
    daemon: &Arc<AkortDaemon>,
    env_id: &str,
) -> Result<PeerMeshServiceClient<Channel>, Status> {
    Ok(peer_session(daemon, env_id).await?.client())
}

/// A dead connection drops the cached session (its channel never redials) and is retryable UNAVAILABLE.
fn after_call<T>(
    daemon: &AkortDaemon,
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
    daemon: &Arc<AkortDaemon>,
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
    daemon: &Arc<AkortDaemon>,
    env_id: &str,
    message_id: &str,
    payload: v1::PeerPayload,
) -> Result<v1::Receipt, Status> {
    let request = signed_delivery(daemon, env_id, message_id, &payload)?;
    deliver(daemon, env_id, request).await
}

fn signed_delivery(
    daemon: &AkortDaemon,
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

async fn deliver(
    daemon: &Arc<AkortDaemon>,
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

/// Receiver: the deduped inbox row commits pending; effects run until it is marked completed, so a crash heals on retry.
pub async fn receive_peer_message(
    daemon: &Arc<AkortDaemon>,
    actor: &Actor,
    ctx: &ConnCtx,
    request: v1::DeliverPeerMessageRequest,
) -> Result<v1::Receipt, Status> {
    let receipt = daemon.submit_from(actor, ctx, request.clone()).await?;
    if receipt.phase() != v1::ReceiptPhase::Accepted {
        return Ok(receipt);
    }
    apply_peer_payload(daemon, &request).await?;
    let (origin, message_id) = (request.origin_id.clone(), request.message_id.clone());
    daemon
        .host(move |tx| crate::remote::complete_peer_message(tx, &origin, &message_id).map(drop))
        .await?
        .map_err(crate::error::issue_status)?;
    Ok(v1::Receipt {
        phase: Some(v1::ReceiptPhase::Completed as i32),
        ..receipt
    })
}

/// Idempotent effects of a verified envelope; an already-applied effect (`Stale`) counts as done.
async fn apply_peer_payload(
    daemon: &Arc<AkortDaemon>,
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
    daemon: &Arc<AkortDaemon>,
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

/// `ForwardSignedRead`: a live pinned peer is the relaying gateway (destination hop); anyone else is ingress.
pub async fn forward_signed_read(
    daemon: &Arc<AkortDaemon>,
    request: tonic::Request<v1::ForwardSignedReadRequest>,
) -> Result<v1::ForwardSignedReadResponse, Status> {
    let ctx = conn_ctx(&request);
    if let Some(peer) = ctx
        .mesh_peer
        .as_ref()
        .filter(|peer| daemon.mesh().is_live_peer(peer))
    {
        let relay = Actor::device(peer.device_id(), peer.device_id());
        return destination_read(daemon, &ctx, &relay, request.into_inner()).await;
    }
    let actor = super::forward::caller(daemon, &request, &ctx).await?;
    gateway_read(daemon, &ctx, &actor, request.into_inner()).await
}

async fn gateway_read(
    daemon: &Arc<AkortDaemon>,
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

async fn destination_read(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    relay: &Actor,
    request: v1::ForwardSignedReadRequest,
) -> Result<v1::ForwardSignedReadResponse, Status> {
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
        daemon,
        &authorized,
        &request.service_method,
        &request.request_payload,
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
fn read_scope(service_method: &str, payload: &[u8]) -> Result<[u8; 32], Status> {
    match service_method {
        GET_RECEIPT_METHOD => v1::ReceiptQuery::decode(payload)
            .map(|query| read_auth::receipt_scope_digest(&query))
            .map_err(|_| Status::invalid_argument("malformed ReceiptQuery")),
        _ => Err(Status::permission_denied("read is not forwardable")),
    }
}

/// The forwardable read surface: each arm runs as exactly the proof's device and principal.
async fn execute_read(
    daemon: &Arc<AkortDaemon>,
    authorized: &ReadAuthorized,
    service_method: &str,
    payload: &[u8],
) -> Result<Vec<u8>, Status> {
    let actor = Actor::device(
        authorized.principal_id.clone(),
        authorized.device_id.clone(),
    );
    match service_method {
        GET_RECEIPT_METHOD => {
            let query = v1::ReceiptQuery::decode(payload)
                .map_err(|_| Status::invalid_argument("malformed ReceiptQuery"))?;
            Ok(daemon.get_receipt(&actor, query).await?.encode_to_vec())
        }
        _ => Err(Status::permission_denied("read is not forwardable")),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ed25519_dalek::SigningKey;
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    use super::*;
    use crate::daemon::DaemonConfig;
    use crate::mesh::host_keys::HostKeys;
    use crate::mesh::transport::tests::{FixedSpki, pin};
    use crate::mesh::transport::{self, accept_connection, acceptor};
    use crate::mesh::{MeshEffect, PeerPin, clock, pin_peer};

    fn runtime_with_keys() -> MeshRuntime {
        let runtime = MeshRuntime::new(Arc::new(clock::FakeBootClock::new(0)));
        runtime
            .install_host_keys(Arc::new(HostKeys::generate().expect("keys")))
            .expect("install");
        runtime
    }

    fn noise_pub(runtime: &MeshRuntime) -> [u8; 32] {
        runtime.host_keys().expect("keys").noise.public
    }

    /// A bare TLS + IK h2 acceptor that counts admitted connections.
    /// Counts admitted connections, h2 requests, and connections that ended.
    struct Peer {
        runtime: MeshRuntime,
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
    fn linked(peer: &Peer) -> (MeshRuntime, DialTarget) {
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

        runtime.apply_all(std::iter::once(MeshEffect::PeerRevoked("env-b".into())));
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

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("akort-peer-router-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open(dir: &TempDir, env: &str) -> Arc<AkortDaemon> {
        AkortDaemon::open(DaemonConfig::new(&dir.0).with_environment(env, env))
            .expect("open daemon")
    }

    fn open_clocked(
        dir: &TempDir,
        env: &str,
        clock: &Arc<clock::FakeBootClock>,
    ) -> Arc<AkortDaemon> {
        AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_environment(env, env)
                .with_mesh_clock(clock.clone()),
        )
        .expect("open daemon")
    }

    fn peer_pin(daemon: &AkortDaemon, env_id: &str) -> PeerPin {
        let keys = daemon.mesh().host_keys().expect("keys");
        PeerPin {
            env_id: env_id.into(),
            ed25519_pub: keys.ed25519.verifying_key().to_bytes(),
            noise_x25519_pub: keys.noise.public,
            sealing_x25519_pub: keys.sealing_pub(),
            revoked: false,
        }
    }

    async fn link(from: &Arc<AkortDaemon>, to: &Arc<AkortDaemon>, address: Option<String>) {
        let spki = to.mesh().host_keys().expect("keys").tls_leaf.spki_sha256;
        link_pinned(from, to, address, spki).await;
    }

    /// Links with an explicit route-row SPKI pin (a stale one models a peer that rotated its leaf).
    async fn link_pinned(
        from: &Arc<AkortDaemon>,
        to: &Arc<AkortDaemon>,
        address: Option<String>,
        spki: [u8; 32],
    ) {
        let pin = peer_pin(to, to.environment_id());
        let spki = hex::encode(spki);
        from.host(move |tx| {
            pin_peer(tx, &pin, 0)?;
            if let Some(address) = address {
                let id = format!("route-{}-lan", pin.env_id);
                tx.put(v1::ConnectionRoute {
                    r#ref: Some(tx.make_ref("routes", &id, 1)),
                    environment_id: pin.env_id.clone(),
                    kind: Some(v1::ConnectionRouteKind::Lan as i32),
                    address,
                    preferred: true,
                    tls_spki_sha256: Some(spki),
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("link");
    }

    async fn serve(daemon: &Arc<AkortDaemon>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let daemon = daemon.clone();
        tokio::spawn(transport::serve_tls_listener_with_shutdown(
            daemon,
            listener,
            std::future::pending(),
        ));
        addr.to_string()
    }

    #[tokio::test]
    async fn dial_target_fails_closed_for_unknown_revoked_unrouted_or_bad_rotation() {
        let (dir_a, dir_b) = (TempDir::new(), TempDir::new());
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

    #[tokio::test]
    async fn peer_session_reaches_a_real_daemon_over_tls_and_ik() {
        let (dir_a, dir_b) = (TempDir::new(), TempDir::new());
        let (a, b) = (open(&dir_a, "env-a"), open(&dir_b, "env-b"));
        let address = serve(&b).await;
        link(&b, &a, None).await;
        link(&a, &b, Some(address)).await;

        let session = peer_session(&a, "env-b").await.expect("session");
        let pins = EnvironmentServiceClient::new(session.channel.clone())
            .get_host_pins(v1::GetHostPinsRequest {})
            .await
            .expect("relayed rpc")
            .into_inner()
            .pins
            .expect("pins");
        assert_eq!(pins.env_id, "env-b");
        let again = peer_session(&a, "env-b").await.expect("cached");
        assert_eq!(again.ctx.binding, session.ctx.binding);
    }

    fn host_receipts(daemon: &AkortDaemon) -> usize {
        daemon.read(|state| state.rows::<v1::HostReceipt>().len())
    }

    async fn served_pair() -> (TempDir, TempDir, Arc<AkortDaemon>, Arc<AkortDaemon>) {
        let (dir_a, dir_b) = (TempDir::new(), TempDir::new());
        let (a, b) = (open(&dir_a, "env-a"), open(&dir_b, "env-b"));
        let address = serve(&b).await;
        link(&b, &a, None).await;
        link(&a, &b, Some(address)).await;
        (dir_a, dir_b, a, b)
    }

    /// Delivery-mechanics payload with no effect: a dispatch kind would need a seeded dispatch,
    /// since `remote::deliver_peer_message` now applies it in the inbox tx.
    fn payload() -> v1::PeerPayload {
        v1::PeerPayload::default()
    }

    /// `b` tracks account `acct` owned by `a` at epoch 1; the message moves it to `env-c` at epoch 2.
    async fn owner_changed(a: &AkortDaemon, b: &AkortDaemon) -> v1::PeerPayload {
        b.mesh()
            .install_credentials(Arc::new(credentials::LeaseStore::new(None)))
            .ok();
        b.host(|tx| {
            tx.sql()
                .execute(
                    "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, updated_at_ms)
                     VALUES ('acct', 'env-a', 1, 0)",
                    [],
                )
                .expect("account");
            Ok(())
        })
        .await
        .expect("host")
        .expect("account");
        let digest = [0; 32];
        let fields = canon::PurgeProofFields {
            version: 1,
            transfer_id: "t1",
            account: "acct",
            old_owner_env: "env-a",
            successor_env: "env-c",
            old_epoch: 1,
            new_epoch: 2,
            purged_at_ms: 0,
            tombstone_digest: &digest,
        };
        let signed = canon::purge_proof(&fields).expect("canonical");
        let keys = a.mesh().host_keys().expect("keys");
        let proof = v1::PurgeProof {
            version: 1,
            transfer_id: "t1".into(),
            account: "acct".into(),
            old_owner_env: "env-a".into(),
            successor_env: "env-c".into(),
            old_epoch: 1,
            new_epoch: 2,
            purged_at_ms: 0,
            tombstone_digest: digest.to_vec(),
            signature: canon::sign(&keys.ed25519, &signed).to_vec(),
        };
        v1::PeerPayload {
            kind: Some(v1::peer_payload::Kind::OwnerChanged(
                v1::CredentialOwnerChanged {
                    account: "acct".into(),
                    new_epoch: 2,
                    new_owner_env: "env-c".into(),
                    proof: Some(proof),
                },
            )),
        }
    }

    async fn owner_epoch(daemon: &AkortDaemon) -> i64 {
        daemon
            .query_ledger(|sql| {
                Ok(
                    sql.query_row("SELECT owner_epoch FROM credential_accounts", [], |row| {
                        row.get(0)
                    })?,
                )
            })
            .await
            .expect("epoch")
    }

    #[tokio::test]
    async fn owner_changed_applies_once_and_a_crash_after_the_inbox_heals_on_retry() {
        let (_da, _db, a, b) = served_pair().await;
        let change = owner_changed(&a, &b).await;
        let id = "owner_changed:acct:2";
        let signed = signed_delivery(&a, "env-b", id, &change).expect("sign");
        b.mesh()
            .failpoints()
            .crash(super::super::failpoint::Point::PeerMessageAfterInbox);
        let crashed = deliver(&a, "env-b", signed.clone()).await;
        assert!(crashed.is_err(), "no receipt before the apply");
        let pending = host_receipt(&b, id).expect("inbox row committed");
        assert_eq!(phase(&pending), v1::ReceiptPhase::Accepted);
        assert_eq!((host_receipts(&b), owner_epoch(&b).await), (1, 1));

        let same_bytes = deliver(&a, "env-b", signed.clone())
            .await
            .expect("byte-identical retry applies");
        assert_eq!(owner_epoch(&b).await, 2);
        let inbox = host_receipt(&b, id).expect("completed row");
        assert_eq!(phase(&inbox), v1::ReceiptPhase::Completed);
        assert_eq!(inbox.r#ref, pending.r#ref);
        let again = deliver(&a, "env-b", signed)
            .await
            .expect("byte-identical replay");
        let resigned = send_peer_message(&a, "env-b", id, change)
            .await
            .expect("re-signed retry");
        for receipt in [&same_bytes, &again, &resigned] {
            assert_eq!(receipt.result, inbox.r#ref, "the original HostReceipt ref");
        }
        assert_eq!(
            host_receipt(&b, id),
            Some(inbox.clone()),
            "entity untouched"
        );
        assert_eq!(
            (host_receipts(&b), owner_epoch(&b).await),
            (1, 2),
            "one application"
        );

        let conflict = send_peer_message(&a, "env-b", id, payload()).await;
        assert!(is_idempotency_conflict(&conflict), "{conflict:?}");
        assert_eq!(host_receipt(&b, id), Some(inbox));
        assert_eq!(owner_epoch(&b).await, 2);
    }

    fn host_receipt(daemon: &AkortDaemon, message_id: &str) -> Option<v1::HostReceipt> {
        daemon.read(|state| {
            state
                .rows::<v1::HostReceipt>()
                .values()
                .find(|row| row.origin_environment_id == "env-a" && row.message_id == message_id)
                .cloned()
        })
    }

    fn phase(row: &v1::HostReceipt) -> v1::ReceiptPhase {
        row.receipt
            .as_ref()
            .map_or(v1::ReceiptPhase::Accepted, |inner| inner.phase())
    }

    fn is_idempotency_conflict(result: &Result<v1::Receipt, Status>) -> bool {
        let code = v1::IssueCode::IdempotencyConflict;
        match result {
            Ok(receipt) => receipt.issue.as_ref().and_then(|issue| issue.code) == Some(code as i32),
            Err(status) => status.message().contains(code.as_str_name()),
        }
    }

    #[tokio::test]
    async fn a_bad_owner_changed_withholds_the_receipt() {
        let (_da, _db, a, b) = served_pair().await;
        let mut payload = owner_changed(&a, &b).await;
        if let Some(v1::peer_payload::Kind::OwnerChanged(message)) = payload.kind.as_mut() {
            message.new_epoch = 3;
        }
        let err = send_peer_message(&a, "env-b", "owner_changed:acct:3", payload)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err}");
        assert_eq!(owner_epoch(&b).await, 1);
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

    #[tokio::test]
    async fn peer_messages_apply_once_and_tampered_or_revoked_leave_no_row() {
        let (_da, _db, a, b) = served_pair().await;
        assert_eq!(
            send_peer_message(&a, "env-b", "", payload())
                .await
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );
        let signed = signed_delivery(&a, "env-b", "cancel_ack:d1:1", &payload()).expect("sign");
        let first = deliver(&a, "env-b", signed.clone()).await.expect("deliver");
        let same_bytes = deliver(&a, "env-b", signed)
            .await
            .expect("byte-identical retry");
        assert_eq!(
            first, same_bytes,
            "a byte-identical retry replays the same receipt"
        );
        let resigned = send_peer_message(&a, "env-b", "cancel_ack:d1:1", payload())
            .await
            .expect("re-signed retry");
        assert_eq!(
            first.result, resigned.result,
            "a re-signed retry lands on the same inbox row"
        );
        assert_eq!(host_receipts(&b), 1);

        let mut tampered =
            signed_delivery(&a, "env-b", "cancel_ack:d1:2", &payload()).expect("sign");
        if let Some(envelope) = tampered.envelope.as_mut() {
            envelope.payload.push(0);
        }
        assert!(deliver(&a, "env-b", tampered).await.is_err());
        assert_eq!(host_receipts(&b), 1);

        b.host(|tx| crate::mesh::revoke_peer_pin(tx, "env-a"))
            .await
            .expect("host")
            .expect("revoke");
        let refused = send_peer_message(&a, "env-b", "cancel_ack:d1:3", payload()).await;
        let refused = match refused {
            Err(status) if status.code() == tonic::Code::Unavailable => {
                send_peer_message(&a, "env-b", "cancel_ack:d1:3", payload()).await
            }
            other => other,
        };
        assert!(refused.is_err());
        assert_eq!(host_receipts(&b), 1);
    }

    #[tokio::test]
    async fn relayed_forward_reaches_the_destination_checks() {
        let (_da, _db, a, _b) = served_pair().await;
        let envelope = v1::ForwardedCommandEnvelope {
            target_env_id: "env-b".into(),
            ..Default::default()
        };
        let err = relay_forward(&a, envelope).await.unwrap_err();
        assert_ne!(
            err.code(),
            tonic::Code::Unavailable,
            "relayed to env-b: {err}"
        );
        assert!(peer_session(&a, "env-b").await.is_ok());
    }

    fn device(id: &str, seed: u8) -> (SigningKey, crate::mesh::DeviceGrant) {
        let key = SigningKey::from_bytes(&[seed; 32]);
        let grant = crate::mesh::DeviceGrant {
            device_id: id.into(),
            principal_id: "owner".into(),
            ed25519_pub: key.verifying_key().to_bytes(),
            x25519_pub: [seed.wrapping_add(100); 32],
            scopes: crate::mesh::ScopeSet::of(&[Scope::Read, Scope::Forward]),
            revoked: false,
        };
        (key, grant)
    }

    async fn register(daemon: &AkortDaemon, grant: &crate::mesh::DeviceGrant) {
        let grant = grant.clone();
        daemon
            .host(move |tx| crate::mesh::insert_device_key(tx, &grant, b"cert", 0).map(|_| ()))
            .await
            .expect("host")
            .expect("register");
    }

    fn read_proof(
        key: &SigningKey,
        grant: &crate::mesh::DeviceGrant,
        now: u64,
        binding: [u8; 32],
        nonce: &[u8],
        payload: &[u8],
    ) -> v1::DeviceReadProof {
        let interest = read_scope(GET_RECEIPT_METHOD, payload).expect("receipt scope");
        let request_sha256 = canon::sha256(payload);
        let message = canon::device_read_proof(&canon::DeviceReadProofFields {
            device_id: &grant.device_id,
            principal_id: &grant.principal_id,
            destination_env_id: "env-b",
            method: GET_RECEIPT_METHOD,
            request_sha256: &request_sha256,
            subscription_id: None,
            interest_scope_digest: &interest,
            channel_binding_hash: &binding,
            read_nonce: nonce,
            issued_at_ms: now,
            expires_at_ms: now + 60_000,
        });
        v1::DeviceReadProof {
            device_id: grant.device_id.clone(),
            principal_id: grant.principal_id.clone(),
            destination_env_id: "env-b".into(),
            subscription_id: None,
            interest_scope_digest: interest.to_vec(),
            channel_binding_hash: binding.to_vec(),
            read_nonce: nonce.to_vec(),
            issued_at: canon::timestamp_from_ms(now).ok(),
            expires_at: canon::timestamp_from_ms(now + 60_000).ok(),
            device_ed25519_sig: canon::sign(key, &message).to_vec(),
            method: GET_RECEIPT_METHOD.into(),
            request_sha256: request_sha256.to_vec(),
        }
    }

    struct Forwarded {
        request: v1::ForwardSignedReadRequest,
        device_hop: ConnCtx,
        challenge: Vec<u8>,
    }

    /// A device read of `receipt_device`'s receipt on `b`: a fresh `b` challenge and an `h_cg` hop `hop` to `a`.
    async fn forwarded(
        a: &Arc<AkortDaemon>,
        b: &Arc<AkortDaemon>,
        key: &SigningKey,
        grant: &crate::mesh::DeviceGrant,
        receipt_device: &str,
        hop: u8,
        now: u64,
    ) -> Forwarded {
        let gateway_relay = ConnCtx {
            locality: super::super::Locality::Remote,
            transport: super::super::Transport::MeshNoise,
            binding: super::super::ChannelBinding::Noise([6; 32]),
            mesh_peer: Some(MeshPeer {
                env_id: "env-a".into(),
                noise_static: a.mesh().host_keys().expect("keys").noise.public,
            }),
            device_static: None,
        };
        let challenge = read_auth::issue_read_challenge(
            b,
            &gateway_relay,
            v1::IssueReadChallengeRequest {
                device_id: grant.device_id.clone(),
                destination_env_id: "env-b".into(),
            },
        )
        .await
        .expect("challenge")
        .challenge
        .expect("challenge body")
        .nonce;
        build_forwarded(key, grant, receipt_device, hop, now, challenge)
    }

    /// A device read whose `h_cd` proof is bound to `challenge`, sent over the `h_cg` hop `hop`.
    fn build_forwarded(
        key: &SigningKey,
        grant: &crate::mesh::DeviceGrant,
        receipt_device: &str,
        hop: u8,
        now: u64,
        challenge: Vec<u8>,
    ) -> Forwarded {
        let payload = v1::ReceiptQuery {
            environment_id: "env-b".into(),
            device_id: receipt_device.into(),
            client_request_id: "r1".into(),
        }
        .encode_to_vec();
        let dest_binding = canon::h_cd(canon::DestinationBinding::DestChallenge(&challenge));
        let gw_binding = canon::h_cg(canon::GatewayBinding::NoiseHandshake(&[hop; 32]));
        Forwarded {
            request: v1::ForwardSignedReadRequest {
                read_proof: Some(read_proof(
                    key,
                    grant,
                    now,
                    dest_binding,
                    &challenge,
                    &payload,
                )),
                service_method: GET_RECEIPT_METHOD.into(),
                request_payload: payload.clone(),
                gateway_read_proof: Some(read_proof(
                    key, grant, now, gw_binding, &[hop; 16], &payload,
                )),
            },
            device_hop: ConnCtx {
                locality: super::super::Locality::Remote,
                transport: super::super::Transport::CoordNoise,
                binding: super::super::ChannelBinding::Noise([hop; 32]),
                mesh_peer: None,
                device_static: Some(grant.x25519_pub),
            },
            challenge,
        }
    }

    fn now(daemon: &AkortDaemon) -> u64 {
        u64::try_from(daemon.mesh().clock().now_ms()).expect("now")
    }

    /// The real gateway route: `AkortService` policy, then the handler.
    async fn via_gateway(
        a: &Arc<AkortDaemon>,
        ctx: ConnCtx,
        request: v1::ForwardSignedReadRequest,
    ) -> Result<v1::ForwardSignedReadResponse, Status> {
        use akort_proto::v1::peer_mesh_service_server::PeerMeshService;
        let mut request = tonic::Request::new(request);
        request.extensions_mut().insert(ctx);
        crate::server::AkortService::new(a.clone())
            .forward_signed_read(request)
            .await
            .map(tonic::Response::into_inner)
    }

    /// The real destination route: `a` relays over its pinned TLS + IK session to `b`'s server.
    async fn via_destination(
        a: &Arc<AkortDaemon>,
        request: v1::ForwardSignedReadRequest,
    ) -> Result<v1::ForwardSignedReadResponse, Status> {
        let relayed = v1::ForwardSignedReadRequest {
            gateway_read_proof: None,
            ..request
        };
        peer_client(a, "env-b")
            .await?
            .forward_signed_read(relayed)
            .await
            .map(tonic::Response::into_inner)
    }

    async fn forwarded_get_receipt(
        a: &Arc<AkortDaemon>,
        b: &Arc<AkortDaemon>,
        key: &SigningKey,
        grant: &crate::mesh::DeviceGrant,
        receipt_device: &str,
        hop: u8,
    ) -> Result<v1::ForwardSignedReadResponse, Status> {
        let forwarded = forwarded(a, b, key, grant, receipt_device, hop, now(a)).await;
        via_gateway(a, forwarded.device_hop, forwarded.request).await
    }

    async fn reader_pair() -> (
        TempDir,
        TempDir,
        Arc<AkortDaemon>,
        Arc<AkortDaemon>,
        SigningKey,
        crate::mesh::DeviceGrant,
    ) {
        let (da, db, a, b) = served_pair().await;
        let (key, phone) = device("phone", 3);
        register(&a, &phone).await;
        register(&b, &phone).await;
        (da, db, a, b, key, phone)
    }

    #[tokio::test]
    async fn gateway_route_denies_missing_rebound_replayed_and_revoked_proofs() {
        let (_da, _db, a, b, key, phone) = reader_pair().await;
        let denied =
            |result: Result<v1::ForwardSignedReadResponse, Status>| result.unwrap_err().code();

        let f = forwarded(&a, &b, &key, &phone, "phone", 31, now(&a)).await;
        let missing = v1::ForwardSignedReadRequest {
            gateway_read_proof: None,
            ..f.request.clone()
        };
        assert_eq!(
            denied(via_gateway(&a, f.device_hop.clone(), missing).await),
            tonic::Code::Unauthenticated
        );
        let other_connection = ConnCtx {
            binding: super::super::ChannelBinding::Noise([32; 32]),
            ..f.device_hop.clone()
        };
        assert_eq!(
            denied(via_gateway(&a, other_connection, f.request.clone()).await),
            tonic::Code::PermissionDenied
        );
        let mut dest_bound = f.request.clone();
        dest_bound.gateway_read_proof = dest_bound.read_proof.clone();
        assert_eq!(
            denied(via_gateway(&a, f.device_hop.clone(), dest_bound).await),
            tonic::Code::PermissionDenied
        );

        via_gateway(&a, f.device_hop.clone(), f.request.clone())
            .await
            .expect("first use");
        let again = forwarded(&a, &b, &key, &phone, "phone", 31, now(&a)).await;
        let err = via_gateway(&a, again.device_hop, again.request)
            .await
            .unwrap_err();
        assert_eq!(err.message(), "read nonce already used");

        a.host(|tx| crate::mesh::revoke_device_key(tx, "phone"))
            .await
            .expect("host")
            .expect("revoke");
        let revoked = forwarded(&a, &b, &key, &phone, "phone", 33, now(&a)).await;
        let err = via_gateway(&a, revoked.device_hop, revoked.request)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err.code(),
                tonic::Code::PermissionDenied | tonic::Code::Unauthenticated
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn destination_route_denies_missing_rebound_replayed_expired_and_revoked_proofs() {
        let (_da, _db, a, b, key, phone) = reader_pair().await;
        let denied =
            |result: Result<v1::ForwardSignedReadResponse, Status>| result.unwrap_err().code();

        let f = forwarded(&a, &b, &key, &phone, "phone", 41, now(&a)).await;
        let missing = v1::ForwardSignedReadRequest {
            read_proof: None,
            ..f.request.clone()
        };
        assert_eq!(
            denied(via_destination(&a, missing).await),
            tonic::Code::Unauthenticated
        );

        let payload = f.request.request_payload.clone();
        let mut rebound = f.request.clone();
        let foreign = canon::h_cd(canon::DestinationBinding::NoiseHandshake(&[6; 32]));
        rebound.read_proof = Some(read_proof(
            &key,
            &phone,
            now(&a),
            foreign,
            &f.challenge,
            &payload,
        ));
        assert_eq!(
            denied(via_destination(&a, rebound).await),
            tonic::Code::PermissionDenied
        );

        via_destination(&a, f.request.clone())
            .await
            .expect("first use");
        let err = via_destination(&a, f.request).await.unwrap_err();
        assert_eq!(err.message(), "read challenge is unknown, used or expired");

        let stale = forwarded(&a, &b, &key, &phone, "phone", 42, now(&a) - 120_000).await;
        assert_eq!(
            denied(via_destination(&a, stale.request).await),
            tonic::Code::PermissionDenied
        );

        let live = forwarded(&a, &b, &key, &phone, "phone", 43, now(&a)).await;
        b.host(|tx| crate::mesh::revoke_device_key(tx, "phone"))
            .await
            .expect("host")
            .expect("revoke");
        assert_eq!(
            denied(via_destination(&a, live.request).await),
            tonic::Code::PermissionDenied
        );
    }

    #[tokio::test]
    async fn relayed_read_runs_as_the_proving_device_and_enforces_receipt_ownership() {
        let (_da, _db, a, b) = served_pair().await;
        let (phone_key, phone) = device("phone", 3);
        let (tablet_key, tablet) = device("tablet", 13);
        for daemon in [&a, &b] {
            register(daemon, &phone).await;
            register(daemon, &tablet).await;
        }

        let response = forwarded_get_receipt(&a, &b, &phone_key, &phone, "phone", 21)
            .await
            .expect("relayed read");
        let lookup =
            v1::ReceiptLookup::decode(response.response_payload.as_slice()).expect("lookup");
        assert!(matches!(
            lookup.lookup,
            Some(v1::receipt_lookup::Lookup::Absent(_))
        ));
        let grant = response.cache_grant.expect("grant");
        assert_eq!(
            (grant.device_id.as_str(), grant.principal_id.as_str()),
            ("phone", "owner")
        );

        let err = forwarded_get_receipt(&a, &b, &tablet_key, &tablet, "phone", 22)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err}");

        let forged = forwarded_get_receipt(&a, &b, &tablet_key, &phone, "phone", 23)
            .await
            .unwrap_err();
        assert_eq!(forged.code(), tonic::Code::PermissionDenied);
    }

    #[tokio::test]
    async fn non_allowlisted_reads_fail_closed_at_the_destination() {
        let (_da, _db, _a, b) = served_pair().await;
        let (_, phone) = device("phone", 3);
        register(&b, &phone).await;
        let authorized = ReadAuthorized {
            device_id: "phone".into(),
            principal_id: "owner".into(),
            destination_env_id: "env-b".into(),
            interest_scope_digest: [0; 32],
            expires_at_ms: 0,
            authz_epoch: 0,
        };
        let err = execute_read(
            &b,
            &authorized,
            "/akort.v1.MissionService/ListMissions",
            &[],
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
    }

    async fn stored_rotation(daemon: &AkortDaemon) -> (i64, Option<Vec<u8>>) {
        daemon
            .query_ledger(|sql| {
                Ok(sql.query_row(
                    "SELECT rotation_seq, rotation_record FROM mesh_peer_pins WHERE env_id = 'env-b'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            })
            .await
            .expect("pin row")
    }

    #[tokio::test]
    async fn a_route_pinned_dial_stores_the_peers_signed_rotation_record() {
        let (_da, _db, a, _b) = served_pair().await;
        assert_eq!(stored_rotation(&a).await, (0, None));
        peer_session(&a, "env-b").await.expect("session");
        let (seq, record) = stored_rotation(&a).await;
        assert!(seq >= 1 && record.is_some());
        dial_target(&a, "env-b")
            .await
            .expect("rotation-policy target");
    }

    #[tokio::test]
    async fn a_rotated_leaf_recovers_through_the_signed_rotation_record() {
        let (dir_a, dir_b) = (TempDir::new(), TempDir::new());
        let (a, b) = (open(&dir_a, "env-a"), open(&dir_b, "env-b"));
        let address = serve(&b).await;
        link(&b, &a, None).await;
        link_pinned(&a, &b, Some(address), [9; 32]).await;

        let session = peer_session(&a, "env-b")
            .await
            .expect("recovered through the record");
        EnvironmentServiceClient::new(session.channel)
            .get_host_pins(v1::GetHostPinsRequest {})
            .await
            .expect("pinned session works");
        assert!(stored_rotation(&a).await.0 >= 1);
    }

    async fn store(daemon: &AkortDaemon, env_id: &str, pins: &v1::HostPins) -> Result<u64, Status> {
        let pin = live_pin(daemon, env_id).await?;
        let (record, _) = verified_record(env_id, &pin, pins)?;
        persist_rotation(daemon, env_id, &pin, &record).await
    }

    fn resigned(b: &AkortDaemon, mut pins: v1::HostPins, seq: u64) -> v1::HostPins {
        let keys = b.mesh().host_keys().expect("keys");
        let record = pins.spki_rotation.as_mut().expect("record");
        record.rotation_seq = seq;
        record.origin_ed25519_sig =
            canon::sign(&keys.ed25519, &pairing::rotation_message(record)).to_vec();
        let message = pairing::host_pins_message(&pins).expect("message");
        pins.origin_ed25519_sig = canon::sign(&keys.ed25519, &message).to_vec();
        pins
    }

    #[tokio::test]
    async fn forged_or_stale_host_pins_leave_the_pin_unchanged() {
        let (_da, _db, a, b) = served_pair().await;
        let ctx = ConnCtx::from_peer_transport(crate::daemon::PeerTransport::InProcess);
        let pins = pairing::get_host_pins(&b, &ctx, v1::GetHostPinsRequest {})
            .await
            .expect("pins")
            .pins
            .expect("pins body");
        assert_eq!(
            store(&a, "env-b", &resigned(&b, pins.clone(), 5))
                .await
                .expect("store"),
            5
        );
        let stored = stored_rotation(&a).await;

        let mut forged = resigned(&b, pins.clone(), 6);
        if let Some(record) = forged.spki_rotation.as_mut() {
            record.current_spki[0] ^= 1;
        }
        assert_eq!(
            store(&a, "env-b", &forged).await.unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
        let mut other_signer = resigned(&b, pins.clone(), 7);
        other_signer.origin_ed25519_sig = canon::sign(
            &a.mesh().host_keys().expect("keys").ed25519,
            &pairing::host_pins_message(&other_signer).expect("message"),
        )
        .to_vec();
        assert!(store(&a, "env-b", &other_signer).await.is_err());
        let replayed = resigned(&b, pins.clone(), 5);
        assert_eq!(
            store(&a, "env-b", &replayed).await.unwrap_err().code(),
            tonic::Code::FailedPrecondition
        );
        let stale = resigned(&b, pins, 3);
        assert_eq!(
            store(&a, "env-b", &stale).await.unwrap_err().code(),
            tonic::Code::FailedPrecondition
        );
        assert_eq!(stored_rotation(&a).await, stored);
    }

    /// `a` pins `env-b` as `noise` with a route to `address` pinned to `spki`.
    async fn pin_route(a: &Arc<AkortDaemon>, pin: PeerPin, address: String, spki: [u8; 32]) {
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
        let dir_b = TempDir::new();
        let b = open(&dir_b, "env-b");
        let mitm = peer().await;
        let dir_a = TempDir::new();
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
        let dir_a = TempDir::new();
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

    fn device_hop(grant: &crate::mesh::DeviceGrant, hop: u8) -> ConnCtx {
        ConnCtx {
            locality: super::super::Locality::Remote,
            transport: super::super::Transport::CoordNoise,
            binding: super::super::ChannelBinding::Noise([hop; 32]),
            mesh_peer: None,
            device_static: Some(grant.x25519_pub),
        }
    }

    /// The real route: the device asks gateway `gateway`, which relays over its peer session.
    async fn relayed_challenge(
        gateway: &Arc<AkortDaemon>,
        ctx: ConnCtx,
        device_id: &str,
        destination: &str,
    ) -> Result<Vec<u8>, Status> {
        use akort_proto::v1::environment_service_server::EnvironmentService;
        let mut request = tonic::Request::new(v1::IssueReadChallengeRequest {
            device_id: device_id.into(),
            destination_env_id: destination.into(),
        });
        request.extensions_mut().insert(ctx);
        let challenge = crate::server::AkortService::new(gateway.clone())
            .issue_read_challenge(request)
            .await?
            .into_inner()
            .challenge
            .ok_or_else(|| Status::internal("no challenge"))?;
        assert_eq!(challenge.device_id, device_id);
        Ok(challenge.nonce)
    }

    #[tokio::test]
    async fn a_relayed_challenge_admits_one_read_and_is_then_spent() {
        let (_da, _db, a, _b, key, phone) = reader_pair().await;
        let challenge = relayed_challenge(&a, device_hop(&phone, 51), "phone", "env-b")
            .await
            .expect("relayed challenge");
        let first = build_forwarded(&key, &phone, "phone", 51, now(&a), challenge.clone());
        via_gateway(&a, first.device_hop, first.request)
            .await
            .expect("admitted once");
        let second = build_forwarded(&key, &phone, "phone", 52, now(&a), challenge);
        let err = via_gateway(&a, second.device_hop, second.request)
            .await
            .unwrap_err();
        assert_eq!(err.message(), "read challenge is unknown, used or expired");
    }

    #[tokio::test]
    async fn relayed_challenges_deny_other_devices_unknown_revoked_foreign_and_unpinned_callers() {
        let (_da, _db, a, b, _key, phone) = reader_pair().await;
        let (_, tablet) = device("tablet", 13);
        register(&a, &tablet).await;
        let code = |result: Result<Vec<u8>, Status>| result.unwrap_err().code();

        assert_eq!(
            code(relayed_challenge(&a, device_hop(&phone, 61), "tablet", "env-b").await),
            tonic::Code::PermissionDenied,
            "a device asks only for its own challenge"
        );
        assert_eq!(
            code(relayed_challenge(&a, device_hop(&tablet, 62), "tablet", "env-b").await),
            tonic::Code::PermissionDenied,
            "unknown at the destination"
        );
        assert_eq!(
            code(relayed_challenge(&a, device_hop(&phone, 63), "phone", "env-unlinked").await),
            tonic::Code::PermissionDenied,
            "not a linked peer"
        );
        let mut relay = EnvironmentServiceClient::new(
            peer_session(&a, "env-b").await.expect("session").channel,
        );
        let foreign = relay
            .issue_read_challenge(v1::IssueReadChallengeRequest {
                device_id: "phone".into(),
                destination_env_id: "env-c".into(),
            })
            .await
            .unwrap_err();
        assert_eq!(foreign.code(), tonic::Code::PermissionDenied, "{foreign}");

        let unpinned = ConnCtx {
            transport: super::super::Transport::MeshNoise,
            binding: super::super::ChannelBinding::Noise([6; 32]),
            mesh_peer: Some(MeshPeer {
                env_id: "env-x".into(),
                noise_static: [5; 32],
            }),
            device_static: None,
            ..device_hop(&phone, 64)
        };
        assert!(
            relayed_challenge(&b, unpinned, "phone", "env-b")
                .await
                .is_err()
        );

        b.host(|tx| crate::mesh::revoke_device_key(tx, "phone"))
            .await
            .expect("host")
            .expect("revoke");
        assert_eq!(
            code(relayed_challenge(&a, device_hop(&phone, 65), "phone", "env-b").await),
            tonic::Code::PermissionDenied,
            "revoked at the destination"
        );
    }

    #[tokio::test]
    async fn a_relayed_challenge_expires_after_its_ttl() {
        let clock = Arc::new(clock::FakeBootClock::new(
            i64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("time")
                    .as_millis(),
            )
            .expect("ms"),
        ));
        let (dir_a, dir_b) = (TempDir::new(), TempDir::new());
        let (a, b) = (
            open_clocked(&dir_a, "env-a", &clock),
            open_clocked(&dir_b, "env-b", &clock),
        );
        let address = serve(&b).await;
        link(&b, &a, None).await;
        link(&a, &b, Some(address)).await;
        let (key, phone) = device("phone", 3);
        register(&a, &phone).await;
        register(&b, &phone).await;

        let challenge = relayed_challenge(&a, device_hop(&phone, 71), "phone", "env-b")
            .await
            .expect("challenge");
        clock.advance(std::time::Duration::from_millis(
            read_auth::CHALLENGE_TTL_MS + 1,
        ));
        let late = build_forwarded(&key, &phone, "phone", 71, now(&a), challenge);
        let err = via_gateway(&a, late.device_hop, late.request)
            .await
            .unwrap_err();
        assert_eq!(err.message(), "read challenge is unknown, used or expired");
    }

    #[tokio::test]
    async fn a_challenge_issued_through_one_gateway_is_not_redeemable_through_another() {
        let (_da, _db, g, b, key, phone) = reader_pair().await;
        let dir_g2 = TempDir::new();
        let g2 = open(&dir_g2, "env-c");
        let address = b_address(&g).await;
        link(&b, &g2, None).await;
        link(&g2, &b, Some(address)).await;
        register(&g2, &phone).await;

        let challenge = relayed_challenge(&g, device_hop(&phone, 81), "phone", "env-b")
            .await
            .expect("challenge via G");
        let elsewhere = build_forwarded(&key, &phone, "phone", 82, now(&g2), challenge.clone());
        let err = via_gateway(&g2, elsewhere.device_hop, elsewhere.request)
            .await
            .unwrap_err();
        assert_eq!(
            err.message(),
            "read challenge was issued to another channel"
        );
        let home = build_forwarded(&key, &phone, "phone", 83, now(&g), challenge);
        via_gateway(&g, home.device_hop, home.request)
            .await
            .expect("still redeemable through G");
    }

    /// The route address `g` already dials for `env-b`.
    async fn b_address(g: &AkortDaemon) -> String {
        g.read(|state| {
            state
                .rows::<v1::ConnectionRoute>()
                .values()
                .find(|route| route.environment_id == "env-b")
                .map(|route| route.address.clone())
        })
        .expect("route to env-b")
    }

    fn subscription(env: &str) -> v1::SubscribeRequest {
        v1::SubscribeRequest {
            interest_id: "i".into(),
            generation: 1,
            target: Some(v1::Target {
                environment_id: env.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn subscribe_proof(
        key: &SigningKey,
        grant: &crate::mesh::DeviceGrant,
        destination: &str,
        now: u64,
        binding: [u8; 32],
        nonce: &[u8],
        request: &v1::SubscribeRequest,
    ) -> v1::DeviceReadProof {
        let target = request.target.as_ref().map(|t| canon::TargetFields {
            environment_id: &t.environment_id,
            project_id: t.project_id.as_deref(),
            mission_id: t.mission_id.as_deref(),
            node_id: t.node_id.as_deref(),
            thread_id: t.thread_id.as_deref(),
            turn_id: t.turn_id.as_deref(),
            entity_id: t.entity_id.as_deref(),
            owner_epoch: t.owner_epoch,
        });
        let request_sha256 = canon::subscribe_request_sha256(&canon::SubscribeRequestFields {
            interest_id: &request.interest_id,
            generation: request.generation,
            target,
            collection: &request.collection,
            filter: &request.filter,
            after_cursor: request.after_cursor,
            stream_epoch: request.stream_epoch.as_deref(),
        });
        let scope = read_auth::subscribe_request_scope_digest(request);
        let message = canon::device_read_proof(&canon::DeviceReadProofFields {
            device_id: &grant.device_id,
            principal_id: &grant.principal_id,
            destination_env_id: destination,
            method: canon::SYNC_EVENTS_METHOD,
            request_sha256: &request_sha256,
            subscription_id: Some(&request.interest_id),
            interest_scope_digest: &scope,
            channel_binding_hash: &binding,
            read_nonce: nonce,
            issued_at_ms: now,
            expires_at_ms: now + 60_000,
        });
        v1::DeviceReadProof {
            device_id: grant.device_id.clone(),
            principal_id: grant.principal_id.clone(),
            destination_env_id: destination.into(),
            subscription_id: Some(request.interest_id.clone()),
            interest_scope_digest: scope.to_vec(),
            channel_binding_hash: binding.to_vec(),
            read_nonce: nonce.to_vec(),
            issued_at: canon::timestamp_from_ms(now).ok(),
            expires_at: canon::timestamp_from_ms(now + 60_000).ok(),
            device_ed25519_sig: canon::sign(key, &message).to_vec(),
            method: canon::SYNC_EVENTS_METHOD.into(),
            request_sha256: request_sha256.to_vec(),
        }
    }

    /// The real route: the subscribe goes over `relay`'s pinned TLS + IK session to `env-b`'s server.
    async fn relayed_subscribe(
        relay: &Arc<AkortDaemon>,
        request: v1::SubscribeRequest,
    ) -> Result<v1::ServerFrame, Status> {
        use akort_proto::v1::event_stream_service_client::EventStreamServiceClient;
        let session = peer_session(relay, "env-b").await?;
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.send(v1::ClientFrame {
            frame: Some(v1::client_frame::Frame::Subscribe(request)),
        })
        .await
        .expect("queue subscribe");
        let mut frames = EventStreamServiceClient::new(session.channel)
            .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
            .await?
            .into_inner();
        let first = frames.message().await;
        drop(tx);
        first?.ok_or_else(|| Status::internal("stream ended"))
    }

    #[tokio::test]
    async fn a_relayed_subscription_is_admitted_once_and_denies_other_devices_and_unpinned_relays()
    {
        let (_da, _db, a, b, key, phone) = reader_pair().await;
        let (tablet_key, tablet) = device("tablet", 13);
        register(&a, &tablet).await;
        register(&b, &tablet).await;

        let challenge = relayed_challenge(&a, device_hop(&phone, 91), "phone", "env-b")
            .await
            .expect("challenge");
        let mut request = subscription("env-b");
        let binding = canon::h_cd(canon::DestinationBinding::DestChallenge(&challenge));
        request.read_proof = Some(subscribe_proof(
            &key,
            &phone,
            "env-b",
            now(&a),
            binding,
            &challenge,
            &request,
        ));
        relayed_subscribe(&a, request.clone())
            .await
            .expect("valid relayed subscription");
        assert!(
            relayed_subscribe(&a, request).await.is_err(),
            "the challenge is spent"
        );

        let challenge = relayed_challenge(&a, device_hop(&phone, 92), "phone", "env-b")
            .await
            .expect("challenge");
        let mut stolen = subscription("env-b");
        let binding = canon::h_cd(canon::DestinationBinding::DestChallenge(&challenge));
        stolen.read_proof = Some(subscribe_proof(
            &tablet_key,
            &tablet,
            "env-b",
            now(&a),
            binding,
            &challenge,
            &stolen,
        ));
        assert!(
            relayed_subscribe(&a, stolen).await.is_err(),
            "phone's challenge is not tablet's"
        );

        let dir_c = TempDir::new();
        let c = open(&dir_c, "env-c");
        let address = b_address(&a).await;
        link(&c, &b, Some(address)).await;
        assert!(
            relayed_subscribe(&c, subscription("env-b")).await.is_err(),
            "b never pinned c"
        );
    }

    #[tokio::test]
    async fn a_direct_tls_device_subscribes_to_its_own_host_only_on_its_connection() {
        use tokio_stream::StreamExt;
        let dir = TempDir::new();
        let b = open(&dir, "env-b");
        let (key, phone) = device("phone", 3);
        register(&b, &phone).await;
        register(&b, &device("tablet", 13).1).await;
        let tls = |exporter: u8| ConnCtx {
            locality: super::super::Locality::Remote,
            transport: super::super::Transport::Tls,
            binding: super::super::ChannelBinding::TlsExporter([exporter; 32]),
            mesh_peer: None,
            device_static: None,
        };
        let subscribe = |ctx: ConnCtx, caller: Actor, request: v1::SubscribeRequest| {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            tx.try_send(Ok(v1::ClientFrame {
                frame: Some(v1::client_frame::Frame::Subscribe(request)),
            }))
            .expect("queue");
            let frames = crate::stream::sync_events(
                b.clone(),
                caller,
                ctx,
                tokio_stream::wrappers::ReceiverStream::new(rx),
            );
            (tx, frames)
        };
        let phone_actor = Actor::device("owner", "phone");
        let h_cg = |exporter: u8| canon::h_cg(canon::GatewayBinding::TlsExporter(&[exporter; 32]));

        let mut request = subscription("env-b");
        request.read_proof = Some(subscribe_proof(
            &key,
            &phone,
            "env-b",
            now(&b),
            h_cg(1),
            &[1; 16],
            &request,
        ));
        let (_tx, mut frames) = subscribe(tls(1), phone_actor.clone(), request.clone());
        frames
            .next()
            .await
            .expect("frame")
            .expect("admitted on its own connection");

        let mut moved = subscription("env-b");
        moved.read_proof = Some(subscribe_proof(
            &key,
            &phone,
            "env-b",
            now(&b),
            h_cg(1),
            &[2; 16],
            &moved,
        ));
        let (_tx, mut frames) = subscribe(tls(2), phone_actor, moved.clone());
        assert!(
            frames.next().await.expect("frame").is_err(),
            "another connection"
        );
        let (_tx, mut frames) = subscribe(tls(1), Actor::device("owner", "tablet"), moved);
        assert!(
            frames.next().await.expect("frame").is_err(),
            "bearer X with device Y's proof"
        );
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

    #[tokio::test]
    async fn a_crash_after_the_apply_and_before_complete_reapplies_once_and_completes() {
        let (_da, _db, a, b) = served_pair().await;
        let change = owner_changed(&a, &b).await;
        let id = "owner_changed:acct:2";
        b.mesh()
            .failpoints()
            .crash(super::super::failpoint::Point::PeerMessageAfterInbox);
        assert!(
            send_peer_message(&a, "env-b", id, change.clone())
                .await
                .is_err()
        );
        let Some(v1::peer_payload::Kind::OwnerChanged(message)) = change.kind.clone() else {
            panic!("owner change");
        };
        credentials::apply_owner_changed(&b, "env-a", message)
            .await
            .expect("the effect landed before the crash");
        let pending = host_receipt(&b, id).expect("row");
        assert_eq!(
            (phase(&pending), owner_epoch(&b).await),
            (v1::ReceiptPhase::Accepted, 2)
        );

        let receipt = send_peer_message(&a, "env-b", id, change)
            .await
            .expect("retry re-applies (stale) and completes");
        assert_eq!(receipt.phase(), v1::ReceiptPhase::Completed);
        assert_eq!(receipt.result, pending.r#ref);
        let completed = host_receipt(&b, id).expect("row");
        assert_eq!(phase(&completed), v1::ReceiptPhase::Completed);
        assert_eq!((host_receipts(&b), owner_epoch(&b).await), (1, 2));
    }

    async fn cached_rows(daemon: &AkortDaemon) -> i64 {
        daemon
            .query_ledger(|sql| {
                Ok(
                    sql.query_row("SELECT COUNT(*) FROM peer_snapshot_cache", [], |row| {
                        row.get(0)
                    })?,
                )
            })
            .await
            .expect("count")
    }

    /// A cache-only gateway read (no upstream proof) of `phone`'s receipt on `env-b`.
    async fn cached_read(
        gateway: &Arc<AkortDaemon>,
        key: &SigningKey,
        phone: &crate::mesh::DeviceGrant,
        hop: u8,
    ) -> Result<GatewayRead, Status> {
        let query = v1::ReceiptQuery {
            environment_id: "env-b".into(),
            device_id: "phone".into(),
            client_request_id: "r1".into(),
        };
        let payload = query.encode_to_vec();
        let sha = canon::sha256(&payload);
        let scope = read_auth::receipt_scope_digest(&query);
        let binding = canon::h_cg(canon::GatewayBinding::NoiseHandshake(&[hop; 32]));
        let proof = read_proof(key, phone, now(gateway), binding, &[hop; 16], &payload);
        let request = GatewayReadRequest {
            gateway_read_proof: Some(&proof),
            read_proof: None,
            read: ReadRequest {
                method: GET_RECEIPT_METHOD,
                request_sha256: &sha,
                scope: Scope::Read,
                scope_digest: &scope,
            },
            live_tail: false,
        };
        read_auth::authorize_gateway_read(
            gateway,
            &device_hop(phone, hop),
            &Actor::device("owner", "phone"),
            request,
        )
        .await
    }

    #[tokio::test]
    async fn a_relayed_read_caches_its_grant_which_is_reverified_after_restart_and_evicted_on_revoke()
     {
        let (dir_a, _db, a, b, key, phone) = reader_pair().await;
        assert_eq!(cached_rows(&a).await, 0);
        forwarded_get_receipt(&a, &b, &key, &phone, "phone", 101)
            .await
            .expect("relayed read");
        assert_eq!(cached_rows(&a).await, 1, "the verified grant is stored");

        a.shutdown();
        drop(a);
        let a = open(&dir_a, "env-a");
        let hit = cached_read(&a, &key, &phone, 102).await.expect("cache hit");
        let GatewayRead::Hit { grant, .. } = hit else {
            panic!("expected a hit after restart, got {hit:?}");
        };
        assert_eq!(
            (grant.device_id.as_str(), grant.principal_id.as_str()),
            ("phone", "owner")
        );

        a.host(|tx| {
            tx.sql()
                .execute(
                    "UPDATE peer_snapshot_cache SET grant_signature = zeroblob(64)",
                    [],
                )
                .expect("tamper");
            Ok(())
        })
        .await
        .expect("host")
        .expect("tamper");
        assert!(
            cached_read(&a, &key, &phone, 103).await.is_err(),
            "re-verified: a forged row is no hit"
        );

        forwarded_get_receipt(&a, &b, &key, &phone, "phone", 104)
            .await
            .expect("relayed read after restart");
        assert_eq!(cached_rows(&a).await, 1);
        a.host(|tx| crate::mesh::revoke_device_key(tx, "phone"))
            .await
            .expect("host")
            .expect("revoke");
        assert_eq!(cached_rows(&a).await, 0, "revoke evicts the cached grant");
    }

    async fn add_route(
        daemon: &AkortDaemon,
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

    async fn pinned_b(a: &AkortDaemon, noise: [u8; 32]) {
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
        let dir = TempDir::new();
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
        let dir = TempDir::new();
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

    /// Two linked daemons whose only route to each other is the in-process relay.
    async fn relayed_pair() -> (
        TempDir,
        TempDir,
        Arc<AkortDaemon>,
        Arc<AkortDaemon>,
        super::super::coord_tunnel::test_support::RelayPair,
    ) {
        let (dir_a, dir_b) = (TempDir::new(), TempDir::new());
        let (a, b) = (open(&dir_a, "env-a"), open(&dir_b, "env-b"));
        link(&a, &b, None).await;
        link(&b, &a, None).await;
        let relay = super::super::coord_tunnel::test_support::relay_pair(&a, &b)
            .await
            .expect("relay pair");
        (dir_a, dir_b, a, b, relay)
    }

    #[tokio::test]
    async fn a_peer_message_over_the_relay_persists_and_completes() {
        let (_da, _db, a, b, _relay) = relayed_pair().await;
        let session = peer_session(&a, "env-b").await.expect("relay session");
        assert_eq!(session.ctx.transport, super::super::Transport::CoordNoise);
        let receipt = send_peer_message(&a, "env-b", "cancel_ack:relay:1", payload())
            .await
            .expect("delivered over the relay");
        assert_eq!(receipt.phase(), v1::ReceiptPhase::Completed);
        assert_eq!(host_receipts(&b), 1);
        let again = peer_session(&a, "env-b").await.expect("cached");
        assert_eq!(
            again.ctx.binding, session.ctx.binding,
            "the relay session is cached"
        );
    }

    #[tokio::test]
    async fn a_remotely_revoked_relay_peer_fails_promptly() {
        let refused_promptly = |err: &Status| {
            matches!(
                err.code(),
                tonic::Code::PermissionDenied | tonic::Code::Unavailable
            )
        };
        // B revokes A: A's next message and session fail promptly instead of looking live.
        let (_da, _db, a, b, _relay) = relayed_pair().await;
        send_peer_message(&a, "env-b", "cancel_ack:remote:1", payload())
            .await
            .expect("delivered");
        b.host(|tx| crate::mesh::revoke_peer_pin(tx, "env-a"))
            .await
            .expect("host")
            .expect("revoke");
        let started = std::time::Instant::now();
        let err = send_peer_message(&a, "env-b", "cancel_ack:remote:2", payload())
            .await
            .unwrap_err();
        assert!(refused_promptly(&err), "{err}");
        let err = peer_session(&a, "env-b").await.unwrap_err();
        assert!(refused_promptly(&err), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(host_receipts(&b), 1);

        // An in-flight request: B's writer is held so its handler cannot answer, then B's pin
        // of A goes dead; B closes the session and A's request fails at once.
        let (_dc, _dd, a, b, _relay) = relayed_pair().await;
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let held = {
            let b = b.clone();
            tokio::spawn(async move {
                let _ = b
                    .host(move |_tx| {
                        let _ = started_tx.send(());
                        let _ = release_rx.recv();
                        Ok(())
                    })
                    .await;
            })
        };
        started_rx.await.expect("writer held");
        let in_flight = {
            let a = a.clone();
            tokio::spawn(async move {
                send_peer_message(&a, "env-b", "cancel_ack:remote:3", payload()).await
            })
        };
        let started = std::time::Instant::now();
        b.mesh()
            .apply_all(std::iter::once(MeshEffect::PeerRevoked("env-a".into())));
        let err = in_flight.await.expect("join").unwrap_err();
        assert!(refused_promptly(&err), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        let _ = release_tx.send(());
        held.await.expect("writer released");
    }

    #[tokio::test]
    async fn a_locally_revoked_relay_peer_is_refused_before_any_dial() {
        let (_da, _db, a, b, _relay) = relayed_pair().await;
        send_peer_message(&a, "env-b", "cancel_ack:relay:1", payload())
            .await
            .expect("delivered");
        a.host(|tx| crate::mesh::revoke_peer_pin(tx, "env-b"))
            .await
            .expect("host")
            .expect("revoke");
        let err = send_peer_message(&a, "env-b", "cancel_ack:relay:2", payload())
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err}");
        let err = peer_session(&a, "env-b").await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err}");
        assert_eq!(host_receipts(&b), 1);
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

    fn connected_events(daemon: &Arc<AkortDaemon>) -> tokio::sync::mpsc::UnboundedReceiver<String> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        on_peer_connected(
            daemon,
            Box::new(move |_, env_id| {
                let _ = tx.send(env_id.to_owned());
            }),
        );
        rx
    }

    #[tokio::test]
    async fn dialed_and_accepted_sessions_fire_once_and_a_cache_hit_does_not() {
        let (_da, _db, a, b) = served_pair().await;
        on_peer_connected(&a, Box::new(|_, _| panic!("a panicking hook")));
        let mut dialed = connected_events(&a);
        let mut accepted = connected_events(&b);

        peer_session(&a, "env-b").await.expect("session");
        assert_eq!(dialed.recv().await.as_deref(), Some("env-b"));
        assert_eq!(accepted.recv().await.as_deref(), Some("env-a"));

        peer_session(&a, "env-b").await.expect("cache hit");
        tokio::task::yield_now().await;
        assert!(dialed.try_recv().is_err(), "a cache hit fires nothing");
        assert!(accepted.try_recv().is_err());

        send_peer_message(&a, "env-b", "cancel_ack:hook:1", payload())
            .await
            .expect("the session survives a panicking hook");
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
