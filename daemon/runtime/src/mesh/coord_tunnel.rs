//! T10 · Mode 2 coordination tunnel (08 Mode 2, plan S4).
//!
//! Off means zero egress: [`start`] returns `None` before any socket, HTTP client or task exists,
//! and every egress path is a method on the running [`CoordTunnel`]. On runs one tunnel whose
//! sessions demux into pairing (S2 protobufs in `data` frames) or Noise IK (served as gRPC like a
//! direct mesh connection). Each connection owns its sessions, so a reconnect or relay resume
//! tears every one of them down and joiners run a fresh IK on new `session_id`s.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use akort_mesh::canon;
use akort_mesh::mode2::{self, CloseReason, FirstFrame, PairingFrame};
use akort_mesh::noise;
use akort_mesh::pake::{self, RendezvousSecret};
use akort_mesh::tunnel::{
    self, DeliveryCursor, MAX_FRAME_CIPHERTEXT_BYTES, SignalKind, TunnelClient, TunnelConfig,
    TunnelError, TunnelEvent,
};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use ed25519_dalek::{Signature, VerifyingKey};
use http_body_util::{BodyExt, Full, Limited};
use prost::Message;
use rand::TryRngCore;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Code, Status};
use zeroize::Zeroizing;

use crate::daemon::AkortDaemon;
use crate::error::{DaemonError, Rejection, issue};
use crate::mesh::DaemonCore;
use crate::mesh::Transport;
use crate::mesh::host_keys::HostKeys;
use crate::mesh::pairing::{self, QrCoordination};
pub use crate::mesh::push::{CoordPushBridge, PushCommand, WakeKind};
use crate::mesh::transport::{self, MeshIo};
use crate::state::{DaemonState, Entity};
use crate::storage::{CommitBatch, Tx, read_meta, set_meta};
use crate::v1;
use crate::v1::event::Change;

pub const META_OPERATOR_PUB: &str = "coord_operator_pub";
pub const META_ENROLLED_AT_MS: &str = "coord_enrolled_at_ms";
pub const META_ENROLL_ISSUED_AT_MS: &str = "coord_enroll_issued_at_ms";
pub const META_DELIVERY_CURSOR: &str = "coord_delivery_cursor";
const CURSOR_PERSIST_EVERY_ACKS: u32 = 64;
const META_PUSH_ISSUED_AT_MS: &str = "coord_push_issued_at_ms";

const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HTTP_BODY: usize = 4 * 1024 * 1024;
const IK_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const SESSION_PIPE_BYTES: usize = 2 * MAX_FRAME_CIPHERTEXT_BYTES;
const SESSION_CHUNK_BYTES: usize = 64 * 1024;
const OUTBOUND_BACKLOG: usize = 256;
const SERVED_BACKLOG: usize = 64;
const MAX_SESSIONS: usize = 256;
/// Torn-down sessions still draining; they hold no live slot and the oldest are reclaimed first.
const MAX_CLOSING: usize = 256;
/// Fallback IK close for a relay that rejects the `session_close` signal: a zero-length Noise frame
/// is never legal, so a peer awaiting msg2 fails at once. Mid-stream it is best effort only (IK
/// data is arbitrarily chunked), which is why the out-of-band signal is the real close.
const IK_TEARDOWN: [u8; 2] = [0x00, 0x00];
/// The relay's answer to a signal kind it predates.
const RELAY_UNKNOWN_FRAME: &str = "invalid_body";
/// The relay's answer to a frame it has no room for.
const RELAY_CAPACITY: &str = "capacity";
/// Self-addressed session carrying [`Barrier`] echoes; never a real session.
const BARRIER_SESSION: &str = "akort-barrier";
const BARRIER_TAG: u8 = 0xB4;
/// A barrier not echoed by then is lost, and its controls count as possibly refused.
const BARRIER_TIMEOUT: Duration = Duration::from_secs(5);
/// A refused IK close is resent after `base * 2^attempt`, for at most this many attempts.
const CONTROL_RETRY_BASE: Duration = Duration::from_millis(250);
const CONTROL_MAX_ATTEMPTS: u32 = 6;
/// Relay bytes one IK session may buffer unread before it is torn down (above any h2 window).
const SESSION_INBOUND_MAX: usize = 512 * 1024;
/// Relay bytes all of a connection's IK sessions may buffer unread together.
const CONNECTION_INBOUND_MAX: usize = 8 * 1024 * 1024;
const LINK_EVENT_BACKLOG: usize = 64;
/// A relay write still pending after this fails the whole connection, freeing every session.
const WRITE_TIMEOUT: Duration = Duration::from_secs(20);
/// Writes handed to the link pump; beyond it the actor holds them and stops taking session output.
const WIRE_BACKLOG: usize = 64;
const WIRE_QUEUE_MAX: usize = 256;
/// Polls fetch the namespace's whole unexpired list (at most 16 signers x 256 envelopes) and the
/// seen table dedupes it, so a revocation that reaches the relay late is never skipped.
const REVOCATION_POLL: Duration = Duration::from_secs(300);
const DIAL_BACKLOG: usize = 16;
const RECONNECT_BASE: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(60);
const RENDEZVOUS_MAX_TTL_SECS: u64 = 600;
/// Longest the daemon waits for its clock to pass the last signed enrollment before failing.
const ENROLL_CLOCK_WAIT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakePrivacy {
    #[default]
    Typed,
    Generic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushPlatform {
    Apns,
    Fcm,
    Test,
}

#[derive(Clone, Default)]
pub struct CoordConfig {
    /// `https://host[:port][/prefix]`; the tunnel is the same origin over `wss://…/v1/tunnel`.
    pub coordination_url: String,
    pub enabled: bool,
    /// The operator whose v2 revocations this daemon honors; pinned at first enrollment.
    pub operator_pub: Option<[u8; 32]>,
    pub wake_privacy: WakePrivacy,
    pub tls: Option<Arc<rustls::ClientConfig>>,
}

impl std::fmt::Debug for CoordConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoordConfig")
            .field("coordination_url", &self.coordination_url)
            .field("enabled", &self.enabled)
            .field("operator_pub", &self.operator_pub.map(hex::encode))
            .field("wake_privacy", &self.wake_privacy)
            .finish_non_exhaustive()
    }
}

/// The public Web PKI roots: Mode 2's default trust for both the relay's HTTP and tunnel.
pub fn webpki_roots() -> rustls::RootCertStore {
    rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    }
}

/// The coordination client TLS config over `roots`, shared by the HTTP client and the tunnel.
pub fn client_tls(roots: rustls::RootCertStore) -> Result<Arc<rustls::ClientConfig>, DaemonError> {
    let config = rustls::ClientConfig::builder_with_provider(akort_mesh::tls::crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|error| DaemonError::Invalid(format!("coordination TLS: {error}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

pub fn tunnel_url(coordination_url: &str) -> Result<String, DaemonError> {
    mode2::tunnel_url(coordination_url)
        .map_err(|error| DaemonError::Invalid(format!("coordination_url: {error}")))
}

// ---------------------------------------------------------------- HTTP

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: http::Method,
    pub path_and_query: String,
    pub headers: Vec<(&'static str, String)>,
    pub json: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpReply {
    pub status: u16,
    pub body: Vec<u8>,
}

impl HttpReply {
    fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    fn error_code(&self) -> Option<String> {
        #[derive(Deserialize)]
        struct ErrorBody {
            error: String,
        }
        serde_json::from_slice::<ErrorBody>(&self.body)
            .ok()
            .map(|body| body.error)
    }

    fn into_error(self, what: &str) -> DaemonError {
        DaemonError::Invalid(format!(
            "coordination {what} failed: {} {}",
            self.status,
            self.error_code().unwrap_or_default()
        ))
    }
}

/// The coordination server's HTTP routes, relative to `coordination_url`.
pub trait CoordHttp: Send + Sync + 'static {
    fn send(
        &self,
        request: HttpRequest,
    ) -> impl Future<Output = Result<HttpReply, DaemonError>> + Send;
}

fn json_request<T: Serialize>(
    method: http::Method,
    path: String,
    body: &T,
) -> Result<HttpRequest, DaemonError> {
    Ok(HttpRequest {
        method,
        path_and_query: path,
        headers: Vec::new(),
        json: Some(serde_json::to_vec(body)?),
    })
}

/// One HTTP/1.1 connection per request over caller-pinned TLS; coordination calls are rare.
pub struct HyperHttp {
    host: String,
    port: u16,
    authority: String,
    prefix: String,
    server_name: rustls::pki_types::ServerName<'static>,
    tls: tokio_rustls::TlsConnector,
}

impl HyperHttp {
    pub fn new(
        coordination_url: &str,
        tls: Arc<rustls::ClientConfig>,
    ) -> Result<Self, DaemonError> {
        let invalid = |what: &str| DaemonError::Invalid(format!("coordination_url: {what}"));
        // mode2 owns normalization: its `wss://{base}/v1/tunnel` carries the accepted
        // `{authority}{prefix}`, which only needs splitting here.
        let normalized = tunnel_url(coordination_url)?;
        let base = normalized
            .strip_prefix("wss://")
            .and_then(|rest| rest.strip_suffix("/v1/tunnel"))
            .ok_or_else(|| invalid("malformed"))?;
        let (authority, prefix) = base.split_at(base.find('/').unwrap_or(base.len()));
        let parsed: http::uri::Authority = authority.parse().map_err(|_| invalid("malformed"))?;
        let host = parsed.host().to_owned();
        let port = parsed.port_u16().unwrap_or(443);
        let (authority, prefix) = (authority.to_owned(), prefix.to_owned());
        let server_name = rustls::pki_types::ServerName::try_from(host.clone())
            .map_err(|_| invalid("bad host name"))?;
        Ok(Self {
            port,
            host,
            authority,
            prefix,
            server_name,
            tls: tokio_rustls::TlsConnector::from(tls),
        })
    }

    async fn exchange(&self, request: HttpRequest) -> Result<HttpReply, DaemonError> {
        let failed = |error: &dyn std::fmt::Display| {
            DaemonError::Invalid(format!("coordination http: {error}"))
        };
        let tcp = akort_mesh::tcp::connect((self.host.as_str(), self.port)).await?;
        let tls = self.tls.connect(self.server_name.clone(), tcp).await?;
        let (mut sender, conn) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(tls))
                .await
                .map_err(|e| failed(&e))?;
        let driver = tokio::spawn(conn);
        let mut builder = http::Request::builder()
            .method(request.method)
            .uri(format!("{}{}", self.prefix, request.path_and_query))
            .header(http::header::HOST, &self.authority);
        for (name, value) in &request.headers {
            builder = builder.header(*name, value);
        }
        let body = match request.json {
            Some(json) => {
                builder = builder.header(http::header::CONTENT_TYPE, "application/json");
                Full::new(Bytes::from(json))
            }
            None => Full::new(Bytes::new()),
        };
        let request = builder.body(body).map_err(|e| failed(&e))?;
        let response = sender.send_request(request).await.map_err(|e| failed(&e))?;
        let status = response.status().as_u16();
        let body = Limited::new(response.into_body(), MAX_HTTP_BODY)
            .collect()
            .await
            .map_err(|e| failed(&e))?
            .to_bytes()
            .to_vec();
        driver.abort();
        Ok(HttpReply { status, body })
    }
}

impl CoordHttp for HyperHttp {
    async fn send(&self, request: HttpRequest) -> Result<HttpReply, DaemonError> {
        tokio::time::timeout(HTTP_TIMEOUT, self.exchange(request))
            .await
            .map_err(|_| DaemonError::Invalid("coordination http timed out".into()))?
    }
}

// ---------------------------------------------------------------- tunnel link

/// A delivery cursor's `meta` encoding, so a restart resumes the same relay queue without re-delivery.
pub trait CursorCodec: Sized {
    fn encode(&self) -> Option<String>;
    fn decode(raw: &str) -> Option<Self>;
    /// Same relay queue as `stored` but an older watermark; persisting it would move backwards.
    fn is_behind(&self, stored: &Self) -> bool;
}

#[derive(Serialize, Deserialize)]
struct StoredCursor {
    relay_instance_id: String,
    node_id: String,
    /// `None` until the first ack; the relay numbers frames from 0.
    acked: Option<u64>,
}

impl CursorCodec for DeliveryCursor {
    fn encode(&self) -> Option<String> {
        serde_json::to_string(&StoredCursor {
            relay_instance_id: self.relay_instance_id()?.to_owned(),
            node_id: self.node_id()?.to_owned(),
            acked: self.acked(),
        })
        .ok()
    }

    fn decode(raw: &str) -> Option<Self> {
        let stored: StoredCursor = serde_json::from_str(raw).ok()?;
        Some(Self::restore(
            stored.relay_instance_id,
            stored.node_id,
            stored.acked,
        ))
    }

    fn is_behind(&self, stored: &Self) -> bool {
        self.relay_instance_id() == stored.relay_instance_id()
            && self.node_id() == stored.node_id()
            && self.acked() < stored.acked()
    }
}

/// The relay connection the runner drives; [`TunnelClient`] in production.
pub trait TunnelLink: Send + 'static {
    type Cursor: Clone + Default + CursorCodec + Send + Sync + 'static;
    fn node_id(&self) -> &str;
    fn cursor(&self) -> Self::Cursor;
    fn recv(&mut self) -> impl Future<Output = Result<TunnelEvent, TunnelError>> + Send;
    fn ack(&mut self, seq: u64) -> impl Future<Output = Result<(), TunnelError>> + Send;
    fn send_data(
        &mut self,
        session_id: &str,
        dest_node: &str,
        ciphertext: &[u8],
    ) -> impl Future<Output = Result<(), TunnelError>> + Send;
    /// Links without signal support degrade to the in-band [`IK_TEARDOWN`] (the only signal
    /// coord_tunnel sends is an IK session close) instead of failing the whole connection.
    fn send_signal(
        &mut self,
        session_id: &str,
        dest_node: &str,
        _kind: SignalKind,
        _payload: &[u8],
    ) -> impl Future<Output = Result<(), TunnelError>> + Send {
        self.send_data(session_id, dest_node, &IK_TEARDOWN)
    }
}

impl TunnelLink for TunnelClient {
    type Cursor = DeliveryCursor;

    fn node_id(&self) -> &str {
        TunnelClient::node_id(self)
    }

    fn cursor(&self) -> DeliveryCursor {
        TunnelClient::cursor(self).clone()
    }

    fn recv(&mut self) -> impl Future<Output = Result<TunnelEvent, TunnelError>> + Send {
        TunnelClient::recv(self)
    }

    fn ack(&mut self, seq: u64) -> impl Future<Output = Result<(), TunnelError>> + Send {
        TunnelClient::ack(self, seq)
    }

    fn send_data(
        &mut self,
        session_id: &str,
        dest_node: &str,
        ciphertext: &[u8],
    ) -> impl Future<Output = Result<(), TunnelError>> + Send {
        TunnelClient::send_data(self, session_id, dest_node, ciphertext)
    }

    fn send_signal(
        &mut self,
        session_id: &str,
        dest_node: &str,
        kind: SignalKind,
        payload: &[u8],
    ) -> impl Future<Output = Result<(), TunnelError>> + Send {
        TunnelClient::send_signal(self, session_id, dest_node, kind, payload)
    }
}

pub trait TunnelConnector: Send + Sync + 'static {
    type Link: TunnelLink;
    fn connect(
        &self,
        cursor: <Self::Link as TunnelLink>::Cursor,
    ) -> impl Future<Output = Result<Self::Link, TunnelError>> + Send;
}

pub struct WssConnector {
    url: String,
    environment_id: String,
    node_seed: Zeroizing<[u8; 32]>,
    tls: Option<Arc<rustls::ClientConfig>>,
}

impl TunnelConnector for WssConnector {
    type Link = TunnelClient;

    fn connect(
        &self,
        cursor: DeliveryCursor,
    ) -> impl Future<Output = Result<TunnelClient, TunnelError>> + Send {
        let config = TunnelConfig {
            url: self.url.clone(),
            environment_id: self.environment_id.clone(),
            node_signing_key: self.node_seed.clone(),
            tls: self.tls.clone(),
        };
        TunnelClient::connect_with_cursor(config, cursor)
    }
}

// ---------------------------------------------------------------- handle

/// A running Mode 2 tunnel. Dropping it closes the tunnel and clears the QR's Mode 2 addressing.
pub struct CoordTunnel<H: CoordHttp = HyperHttp> {
    core: Arc<Core<H>>,
    tasks: Vec<JoinHandle<()>>,
    /// Reached via `MeshHost::coord_dialer`, which only holds a `Weak`.
    _dialer: Arc<RelayDialer>,
    /// Reached via `MeshRuntime::coord_push`, which only holds a `Weak`.
    _push: Arc<CoordPushBridge>,
}

impl<H: CoordHttp> Drop for CoordTunnel<H> {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        let mesh = self.core.daemon.mesh();
        mesh.set_coord_dialer(None);
        mesh.set_coord_push(None);
        mesh.pairing().set_coordination(None);
        mesh.pairing().set_rendezvous_sink(None);
    }
}

/// Mode 2 on/off. Off returns `None` and opens nothing; drop the previous handle to turn it off.
pub fn start(
    daemon: &Arc<AkortDaemon>,
    config: CoordConfig,
) -> Result<Option<CoordTunnel>, DaemonError> {
    if !config.enabled {
        daemon.mesh().pairing().set_coordination(None);
        return Ok(None);
    }
    let tls = match config.tls.clone() {
        Some(tls) => tls,
        None => client_tls(webpki_roots())?,
    };
    let http = HyperHttp::new(&config.coordination_url, tls.clone())?;
    let keys = host_keys(daemon)?;
    let connector = WssConnector {
        url: tunnel_url(&config.coordination_url)?,
        environment_id: daemon.environment_id().to_owned(),
        node_seed: Zeroizing::new(keys.ed25519.to_bytes()),
        tls: Some(tls),
    };
    start_with(daemon, &config, connector, http)
}

pub fn start_with<C: TunnelConnector, H: CoordHttp>(
    daemon: &Arc<AkortDaemon>,
    config: &CoordConfig,
    connector: C,
    http: H,
) -> Result<Option<CoordTunnel<H>>, DaemonError> {
    if !config.enabled {
        daemon.mesh().pairing().set_coordination(None);
        return Ok(None);
    }
    tunnel_url(&config.coordination_url)?;
    let core = Arc::new(Core::new(daemon, config, http)?);
    let (served_tx, served_rx) = mpsc::channel(SERVED_BACKLOG);
    let router = crate::router_with(transport::mesh_server(), daemon.clone());
    let serve = tokio::spawn(async move {
        if let Err(error) = router
            .serve_with_incoming(ReceiverStream::new(served_rx))
            .await
        {
            tracing::warn!(%error, "Mode 2 gRPC server stopped");
        }
    });
    daemon
        .mesh()
        .pairing()
        .set_coordination(Some(QrCoordination {
            coordination_url: config.coordination_url.clone(),
            origin_node_pub: core.env_pub().to_vec(),
        }));
    let (sink, mut offers) = mpsc::unbounded_channel::<pairing::RendezvousPublish>();
    daemon.mesh().pairing().set_rendezvous_sink(Some(sink));
    let publisher = core.clone();
    let publish = tokio::spawn(async move {
        while let Some((offer, reply)) = offers.recv().await {
            let published = publisher.publish_rendezvous(&offer).await;
            if let Err(error) = &published {
                tracing::warn!(%error, "Mode 2 rendezvous publish failed");
            }
            let _ = reply.send(published.map_err(|error| Status::unavailable(error.to_string())));
        }
    });
    let (dial_tx, dial_rx) = mpsc::channel(DIAL_BACKLOG);
    let dialer = Arc::new(RelayDialer {
        daemon: daemon.core().clone(),
        tunnel_url: tunnel_url(&config.coordination_url)?,
        keys: core.keys.clone(),
        commands: dial_tx,
        keepalive: transport::MeshKeepalive::PRODUCTION,
    });
    daemon
        .mesh()
        .set_coord_dialer(Some(Arc::downgrade(&dialer)));
    let events = daemon.commits();
    let watch = daemon.read(PushWatch::seed);
    let (push_tx, push_rx) = mpsc::unbounded_channel();
    let push = Arc::new(CoordPushBridge::new(push_tx));
    daemon.mesh().set_coord_push(Some(Arc::downgrade(&push)));
    let push_worker = tokio::spawn(push_worker(core.clone(), events, push_rx, watch));
    let run = tokio::spawn(run(core.clone(), connector, served_tx, Some(dial_rx)));
    Ok(Some(CoordTunnel {
        core,
        tasks: vec![run, serve, publish, push_worker],
        _dialer: dialer,
        _push: push,
    }))
}

impl<H: CoordHttp> CoordTunnel<H> {
    pub async fn enroll_signers(&self) -> Result<bool, DaemonError> {
        self.core.enroll_signers().await
    }

    pub async fn fetch_revocations(&self, since_ms: u64) -> Result<RevocationReport, DaemonError> {
        self.core.fetch_revocations(since_ms).await
    }

    pub async fn set_push_registration(
        &self,
        platform: PushPlatform,
        push_token: &str,
        register: bool,
    ) -> Result<(), DaemonError> {
        self.core
            .set_push_registration(platform, push_token, register)
            .await
    }

    pub async fn wake(&self, kind: WakeKind) -> Result<(), DaemonError> {
        self.core.wake(kind).await
    }

    /// Reconciles the persisted `push_tokens` with the coordination server; returns the mutations sent.
    pub async fn sync_push_registrations(&self) -> Result<usize, DaemonError> {
        Ok(self.core.sync_push_registrations(false).await?.mutations)
    }

    pub async fn publish_rendezvous(
        &self,
        offer: &v1::CreatePairingOfferResponse,
    ) -> Result<(), DaemonError> {
        self.core.publish_rendezvous(offer).await
    }
}

// ---------------------------------------------------------------- core

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RevocationReport {
    pub applied: usize,
    pub duplicates: usize,
    pub rejected: usize,
    pub newest_issued_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RevocationEnvelope {
    environment_id: String,
    device_id: String,
    operator_pub_b64: String,
    issued_at_ms: u64,
    nonce_b64: String,
    signature_b64: String,
}

#[derive(Deserialize)]
struct RevocationList {
    revocations: Vec<RevocationEnvelope>,
}

#[derive(Serialize)]
struct SignerEnrollment<'a> {
    env_pub_b64: String,
    operator_pub_b64: &'a str,
    issued_at_ms: u64,
    nonce_b64: String,
    sig_b64: String,
}

struct Core<H> {
    daemon: Arc<DaemonCore>,
    http: H,
    keys: Arc<HostKeys>,
    env_id: String,
    ns: String,
    operator_pub: Option<[u8; 32]>,
    wake_privacy: WakePrivacy,
    /// `(platform, token)` pairs the coordination server is believed to hold.
    synced_push: tokio::sync::Mutex<HashSet<(PushPlatform, String)>>,
}

struct StoredPushToken {
    platform: PushPlatform,
    token: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PushSync {
    mutations: usize,
    tokens_present: bool,
}

fn push_platform(raw: &str) -> Option<PushPlatform> {
    match raw {
        "ios" => Some(PushPlatform::Apns),
        "android" => Some(PushPlatform::Fcm),
        _ => None,
    }
}

async fn load_push_tokens(daemon: &DaemonCore) -> Result<Vec<StoredPushToken>, DaemonError> {
    let rows = daemon
        .query_ledger(|sql| {
            let mut statement = sql.prepare(
                "SELECT p.device_id, p.platform, p.token_ciphertext_or_opaque FROM push_tokens p
                 LEFT JOIN device_keys d ON d.device_id = p.device_id
                 WHERE COALESCE(d.revoked, 0) = 0
                 ORDER BY p.device_id",
            )?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?;
    Ok(rows
        .into_iter()
        .filter_map(
            |(device_id, platform, token)| match push_platform(&platform) {
                Some(platform) => Some(StoredPushToken { platform, token }),
                None => {
                    tracing::warn!(%device_id, "push token has an unknown platform; skipped");
                    None
                }
            },
        )
        .collect())
}

/// What the push worker has seen of agents and owner requests, so only transitions wake.
#[derive(Default)]
struct PushWatch {
    agents: HashMap<String, v1::AgentState>,
    open_requests: HashSet<String>,
}

impl PushWatch {
    fn seed(state: &DaemonState) -> Self {
        let mut watch = Self::default();
        watch.rescan(state);
        watch
    }

    fn agent(&mut self, agent: &v1::Agent) -> Option<WakeKind> {
        let state = crate::state::agent_state(agent)?;
        let id = crate::state::ref_id(&agent.r#ref);
        if self.agents.insert(id, state) == Some(state) {
            return None;
        }
        match state {
            v1::AgentState::NeedsYou | v1::AgentState::Failed => Some(WakeKind::NeedsYou),
            v1::AgentState::Done => Some(WakeKind::WaveDone),
            _ => None,
        }
    }

    fn request(&mut self, request: &v1::OwnerRequest) -> Option<WakeKind> {
        let id = crate::state::ref_id(&request.r#ref);
        if request.resolution.is_some() {
            self.open_requests.remove(&id);
            return None;
        }
        if !self.open_requests.insert(id) {
            return None;
        }
        Some(match request.body {
            Some(v1::owner_request::Body::FailedCi(_)) => WakeKind::CiFailed,
            _ => WakeKind::NeedsYou,
        })
    }

    fn observe(&mut self, change: &Change) -> Option<WakeKind> {
        match change {
            Change::Agent(agent) => self.agent(agent),
            Change::OwnerRequest(request) => self.request(request),
            Change::Deleted(deleted) => {
                if deleted.kind == v1::Agent::KIND {
                    self.agents.remove(&deleted.id);
                } else if deleted.kind == v1::OwnerRequest::KIND {
                    self.open_requests.remove(&deleted.id);
                }
                None
            }
            _ => None,
        }
    }

    /// Catches up with `state` after a lagged subscription, returning the wakes it missed.
    fn rescan(&mut self, state: &DaemonState) -> Vec<WakeKind> {
        let mut wakes = Vec::new();
        let agents = state.tables.agents.values().filter_map(|a| self.agent(a));
        push_unique_wakes(&mut wakes, agents.collect::<Vec<_>>());
        let requests = state.tables.requests.values();
        let requests = requests.filter_map(|r| self.request(r)).collect::<Vec<_>>();
        push_unique_wakes(&mut wakes, requests);
        self.agents
            .retain(|id, _| state.tables.agents.contains_key(id));
        self.open_requests
            .retain(|id| state.tables.requests.contains_key(id));
        wakes
    }
}

fn push_unique_wakes(wakes: &mut Vec<WakeKind>, found: impl IntoIterator<Item = WakeKind>) {
    for kind in found {
        if !wakes.contains(&kind) {
            wakes.push(kind);
        }
    }
}

fn is_push_token_receipt(change: &Change) -> bool {
    matches!(change, Change::Receipt(receipt)
        if receipt.phase() == v1::ReceiptPhase::Completed
            && receipt.result.as_ref().is_some_and(|result| result.kind == "push_tokens"))
}

/// One task owns push registration sync and wakeups, so their HTTP never stalls the session actor.
async fn push_worker<H: CoordHttp>(
    core: Arc<Core<H>>,
    mut events: broadcast::Receiver<Arc<CommitBatch>>,
    mut commands: mpsc::UnboundedReceiver<PushCommand>,
    mut watch: PushWatch,
) {
    loop {
        let mut wakes = Vec::new();
        let mut sync = None;
        tokio::select! {
            received = events.recv() => match received {
                Ok(batch) => {
                    for (_, event, _) in &batch.events {
                        let Some(change) = &event.change else { continue };
                        if is_push_token_receipt(change) {
                            sync = Some(false);
                        }
                        push_unique_wakes(&mut wakes, watch.observe(change));
                    }
                }
                Err(RecvError::Lagged(_)) => {
                    sync = Some(false);
                    wakes = core.daemon.read(|state| watch.rescan(state));
                }
                Err(RecvError::Closed) => return,
            },
            command = commands.recv() => match command {
                Some(PushCommand::SyncRegistrations { force }) => sync = Some(force),
                Some(PushCommand::Wake(kind)) => wakes.push(kind),
                None => return,
            },
        }
        if let Some(force) = sync
            && let Err(error) = core.sync_push_registrations(force).await
        {
            tracing::warn!(%error, "coordination push registration sync failed");
        }
        for kind in wakes {
            core.wake_registered(kind).await;
        }
    }
}

fn host_keys(daemon: &DaemonCore) -> Result<Arc<HostKeys>, DaemonError> {
    daemon
        .mesh()
        .host_keys()
        .ok_or_else(|| DaemonError::Invalid("mesh host identity is not loaded".into()))
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn random_b64(len: usize) -> Result<String, DaemonError> {
    let mut bytes = Zeroizing::new(vec![0u8; len]);
    rand::rngs::OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|error| DaemonError::Invalid(format!("os csprng failed: {error}")))?;
    Ok(b64(&bytes))
}

fn now_ms(daemon: &DaemonCore) -> u64 {
    daemon.now().timestamp_millis().max(0) as u64
}

fn sql_rejection(_: impl std::fmt::Display) -> Rejection {
    issue(v1::IssueCode::Unsupported)
}

fn meta_u64(tx: &Tx, key: &str) -> Result<Option<u64>, Rejection> {
    Ok(read_meta(tx.sql, key)
        .map_err(sql_rejection)?
        .and_then(|value| value.parse().ok()))
}

fn operator_pin(tx: &Tx) -> Result<Option<([u8; 32], u64)>, Rejection> {
    let operator = read_meta(tx.sql, META_OPERATOR_PUB)
        .map_err(sql_rejection)?
        .and_then(|value| hex::decode(value).ok())
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok());
    Ok(match (operator, meta_u64(tx, META_ENROLLED_AT_MS)?) {
        (Some(operator), Some(enrolled_at)) => Some((operator, enrolled_at)),
        _ => None,
    })
}

/// S4 daemon-side authority over one v2 envelope; the signature binds `ns`, so `ns == self` is
/// checked by verifying against this daemon's own namespace.
fn verify_revocation(
    envelope: &RevocationEnvelope,
    ns: &str,
    env_id: &str,
    operator: &[u8; 32],
    enrolled_at_ms: u64,
) -> Result<(), &'static str> {
    if envelope.environment_id != env_id {
        return Err("names another environment");
    }
    let signer = URL_SAFE_NO_PAD
        .decode(&envelope.operator_pub_b64)
        .map_err(|_| "malformed operator key")?;
    if signer.as_slice() != operator.as_slice() {
        return Err("signer is not the pinned operator");
    }
    if envelope.issued_at_ms <= enrolled_at_ms {
        return Err("issued before the operator was enrolled");
    }
    let message = canon::coord_revocation_v2(
        ns,
        &envelope.environment_id,
        &envelope.device_id,
        envelope.issued_at_ms,
        &envelope.nonce_b64,
    )
    .map_err(|_| "malformed envelope")?;
    let signature: [u8; 64] = URL_SAFE_NO_PAD
        .decode(&envelope.signature_b64)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or("malformed signature")?;
    VerifyingKey::from_bytes(operator)
        .map_err(|_| "malformed operator key")?
        .verify_strict(message.as_bytes(), &Signature::from_bytes(&signature))
        .map_err(|_| "bad signature")
}

/// One blob per locator, sealed under `k_rdv = HKDF(locator, "akort-rdv-wrap-v1")` so typed-code
/// and QR joiners open the same handle; only SPAKE2 `cB` authenticates the origin.
pub fn seal_rendezvous_offer(
    offer: &v1::RendezvousOffer,
    locator: &str,
) -> Result<(String, Vec<u8>), DaemonError> {
    let handle = canon::rendezvous_handle(locator);
    let sealed = pake::seal_rendezvous(
        RendezvousSecret::Typed(locator),
        &handle,
        &offer.encode_to_vec(),
    )
    .map_err(|error| DaemonError::Invalid(format!("rendezvous seal: {error}")))?;
    Ok((handle, sealed))
}

impl<H: CoordHttp> Core<H> {
    fn new(daemon: &Arc<DaemonCore>, config: &CoordConfig, http: H) -> Result<Self, DaemonError> {
        let keys = host_keys(daemon)?;
        let ns = canon::coord_namespace(&keys.ed25519.verifying_key().to_bytes());
        Ok(Self {
            daemon: daemon.clone(),
            http,
            keys,
            env_id: daemon.environment_id().to_owned(),
            ns,
            operator_pub: config.operator_pub,
            wake_privacy: config.wake_privacy,
            synced_push: tokio::sync::Mutex::default(),
        })
    }

    fn env_pub(&self) -> [u8; 32] {
        self.keys.ed25519.verifying_key().to_bytes()
    }

    async fn host<R: Send + 'static>(
        &self,
        decide: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> Result<R, DaemonError> {
        self.daemon
            .host(decide)
            .await
            .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?
            .map_err(|rejection| DaemonError::Invalid(format!("{rejection:?}")))
    }

    /// `max(now, last + 1)`, persisted before use so restarts never reuse a value.
    async fn reserve_issued_at(&self, key: &'static str) -> Result<u64, DaemonError> {
        let now = now_ms(&self.daemon);
        self.host(move |tx| {
            let next = now.max(meta_u64(tx, key)?.unwrap_or(0) + 1);
            set_meta(tx.sql, key, &next.to_string()).map_err(sql_rejection)?;
            Ok(next)
        })
        .await
    }

    async fn load_cursor<T: CursorCodec + Send + 'static>(&self) -> Option<T> {
        let raw = self
            .host(|tx| read_meta(tx.sql, META_DELIVERY_CURSOR).map_err(sql_rejection))
            .await
            .ok()
            .flatten()?;
        T::decode(&raw)
    }

    /// Best effort: losing a write only means acked frames are re-delivered and discarded.
    /// Checkpointed every [`CURSOR_PERSIST_EVERY_ACKS`] acks, on welcome and at disconnect. A crash
    /// between checkpoints restores an older watermark: frames acked since are re-delivered and
    /// discarded (unknown session), which is safe. Within one relay queue it never moves backwards.
    async fn persist_cursor<T: CursorCodec + Send + 'static>(&self, cursor: &T) {
        let Some(raw) = cursor.encode() else {
            return;
        };
        let stored = self
            .host(move |tx| {
                let current = read_meta(tx.sql, META_DELIVERY_CURSOR).map_err(sql_rejection)?;
                let behind = match (T::decode(&raw), current.as_deref().and_then(T::decode)) {
                    (Some(fresh), Some(stored)) => fresh.is_behind(&stored),
                    _ => false,
                };
                if behind {
                    return Ok(());
                }
                set_meta(tx.sql, META_DELIVERY_CURSOR, &raw).map_err(sql_rejection)
            })
            .await;
        if let Err(error) = stored {
            tracing::warn!(%error, "coordination delivery cursor not persisted");
        }
    }

    /// The relay accepts only `now - 5min ..= now + 30s`, so enrollments are signed at `now`, never
    /// ahead of the clock. `now <= last` waits once for the clock (bounded), then fails retryably.
    async fn enrollment_issued_at(&self) -> Result<u64, DaemonError> {
        let mut waited = false;
        loop {
            let now = now_ms(&self.daemon);
            let claimed = self
                .host(move |tx| {
                    let last = meta_u64(tx, META_ENROLL_ISSUED_AT_MS)?.unwrap_or(0);
                    if now <= last {
                        return Ok(Err(last));
                    }
                    set_meta(tx.sql, META_ENROLL_ISSUED_AT_MS, &now.to_string())
                        .map_err(sql_rejection)?;
                    Ok(Ok(now))
                })
                .await?;
            let last = match claimed {
                Ok(issued_at_ms) => return Ok(issued_at_ms),
                Err(last) => last,
            };
            let behind = Duration::from_millis(last + 1 - now);
            if waited || behind > ENROLL_CLOCK_WAIT {
                return Err(DaemonError::Invalid(format!(
                    "clock has not passed the last enrollment ({last} ms); retry later"
                )));
            }
            waited = true;
            tokio::time::sleep(behind).await;
        }
    }

    async fn operator_pin(&self) -> Result<Option<([u8; 32], u64)>, DaemonError> {
        self.host(|tx| operator_pin(tx)).await
    }

    /// Re-posts this daemon's signer enrollment (fresh nonce); `false` when no operator is set.
    async fn enroll_signers(&self) -> Result<bool, DaemonError> {
        let Some(operator) = self.operator_pub else {
            return Ok(false);
        };
        if let Some((pinned, _)) = self.operator_pin().await?
            && pinned != operator
        {
            return Err(DaemonError::Invalid(
                "configured operator differs from the pinned operator".into(),
            ));
        }
        let operator_b64 = b64(&operator);
        let mut retried = false;
        loop {
            let issued_at_ms = self.enrollment_issued_at().await?;
            let nonce_b64 = random_b64(16)?;
            let message = canon::coord_enroll_v2(&self.ns, &operator_b64, issued_at_ms, &nonce_b64)
                .map_err(|error| DaemonError::Invalid(format!("enroll canon: {error}")))?;
            let body = SignerEnrollment {
                env_pub_b64: b64(&self.env_pub()),
                operator_pub_b64: &operator_b64,
                issued_at_ms,
                nonce_b64,
                sig_b64: b64(&canon::sign(&self.keys.ed25519, &message)),
            };
            let reply = self
                .http
                .send(json_request(
                    http::Method::POST,
                    format!("/v2/ns/{}/signers", self.ns),
                    &body,
                )?)
                .await?;
            if reply.is_success() {
                self.pin_operator(operator, issued_at_ms).await?;
                return Ok(true);
            }
            if matches!(reply.status, 400 | 409)
                && reply.error_code().as_deref() == Some("stale_enrollment")
                && !retried
            {
                retried = true;
                continue;
            }
            return Err(reply.into_error("signer enrollment"));
        }
    }

    async fn pin_operator(&self, operator: [u8; 32], issued_at_ms: u64) -> Result<(), DaemonError> {
        self.host(move |tx| match operator_pin(tx)? {
            Some((pinned, _)) if pinned == operator => Ok(()),
            Some(_) => Err(issue(v1::IssueCode::PermissionDenied)),
            None => {
                set_meta(tx.sql, META_OPERATOR_PUB, &hex::encode(operator))
                    .map_err(sql_rejection)?;
                set_meta(tx.sql, META_ENROLLED_AT_MS, &issued_at_ms.to_string())
                    .map_err(sql_rejection)?;
                Ok(())
            }
        })
        .await
    }

    async fn fetch_revocations(&self, since_ms: u64) -> Result<RevocationReport, DaemonError> {
        let path = format!("/v2/ns/{}/revocations?since_ms={since_ms}", self.ns);
        let mut reenrolled = false;
        let reply = loop {
            let reply = self
                .http
                .send(HttpRequest {
                    method: http::Method::GET,
                    path_and_query: path.clone(),
                    headers: Vec::new(),
                    json: None,
                })
                .await?;
            if reply.status == 403 && !reenrolled {
                reenrolled = true;
                self.enroll_signers().await?;
                continue;
            }
            if !reply.is_success() {
                return Err(reply.into_error("revocation fetch"));
            }
            break reply;
        };
        let list: RevocationList = serde_json::from_slice(&reply.body)?;
        let mut report = RevocationReport::default();
        let Some((operator, enrolled_at_ms)) = self.operator_pin().await? else {
            report.rejected = list.revocations.len();
            return Ok(report);
        };
        for envelope in list.revocations {
            report.newest_issued_at_ms = report.newest_issued_at_ms.max(envelope.issued_at_ms);
            if let Err(reason) =
                verify_revocation(&envelope, &self.ns, &self.env_id, &operator, enrolled_at_ms)
            {
                tracing::warn!(target: "akort::security", reason, "coordination revocation rejected");
                report.rejected += 1;
                continue;
            }
            if self.apply_revocation(envelope).await? {
                report.applied += 1;
            } else {
                report.duplicates += 1;
            }
        }
        Ok(report)
    }

    /// The seen-row insert and the RevokeDevice share one writer transaction.
    async fn apply_revocation(&self, envelope: RevocationEnvelope) -> Result<bool, DaemonError> {
        self.host(move |tx| {
            let fresh = tx
                .sql
                .execute(
                    "INSERT OR IGNORE INTO coord_revocations_seen (nonce, operator_pub, issued_at_ms)
                     VALUES (?1, ?2, ?3)",
                    params![
                        envelope.nonce_b64,
                        envelope.operator_pub_b64,
                        i64::try_from(envelope.issued_at_ms).unwrap_or(i64::MAX)
                    ],
                )
                .map_err(sql_rejection)?
                == 1;
            if !fresh {
                return Ok(false);
            }
            if tx.get::<v1::Device>(&envelope.device_id).is_some() {
                super::devices::revoke_device(
                    tx,
                    &v1::RevokeDeviceRequest {
                        meta: None,
                        device_id: envelope.device_id,
                    },
                )?;
            } else {
                crate::mesh::revoke_device_key(tx, &envelope.device_id)?;
            }
            Ok(true)
        })
        .await
    }

    /// On every welcome from a new relay instance: enrollments first, then revocations.
    async fn on_new_relay_instance(&self) {
        if let Some(push) = self.daemon.mesh().coord_push() {
            push.send(PushCommand::SyncRegistrations { force: true });
        }
        if self.operator_pub.is_none() {
            return;
        }
        if let Err(error) = self.enroll_signers().await {
            tracing::warn!(%error, "coordination signer enrollment failed");
        }
        self.poll_revocations().await;
    }

    /// Fetches the whole list (see [`REVOCATION_POLL`]); no watermark can skip a late arrival.
    async fn poll_revocations(&self) {
        if self.operator_pub.is_none() {
            return;
        }
        if let Err(error) = self.fetch_revocations(0).await {
            tracing::warn!(%error, "coordination revocation fetch failed");
        }
    }

    async fn set_push_registration(
        &self,
        platform: PushPlatform,
        push_token: &str,
        register: bool,
    ) -> Result<(), DaemonError> {
        if push_token.is_empty() || push_token.contains('\n') {
            return Err(DaemonError::Invalid("invalid push token".into()));
        }
        let issued_at_ms = self.reserve_issued_at(META_PUSH_ISSUED_AT_MS).await?;
        let (op, method) = if register {
            ("register", http::Method::PUT)
        } else {
            ("unregister", http::Method::DELETE)
        };
        let platform_str = serde_plain(&platform)?;
        let privacy_str = serde_plain(&self.wake_privacy)?;
        let message = format!(
            "akort-push-v2\n{op}\n{}\n{platform_str}\n{push_token}\n{privacy_str}\n{issued_at_ms}",
            self.env_id
        );
        let body = serde_json::json!({
            "environment_id": self.env_id,
            "platform": platform,
            "push_token": push_token,
            "privacy_mode": self.wake_privacy,
            "sender_pub_b64": b64(&self.env_pub()),
            "issued_at_ms": issued_at_ms,
            "sig_b64": b64(&ed25519_sign(&self.keys, message.as_bytes())),
        });
        let reply = self
            .http
            .send(json_request(
                method,
                "/v1/push/registrations".into(),
                &body,
            )?)
            .await?;
        // An unregister for a token the server no longer holds is already done.
        if reply.is_success() || (!register && reply.status == 404) {
            Ok(())
        } else {
            Err(reply.into_error("push registration"))
        }
    }

    /// Makes the server's registrations match the persisted `push_tokens`. `force` re-registers
    /// every row, because a restarted coordination server has lost its in-memory registrations.
    async fn sync_push_registrations(&self, force: bool) -> Result<PushSync, DaemonError> {
        let mut synced = self.synced_push.lock().await;
        let mut desired: Vec<(PushPlatform, String)> = Vec::new();
        for stored in load_push_tokens(&self.daemon).await? {
            let pair = (stored.platform, stored.token);
            if !desired.contains(&pair) {
                desired.push(pair);
            }
        }
        let mut mutations = 0;
        let stale: Vec<_> = synced
            .iter()
            .filter(|pair| !desired.contains(pair))
            .cloned()
            .collect();
        for pair in stale {
            match self.set_push_registration(pair.0, &pair.1, false).await {
                Ok(()) => {
                    synced.remove(&pair);
                    mutations += 1;
                }
                Err(error) => {
                    tracing::warn!(%error, platform = ?pair.0, "coordination push unregister failed");
                }
            }
        }
        for pair in &desired {
            if force {
                synced.remove(pair);
            } else if synced.contains(pair) {
                continue;
            }
            match self.set_push_registration(pair.0, &pair.1, true).await {
                Ok(()) => {
                    synced.insert(pair.clone());
                    mutations += 1;
                }
                Err(error) => {
                    tracing::warn!(%error, platform = ?pair.0, "coordination push registration failed");
                }
            }
        }
        Ok(PushSync {
            mutations,
            tokens_present: !desired.is_empty(),
        })
    }

    /// Wakes only when some device has a push token, so a daemon with none never calls the relay.
    async fn wake_registered(&self, kind: WakeKind) {
        match self.sync_push_registrations(false).await {
            Ok(PushSync {
                tokens_present: true,
                ..
            }) => {
                if let Err(error) = self.wake(kind).await {
                    tracing::warn!(%error, ?kind, "coordination wakeup failed");
                }
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "coordination push registration sync failed"),
        }
    }

    /// Generic privacy downgrades every wake to `generic` before it leaves the daemon.
    async fn wake(&self, kind: WakeKind) -> Result<(), DaemonError> {
        let kind = match self.wake_privacy {
            WakePrivacy::Generic => WakeKind::Generic,
            WakePrivacy::Typed => kind,
        };
        let nonce = random_b64(24)?;
        let message = format!(
            "akort-wakeup-v1\n{}\n{}\n{nonce}",
            self.env_id,
            serde_plain(&kind)?
        );
        let mut request = json_request(
            http::Method::POST,
            "/v1/wakeups".into(),
            &serde_json::json!({
                "environment_id": self.env_id,
                "wake_kind": kind,
                "opaque_nonce": nonce,
            }),
        )?;
        request.headers.push((
            "x-akort-sig",
            b64(&ed25519_sign(&self.keys, message.as_bytes())),
        ));
        let reply = self.http.send(request).await?;
        if reply.is_success() {
            Ok(())
        } else {
            Err(reply.into_error("wakeup"))
        }
    }

    async fn publish_rendezvous(
        &self,
        response: &v1::CreatePairingOfferResponse,
    ) -> Result<(), DaemonError> {
        let offer = response
            .offer
            .as_ref()
            .ok_or_else(|| DaemonError::Invalid("offer response has no offer".into()))?;
        let expires_at_ms = offer
            .expires_at
            .as_ref()
            .map(|ts| (ts.seconds.max(0) as u64) * 1000 + (ts.nanos.max(0) as u64) / 1_000_000)
            .unwrap_or(0);
        let ttl_secs = expires_at_ms
            .saturating_sub(now_ms(&self.daemon))
            .div_ceil(1000);
        if ttl_secs == 0 {
            return Err(DaemonError::Invalid("pairing offer already expired".into()));
        }
        let (handle, sealed) = seal_rendezvous_offer(
            &v1::RendezvousOffer {
                version: 1,
                origin_node_pub: self.env_pub().to_vec(),
                origin_env_id: offer.origin_env_id.clone(),
                offer_id: offer.offer_id.clone(),
                expires_at_ms,
            },
            &offer.locator,
        )?;
        let reply = self
            .http
            .send(json_request(
                http::Method::POST,
                "/v1/rendezvous".into(),
                &serde_json::json!({
                    "handle": handle,
                    "ciphertext_b64": b64(&sealed),
                    "ttl_secs": ttl_secs.min(RENDEZVOUS_MAX_TTL_SECS),
                }),
            )?)
            .await?;
        if reply.is_success() {
            Ok(())
        } else {
            Err(reply.into_error("rendezvous publish"))
        }
    }
}

fn ed25519_sign(keys: &HostKeys, message: &[u8]) -> [u8; 64] {
    use ed25519_dalek::Signer;
    keys.ed25519.sign(message).to_bytes()
}

fn serde_plain<T: Serialize>(value: &T) -> Result<String, DaemonError> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(text) => Ok(text),
        _ => Err(DaemonError::Invalid("expected a string enum".into())),
    }
}

// ---------------------------------------------------------------- initiator

/// Daemon→daemon Mode 2: dials a pinned peer through this daemon's running tunnel.
pub struct RelayDialer {
    daemon: Arc<DaemonCore>,
    tunnel_url: String,
    keys: Arc<HostKeys>,
    commands: mpsc::Sender<DialCommand>,
    keepalive: transport::MeshKeepalive,
}

/// gRPC to a pinned peer over this daemon's Mode 2 tunnel: a fresh `session_id` and a fresh IK
/// against the peer's pinned noise static. UNAVAILABLE when Mode 2 is off or the peer has no
/// coordination route on this relay; PERMISSION_DENIED when the peer is not (or no longer) pinned.
pub async fn dial_peer_via_relay(
    daemon: &Arc<DaemonCore>,
    peer_env_id: &str,
) -> Result<(tonic::transport::Channel, crate::mesh::ConnCtx), Status> {
    daemon
        .mesh()
        .coord_dialer()
        .ok_or_else(|| Status::unavailable("Mode 2 coordination is off"))?
        .dial(peer_env_id)
        .await
}

impl RelayDialer {
    pub async fn dial(
        &self,
        peer_env_id: &str,
    ) -> Result<(tonic::transport::Channel, crate::mesh::ConnCtx), Status> {
        let lookup = peer_env_id.to_owned();
        let (ed25519_pub, noise_static) = self
            .daemon
            .query_ledger(move |sql| {
                Ok(sql
                    .query_row(
                        "SELECT ed25519_pub, noise_x25519_pub FROM mesh_peer_pins
                         WHERE env_id = ?1 AND revoked = 0",
                        params![lookup],
                        |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)),
                    )
                    .optional()?)
            })
            .await?
            .and_then(|(ed, noise)| {
                Some((
                    <[u8; 32]>::try_from(ed).ok()?,
                    <[u8; 32]>::try_from(noise).ok()?,
                ))
            })
            .ok_or_else(|| Status::permission_denied("environment is not linked"))?;
        let on_this_relay = self.daemon.read(|state| {
            state.rows::<v1::ConnectionRoute>().values().any(|route| {
                route.environment_id == peer_env_id
                    && route.kind() == v1::ConnectionRouteKind::SelfHostedRelay
                    && tunnel_url(route.coordination_url.as_deref().unwrap_or(&route.address))
                        .is_ok_and(|url| url == self.tunnel_url)
            })
        });
        if !on_this_relay {
            return Err(Status::unavailable(
                "the peer has no coordination route on this relay",
            ));
        }
        let dialed = tokio::time::timeout(IK_HANDSHAKE_TIMEOUT, async {
            let (reply, pipe) = tokio::sync::oneshot::channel();
            self.commands
                .send(DialCommand {
                    dest_node: tunnel::node_id_from_pub(&ed25519_pub),
                    reply,
                })
                .await
                .map_err(|_| Status::unavailable("Mode 2 coordination stopped"))?;
            let pipe = pipe
                .await
                .map_err(|_| Status::unavailable("Mode 2 coordination stopped"))??;
            let (stream, session) = noise::initiate(pipe, &self.keys.noise, &noise_static)
                .await
                .map_err(|error| Status::unavailable(format!("Mode 2 IK failed: {error}")))?;
            stream.get_ref().established();
            let runtime = self.daemon.mesh();
            let ctx = crate::mesh::ConnCtx {
                locality: crate::mesh::Locality::Remote,
                transport: Transport::CoordNoise,
                binding: crate::mesh::ChannelBinding::Noise(session.handshake_hash.0),
                mesh_peer: Some(crate::mesh::MeshPeer {
                    env_id: peer_env_id.to_owned(),
                    noise_static: session.remote_static,
                }),
                device_static: None,
            };
            let admission = transport::admit(runtime, ctx.clone())
                .map_err(|error| Status::permission_denied(error.to_string()))?;
            let io = MeshIo::admitted(stream, runtime, admission);
            // A served session sends its h2 SETTINGS at once; a responder that refused us (e.g. we
            // are revoked there) closes instead, so the dial fails here rather than looking live.
            let io = Primed::first_bytes(io)
                .await
                .map_err(|_| Status::unavailable("the peer closed the Mode 2 session"))?;
            Ok::<_, Status>((io, ctx))
        })
        .await
        .map_err(|_| Status::unavailable("Mode 2 dial timed out"))??;
        let (io, ctx) = dialed;
        Ok((mesh_channel(io, self.keepalive).await?, ctx))
    }
}

/// A one-shot h2 channel over an admitted session; it never redials (a new IK is a new dial).
/// A stream whose first read already happened; those bytes are replayed before the rest.
struct Primed<S> {
    head: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S: tokio::io::AsyncRead + Unpin> Primed<S> {
    async fn first_bytes(mut inner: S) -> std::io::Result<Self> {
        let mut head = vec![0u8; SESSION_CHUNK_BYTES];
        let n = inner.read(&mut head).await?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        head.truncate(n);
        Ok(Self {
            head,
            pos: 0,
            inner,
        })
    }
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Primed<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.pos < self.head.len() {
            let n = buf.remaining().min(self.head.len() - self.pos);
            let start = self.pos;
            buf.put_slice(&self.head[start..start + n]);
            self.pos += n;
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for Primed<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

async fn mesh_channel(
    io: Primed<MeshIo>,
    keepalive: transport::MeshKeepalive,
) -> Result<tonic::transport::Channel, Status> {
    let slot = Arc::new(parking_lot::Mutex::new(Some(io)));
    transport::mesh_endpoint_with(keepalive)
        .connect_with_connector(tower::service_fn(move |_| {
            let io = slot.lock().take();
            async move {
                io.map(hyper_util::rt::TokioIo::new).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::NotConnected,
                        "Mode 2 channel does not redial",
                    )
                })
            }
        }))
        .await
        .map_err(|error| Status::unavailable(error.to_string()))
}

// ---------------------------------------------------------------- runner

type Served = mpsc::Sender<Result<MeshIo, std::io::Error>>;
/// `(peer_node, session_id)`.
type SessionKey = (String, String);

/// Whether a relay instance carries `session_close`; learned (or latched) once per instance.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum SignalSupport {
    #[default]
    Unknown,
    Supported,
    Unsupported,
}

/// What outlives one relay connection.
#[derive(Debug, Default)]
struct RelayState {
    relay_instance_id: Option<String>,
    signals: SignalSupport,
    /// Numbers connections, so a barrier echo from an earlier connection is never mistaken.
    connections: u64,
    /// Outbound IK requests from [`RelayDialer`]; served only while a connection is welcomed.
    dials: Option<mpsc::Receiver<DialCommand>>,
    /// Wakes the revocation worker on a new relay instance (enroll, then fetch).
    new_instance: Option<mpsc::UnboundedSender<()>>,
}

struct DialCommand {
    dest_node: String,
    reply: tokio::sync::oneshot::Sender<Result<SessionIo, Status>>,
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A pairing session pins the one PAKE attempt it started; dropping it abandons that attempt.
struct PairingSession {
    daemon: Arc<DaemonCore>,
    attempt: Option<(String, String)>,
    /// The started offer's expiry (daemon clock), which bounds the session's life.
    expires_at_ms: u64,
}

impl Drop for PairingSession {
    fn drop(&mut self) {
        if let Some((offer_id, attempt_id)) = self.attempt.take() {
            self.daemon.mesh().pairing().abandon(&offer_id, &attempt_id);
        }
    }
}

/// From a session's I/O to the actor that owns it.
enum SessionMsg {
    Output {
        key: SessionKey,
        generation: u64,
        bytes: Vec<u8>,
    },
    /// The session's I/O was dropped (failure, refusal or close); the peer is told `reason`.
    Ended {
        key: SessionKey,
        generation: u64,
        reason: CloseReason,
    },
}

/// A session's I/O lifecycle, on a path that never waits for outbound capacity.
struct Lifecycle {
    key: SessionKey,
    generation: u64,
    /// `false`: the handshake completed and it was admitted; `true`: its I/O was dropped.
    ended: bool,
    reason: CloseReason,
}

/// Relay bytes buffered for IK sessions but not yet read by Noise.
#[derive(Clone, Default)]
struct InboundBytes {
    session: Arc<std::sync::atomic::AtomicUsize>,
    connection: Arc<std::sync::atomic::AtomicUsize>,
}

impl InboundBytes {
    fn admit(&self, n: usize) -> bool {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let fits = self.session.load(Acquire) + n <= SESSION_INBOUND_MAX
            && self.connection.load(Acquire) + n <= CONNECTION_INBOUND_MAX;
        if fits {
            self.session.fetch_add(n, AcqRel);
            self.connection.fetch_add(n, AcqRel);
        }
        fits
    }

    fn release(&self, n: usize) {
        use std::sync::atomic::Ordering::AcqRel;
        self.session.fetch_sub(n, AcqRel);
        self.connection.fetch_sub(n, AcqRel);
    }
}

/// Feeds Noise from relay frames, returning their bytes to the inbound budget as it reads them.
struct FrameReader {
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    current: Option<(Vec<u8>, usize)>,
    budget: InboundBytes,
}

impl tokio::io::AsyncRead for FrameReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::task::Poll;
        let this = &mut *self;
        loop {
            if let Some((frame, pos)) = this.current.as_mut() {
                let n = buf.remaining().min(frame.len() - *pos);
                buf.put_slice(&frame[*pos..*pos + n]);
                *pos += n;
                this.budget.release(n);
                if *pos == frame.len() {
                    this.current = None;
                }
                return Poll::Ready(Ok(()));
            }
            match this.rx.poll_recv(cx) {
                Poll::Ready(Some(frame)) if frame.is_empty() => {}
                Poll::Ready(Some(frame)) => this.current = Some((frame, 0)),
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl Drop for FrameReader {
    fn drop(&mut self) {
        let mut unread = self
            .current
            .take()
            .map_or(0, |(frame, pos)| frame.len() - pos);
        self.rx.close();
        while let Ok(frame) = self.rx.try_recv() {
            unread += frame.len();
        }
        self.budget.release(unread);
    }
}

/// One IK session's byte pipe on the daemon side: relay frames in, session output out.
struct SessionIo {
    reader: FrameReader,
    writer: tokio::io::DuplexStream,
    key: SessionKey,
    generation: u64,
    lifecycle: mpsc::UnboundedSender<Lifecycle>,
    /// The [`CloseReason`] the peer is told once this I/O is dropped.
    close_reason: Arc<std::sync::atomic::AtomicU8>,
}

impl Drop for SessionIo {
    fn drop(&mut self) {
        let reason = self.close_reason.load(std::sync::atomic::Ordering::Acquire);
        let _ = self.lifecycle.send(Lifecycle {
            key: self.key.clone(),
            generation: self.generation,
            ended: true,
            reason: close_reason(reason),
        });
    }
}

fn close_reason(code: u8) -> CloseReason {
    mode2::decode_close(&[mode2::TAG_CLOSE, code]).unwrap_or(CloseReason::Invalid)
}

impl SessionIo {
    fn established(&self) {
        let _ = self.lifecycle.send(Lifecycle {
            key: self.key.clone(),
            generation: self.generation,
            ended: false,
            reason: CloseReason::Invalid,
        });
    }
}

impl tokio::io::AsyncRead for SessionIo {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.reader).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for SessionIo {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.writer).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.writer).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}

/// The actor's end of an IK session.
struct IkPipe {
    inbound: mpsc::UnboundedSender<Vec<u8>>,
    budget: InboundBytes,
    /// Returns the session's output; it outlives the session's teardown until its last bytes.
    pump: AbortOnDrop,
    handshake: Option<AbortOnDrop>,
}

/// One session's lifecycle; leaving the map is `Closed`.
enum SessionState {
    /// One `PairStart` answered; lives until its offer expires.
    Pairing(PairingSession),
    IkHandshake(IkPipe),
    Established(IkPipe),
    /// Torn down and holding no slot; drains its queue (any close last), then leaves the map.
    /// `draining` is the pump of an I/O that ended while output may still be on its way.
    Closing {
        draining: Option<AbortOnDrop>,
    },
}

enum Outbound {
    Data(Vec<u8>),
    Close(CloseReason),
}

impl Session {
    fn holds_slot(&self) -> bool {
        !matches!(self.state, SessionState::Closing { .. })
    }
}

struct Session {
    generation: u64,
    ik: bool,
    state: SessionState,
    /// Mesh-clock ms after which the actor reaps it; `None` once established or closing.
    expires_at_ms: Option<u64>,
    /// Data and control in send order: a close never overtakes bytes queued before it.
    outbound: VecDeque<Outbound>,
}

/// One IK session close travelling over the relay (a signal, or the in-band fallback).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Control {
    key: SessionKey,
    reason: CloseReason,
    attempt: u32,
}

/// A self-addressed frame sent after controls: the relay reports a rejected frame before it
/// processes the next one, so an error seen before the echo returns may concern these controls.
struct Barrier {
    id: u64,
    due_ms: u64,
    controls: Vec<Control>,
    probe: bool,
    capacity: bool,
}

/// One relay write, in the order the actor decided it.
enum Wire {
    Data {
        session_id: String,
        dest: String,
        bytes: Vec<u8>,
    },
    Close {
        session_id: String,
        dest: String,
        reason: CloseReason,
    },
    Ack(u64),
}

/// The highest seq delivered on this connection and not yet acked. Every frame is processed
/// (buffered, answered or discarded) when it is delivered, and relay seqs are not contiguous per
/// node, so the ack always names a seq actually delivered here.
#[derive(Default)]
struct Acks {
    latest: Option<u64>,
}

impl Acks {
    fn delivered(&mut self, seq: u64) {
        self.latest = Some(self.latest.map_or(seq, |latest| latest.max(seq)));
    }

    fn take(&mut self) -> Option<u64> {
        self.latest.take()
    }
}

async fn run<C: TunnelConnector, H: CoordHttp>(
    core: Arc<Core<H>>,
    connector: C,
    served: Served,
    dials: Option<mpsc::Receiver<DialCommand>>,
) {
    let mut cursor: <C::Link as TunnelLink>::Cursor = core.load_cursor().await.unwrap_or_default();
    let (new_instance, worker) = spawn_revocation_worker(&core);
    let mut relay = RelayState {
        dials,
        new_instance: Some(new_instance),
        ..RelayState::default()
    };
    let _worker = worker;
    let mut failures: u32 = 0;
    let mut may_reconnect_at_once = true;
    loop {
        let welcomed = match connector.connect(cursor.clone()).await {
            Ok(mut link) => {
                let (welcomed, result) =
                    drive_connection(&core, &mut link, &mut relay, &served).await;
                if let Err(error) = result {
                    tracing::info!(%error, "coordination tunnel dropped");
                }
                cursor = link.cursor();
                welcomed
            }
            Err(error) => {
                tracing::warn!(%error, "coordination tunnel connect failed");
                false
            }
        };
        // A healthy connection that drops reconnects at once, but never twice in a row, so a
        // relay that welcomes and immediately closes still meets the backoff.
        if welcomed && may_reconnect_at_once {
            may_reconnect_at_once = false;
            failures = 0;
            continue;
        }
        may_reconnect_at_once = welcomed;
        failures = if welcomed {
            0
        } else {
            failures.saturating_add(1)
        };
        let backoff = RECONNECT_BASE
            .saturating_mul(1 << failures.min(7))
            .min(RECONNECT_MAX);
        if let Err(error) = core.daemon.mesh().clock().boottime_deadline(backoff).await {
            tracing::warn!(%error, "Mode 2 reconnect backoff timer failed; tunnel stopped");
            return;
        }
    }
}

/// Enrollment and revocation fetches run here, off the session actor, so a slow coordination
/// server never stalls frame processing or acks.
fn spawn_revocation_worker<H: CoordHttp>(
    core: &Arc<Core<H>>,
) -> (mpsc::UnboundedSender<()>, AbortOnDrop) {
    let (tx, mut new_instance) = mpsc::unbounded_channel::<()>();
    let core = core.clone();
    let worker = tokio::spawn(async move {
        let clock = core.daemon.mesh().clock().clone();
        let mut tick = clock.boottime_deadline(REVOCATION_POLL);
        let mut timer_failed = false;
        loop {
            tokio::select! {
                woken = new_instance.recv() => match woken {
                    Some(()) => core.on_new_relay_instance().await,
                    None => return,
                },
                result = &mut tick, if !timer_failed => {
                    if let Err(error) = result {
                        tracing::warn!(%error, "Mode 2 revocation poll timer failed; periodic polling stopped");
                        timer_failed = true;
                        tick = Box::pin(std::future::pending::<Result<(), DaemonError>>());
                    } else {
                        tick = clock.boottime_deadline(REVOCATION_POLL);
                        core.poll_revocations().await;
                    }
                }
            }
        }
    });
    (tx, AbortOnDrop(worker))
}

/// One relay connection: the session actor and the link pump run side by side, so a stalled
/// WebSocket write never stops the actor's reaper or its processing.
async fn drive_connection<L: TunnelLink, H: CoordHttp>(
    core: &Arc<Core<H>>,
    link: &mut L,
    relay: &mut RelayState,
    served: &Served,
) -> (bool, Result<(), TunnelError>) {
    let mut welcomed = false;
    let mut dials = relay.dials.take();
    relay.connections += 1;
    let (events_tx, events) = mpsc::channel(LINK_EVENT_BACKLOG);
    let (wire_tx, wire) = mpsc::channel(WIRE_BACKLOG);
    let node = link.node_id().to_owned();
    let result = {
        let mut conn = Conn::new(core, relay, served.clone(), node, events, wire_tx);
        tokio::select! {
            result = conn.drive(&mut dials, &mut welcomed) => result,
            result = pump_link(core, &mut *link, events_tx, wire) => result,
        }
    };
    relay.dials = dials;
    core.persist_cursor(&link.cursor()).await;
    (welcomed, result)
}

/// The link's only user: relays its events to the actor and performs the actor's writes in order.
/// It holds at most one event the actor is not taking, and keeps writing meanwhile.
async fn pump_link<L: TunnelLink, H: CoordHttp>(
    core: &Arc<Core<H>>,
    link: &mut L,
    events: mpsc::Sender<TunnelEvent>,
    mut wire: mpsc::Receiver<Wire>,
) -> Result<(), TunnelError> {
    let clock = core.daemon.mesh().clock().clone();
    let mut unpersisted: u32 = 0;
    let mut held: Option<TunnelEvent> = None;
    loop {
        tokio::select! {
            event = link.recv(), if held.is_none() => {
                let event = event?;
                if matches!(event, TunnelEvent::Welcome { .. }) {
                    core.persist_cursor(&link.cursor()).await;
                }
                held = Some(event);
            }
            permit = events.reserve(), if held.is_some() => {
                let (Ok(permit), Some(event)) = (permit, held.take()) else {
                    return Ok(());
                };
                let closed = matches!(event, TunnelEvent::Closed);
                permit.send(event);
                if closed {
                    return Ok(());
                }
            }
            Some(write) = wire.recv() => match write {
                Wire::Data { session_id, dest, bytes } => {
                    bounded(&clock, link.send_data(&session_id, &dest, &bytes)).await?;
                }
                Wire::Close { session_id, dest, reason } => {
                    let payload = [reason as u8];
                    let close =
                        link.send_signal(&session_id, &dest, SignalKind::SessionClose, &payload);
                    bounded(&clock, close).await?;
                }
                Wire::Ack(seq) => {
                    bounded(&clock, link.ack(seq)).await?;
                    unpersisted += 1;
                    if unpersisted >= CURSOR_PERSIST_EVERY_ACKS {
                        unpersisted = 0;
                        core.persist_cursor(&link.cursor()).await;
                    }
                }
            },
        }
    }
}

/// One relay write, failing the connection if it is still pending after [`WRITE_TIMEOUT`]; the
/// deadline is armed only for a write that did not complete at once.
async fn bounded(
    clock: &Arc<dyn crate::mesh::BootClock>,
    write: impl Future<Output = Result<(), TunnelError>>,
) -> Result<(), TunnelError> {
    let mut write = std::pin::pin!(write);
    let first = std::future::poll_fn(|cx| {
        std::task::Poll::Ready(match write.as_mut().poll(cx) {
            std::task::Poll::Ready(done) => Some(done),
            std::task::Poll::Pending => None,
        })
    })
    .await;
    if let Some(done) = first {
        return done;
    }
    tokio::select! {
        done = write => done,
        result = clock.boottime_deadline(WRITE_TIMEOUT) => match result {
            Ok(()) => Err(TunnelError::Protocol("relay write timed out")),
            Err(_) => Err(TunnelError::Protocol("mesh clock deadline failed")),
        }
    }
}

enum Event {
    Link(TunnelEvent),
    Session(SessionMsg),
    Lifecycle(Lifecycle),
    Dial(DialCommand),
    Wrote,
    Timer,
}

/// The one actor of a relay connection: it alone owns the session map, every session's state and
/// outbound queue, the acks and the control lane.
struct Conn<'a, H> {
    core: &'a Arc<Core<H>>,
    relay: &'a mut RelayState,
    served: Served,
    node: String,
    clock: Arc<dyn crate::mesh::BootClock>,
    events: mpsc::Receiver<TunnelEvent>,
    wire_tx: mpsc::Sender<Wire>,
    /// Writes decided but not yet handed to the pump, in order.
    wire: VecDeque<Wire>,
    sessions: HashMap<SessionKey, Session>,
    next_generation: u64,
    acks: Acks,
    inbound: Arc<std::sync::atomic::AtomicUsize>,
    msgs_tx: mpsc::Sender<SessionMsg>,
    msgs: mpsc::Receiver<SessionMsg>,
    lifecycle_tx: mpsc::UnboundedSender<Lifecycle>,
    lifecycle: mpsc::UnboundedReceiver<Lifecycle>,
    /// Sessions whose queue may have something to send.
    dirty: VecDeque<SessionKey>,
    /// IK closes not yet sent: they wait here while the relay's signal support is being probed.
    controls: VecDeque<Control>,
    /// Closes sent since the last barrier.
    unbarriered: Vec<Control>,
    probe_unbarriered: bool,
    probing: bool,
    next_barrier: u64,
    barriers: VecDeque<Barrier>,
    retries: Vec<(u64, Control)>,
}

impl<'a, H: CoordHttp> Conn<'a, H> {
    fn new(
        core: &'a Arc<Core<H>>,
        relay: &'a mut RelayState,
        served: Served,
        node: String,
        events: mpsc::Receiver<TunnelEvent>,
        wire_tx: mpsc::Sender<Wire>,
    ) -> Self {
        let (msgs_tx, msgs) = mpsc::channel(OUTBOUND_BACKLOG);
        let (lifecycle_tx, lifecycle) = mpsc::unbounded_channel();
        Self {
            clock: core.daemon.mesh().clock().clone(),
            core,
            relay,
            served,
            node,
            events,
            wire_tx,
            wire: VecDeque::new(),
            sessions: HashMap::new(),
            next_generation: 0,
            acks: Acks::default(),
            inbound: Arc::default(),
            msgs_tx,
            msgs,
            lifecycle_tx,
            lifecycle,
            dirty: VecDeque::new(),
            controls: VecDeque::new(),
            unbarriered: Vec::new(),
            probe_unbarriered: false,
            probing: false,
            next_barrier: 0,
            barriers: VecDeque::new(),
            retries: Vec::new(),
        }
    }

    fn now_ms(&self) -> u64 {
        self.clock.now_ms().max(0) as u64
    }

    async fn drive(
        &mut self,
        dials: &mut Option<mpsc::Receiver<DialCommand>>,
        welcomed: &mut bool,
    ) -> Result<(), TunnelError> {
        let clock = self.clock.clone();
        let mut armed: Option<u64> = None;
        let mut timer: Option<crate::Io<'_, Result<(), DaemonError>>> = None;
        loop {
            let writable = !self.wire.is_empty();
            let accepting = self.wire.len() < WIRE_QUEUE_MAX;
            // A full outbound queue stops relay input (the relay's window pushes back) and session
            // output; lifecycle, dials and the reaper never wait on it.
            let event = tokio::select! {
                event = self.events.recv(), if accepting => match event {
                    Some(event) => Event::Link(event),
                    None => return Ok(()),
                },
                Ok(permit) = self.wire_tx.reserve(), if writable => {
                    if let Some(write) = self.wire.pop_front() {
                        permit.send(write);
                    }
                    Event::Wrote
                }
                Some(msg) = self.msgs.recv(), if accepting => Event::Session(msg),
                Some(change) = self.lifecycle.recv() => Event::Lifecycle(change),
                Some(dial) = async {
                    match dials.as_mut() {
                        Some(dials) => dials.recv().await,
                        None => std::future::pending().await,
                    }
                }, if *welcomed => Event::Dial(dial),
                result = async {
                    match timer.as_mut() {
                        Some(timer) => timer.await,
                        None => std::future::pending().await,
                    }
                } => match result {
                    Ok(()) => Event::Timer,
                    Err(_) => {
                        return Err(TunnelError::Protocol("mesh clock deadline failed"));
                    }
                },
            };
            match event {
                Event::Link(TunnelEvent::Closed) => return Ok(()),
                Event::Link(event) => self.on_link(event, welcomed).await,
                Event::Session(msg) => self.on_session(msg),
                Event::Lifecycle(change) => self.on_lifecycle(change),
                Event::Dial(dial) => self.on_dial(dial),
                Event::Wrote => continue,
                Event::Timer => {
                    armed = None;
                    timer = None;
                    self.on_timer();
                }
            }
            self.flush();
            if self.wire.len() < WIRE_QUEUE_MAX
                && let Some(seq) = self.acks.take()
            {
                self.push_wire(Wire::Ack(seq));
            }
            let due = self.next_due();
            if due != armed {
                armed = due;
                timer = due.map(|due| {
                    clock
                        .boottime_deadline(Duration::from_millis(due.saturating_sub(self.now_ms())))
                });
            }
        }
    }

    fn next_due(&self) -> Option<u64> {
        let sessions = self.sessions.values().filter_map(|s| s.expires_at_ms);
        let retries = self.retries.iter().map(|(due, _)| *due);
        let barriers = self.barriers.iter().map(|b| b.due_ms);
        sessions.chain(retries).chain(barriers).min()
    }

    async fn on_link(&mut self, event: TunnelEvent, welcomed: &mut bool) {
        match event {
            TunnelEvent::Welcome {
                relay_instance_id, ..
            } => {
                *welcomed = true;
                self.sessions.clear();
                if self.relay.relay_instance_id.as_deref() != Some(relay_instance_id.as_str()) {
                    self.relay.relay_instance_id = Some(relay_instance_id);
                    self.relay.signals = SignalSupport::Unknown;
                    if let Some(worker) = &self.relay.new_instance {
                        let _ = worker.send(());
                    }
                }
            }
            TunnelEvent::Data {
                session_id,
                source_node,
                seq,
                ciphertext,
            } => {
                self.acks.delivered(seq);
                self.on_data((source_node, session_id), ciphertext).await;
            }
            TunnelEvent::Signal {
                seq,
                session_id,
                source_node,
                kind,
                ..
            } => {
                self.acks.delivered(seq);
                // The peer ended this session: drop it now, failing everything in flight.
                if kind == SignalKind::SessionClose {
                    self.sessions.remove(&(source_node, session_id));
                }
            }
            TunnelEvent::RelayError { error } => {
                tracing::info!(%error, "coordination relay reported an error");
                self.on_relay_error(&error);
            }
            TunnelEvent::Closed => {}
        }
    }

    async fn on_data(&mut self, key: SessionKey, frame: Vec<u8>) {
        if key.0 == self.node {
            self.on_echo(&key.1, &frame);
            return;
        }
        if !self.sessions.contains_key(&key) {
            return self.open(key, frame).await;
        }
        let core = self.core;
        let Some(session) = self.sessions.get_mut(&key) else {
            return;
        };
        match &mut session.state {
            SessionState::Closing { .. } => {}
            SessionState::IkHandshake(_) | SessionState::Established(_) => self.feed(&key, frame),
            SessionState::Pairing(_) if mode2::decode_close(&frame).is_ok() => {
                self.sessions.remove(&key);
            }
            SessionState::Pairing(pairing) => {
                let (reply, done) = core.pairing_frame(&key, pairing, &frame, &self.node).await;
                session.outbound.push_back(Outbound::Data(reply));
                self.mark_dirty(&key);
                if done {
                    self.close(&key, None);
                }
            }
        }
    }

    /// Buffers an IK frame for Noise; the frame is then processed and is acked. This is safe
    /// only because Noise decrypts a record whole and a record that fails tears the entire
    /// session down: no byte of a partial or forged record is ever delivered or applied.
    fn feed(&mut self, key: &SessionKey, frame: Vec<u8>) {
        let Some(Session {
            state: SessionState::IkHandshake(pipe) | SessionState::Established(pipe),
            ..
        }) = self.sessions.get_mut(key)
        else {
            return;
        };
        let n = frame.len();
        if !pipe.budget.admit(n) {
            tracing::info!("Mode 2 session over its inbound budget");
            return self.close(key, Some(CloseReason::Invalid));
        }
        if pipe.inbound.send(frame).is_err() {
            pipe.budget.release(n);
            self.close(key, Some(CloseReason::Invalid));
        }
    }

    /// The first frame of an unknown session; anything but a pairing start or IK msg1 is discarded.
    async fn open(&mut self, key: SessionKey, frame: Vec<u8>) {
        if !self.has_slot() {
            return;
        }
        match mode2::classify_first_frame(&frame) {
            // A fallback close for a session already gone never opens one.
            FirstFrame::Ik if frame != IK_TEARDOWN => {
                self.open_responder(key.clone());
                self.feed(&key, frame);
            }
            FirstFrame::Pairing => {
                let mut pairing = PairingSession {
                    daemon: self.core.daemon.clone(),
                    attempt: None,
                    expires_at_ms: 0,
                };
                let (reply, done) = self
                    .core
                    .pairing_frame(&key, &mut pairing, &frame, &self.node)
                    .await;
                let expires_at_ms = (!done).then(|| {
                    let ttl = pairing
                        .expires_at_ms
                        .saturating_sub(now_ms(&self.core.daemon))
                        .min(u64::from(pairing::MAX_TTL_SECS) * 1000);
                    self.now_ms() + ttl
                });
                let state = if done {
                    SessionState::Closing { draining: None }
                } else {
                    SessionState::Pairing(pairing)
                };
                self.insert(key.clone(), false, state, expires_at_ms);
                if let Some(session) = self.sessions.get_mut(&key) {
                    session.outbound.push_back(Outbound::Data(reply));
                }
                self.mark_dirty(&key);
            }
            _ => {}
        }
    }

    fn insert(
        &mut self,
        key: SessionKey,
        ik: bool,
        state: SessionState,
        expires_at_ms: Option<u64>,
    ) -> u64 {
        let generation = self.next_generation;
        self.next_generation += 1;
        self.sessions.insert(
            key,
            Session {
                generation,
                ik,
                state,
                expires_at_ms,
                outbound: VecDeque::new(),
            },
        );
        generation
    }

    /// A new IK session's pipe: its frames feed a [`FrameReader`]; a pump returns its output.
    fn pipe(&self, key: &SessionKey, generation: u64) -> (IkPipe, SessionIo) {
        let (inbound, rx) = mpsc::unbounded_channel();
        let (writer, mut outbound) = tokio::io::duplex(SESSION_PIPE_BYTES);
        let close_reason = Arc::new(std::sync::atomic::AtomicU8::new(CloseReason::Invalid as u8));
        let (msgs, pump_key, reason) = (self.msgs_tx.clone(), key.clone(), close_reason.clone());
        let pump = tokio::spawn(async move {
            let mut buf = vec![0u8; SESSION_CHUNK_BYTES];
            loop {
                match outbound.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let output = SessionMsg::Output {
                            key: pump_key.clone(),
                            generation,
                            bytes: buf[..n].to_vec(),
                        };
                        if msgs.send(output).await.is_err() {
                            return;
                        }
                    }
                }
            }
            let reason = reason.load(std::sync::atomic::Ordering::Acquire);
            let reason =
                mode2::decode_close(&[mode2::TAG_CLOSE, reason]).unwrap_or(CloseReason::Invalid);
            let _ = msgs
                .send(SessionMsg::Ended {
                    key: pump_key,
                    generation,
                    reason,
                })
                .await;
        });
        let budget = InboundBytes {
            session: Arc::default(),
            connection: self.inbound.clone(),
        };
        let io = SessionIo {
            reader: FrameReader {
                rx,
                current: None,
                budget: budget.clone(),
            },
            writer,
            key: key.clone(),
            generation,
            lifecycle: self.lifecycle_tx.clone(),
            close_reason,
        };
        let pipe = IkPipe {
            inbound,
            budget,
            pump: AbortOnDrop(pump),
            handshake: None,
        };
        (pipe, io)
    }

    fn ik_deadline(&self) -> Option<u64> {
        Some(self.now_ms() + IK_HANDSHAKE_TIMEOUT.as_millis() as u64)
    }

    /// Responder IK: the one admission (authz subscribed, then liveness) runs after msg1 and
    /// right before msg2, so a refused initiator never gets msg2 and a later revocation still
    /// kills the session.
    fn open_responder(&mut self, key: SessionKey) {
        let generation = self.next_generation;
        let (mut pipe, io) = self.pipe(&key, generation);
        let (daemon, keys, served) = (
            self.core.daemon.clone(),
            self.core.keys.clone(),
            self.served.clone(),
        );
        let handshake = tokio::spawn(async move {
            let runtime = daemon.mesh();
            let reason = io.close_reason.clone();
            let mut admitted = None;
            let checked = noise::respond_checked(io, &keys.noise, |remote| {
                match transport::precheck_ik(runtime, remote, Transport::CoordNoise) {
                    Ok(admission) => {
                        admitted = Some(admission);
                        Ok(())
                    }
                    Err(error) => {
                        reason.store(
                            CloseReason::Revoked as u8,
                            std::sync::atomic::Ordering::Release,
                        );
                        Err(error)
                    }
                }
            })
            .await;
            let (stream, session) = match checked {
                Ok(done) => done,
                Err(error) => return tracing::info!(%error, "Mode 2 IK session refused"),
            };
            let Some(admission) = admitted else {
                return;
            };
            let admission = transport::bind_ik(runtime, admission, &session);
            stream.get_ref().established();
            let _ = served
                .send(Ok(MeshIo::admitted(stream, runtime, admission)))
                .await;
        });
        pipe.handshake = Some(AbortOnDrop(handshake));
        let deadline = self.ik_deadline();
        self.insert(key, true, SessionState::IkHandshake(pipe), deadline);
    }

    fn on_dial(&mut self, dial: DialCommand) {
        let opened = if !self.has_slot() {
            Err(Status::resource_exhausted("too many Mode 2 sessions"))
        } else {
            mode2::new_session_id()
                .map_err(|error| Status::internal(error.to_string()))
                .map(|session_id| {
                    let key = (dial.dest_node, session_id);
                    let generation = self.next_generation;
                    let (pipe, io) = self.pipe(&key, generation);
                    let deadline = self.ik_deadline();
                    self.insert(key, true, SessionState::IkHandshake(pipe), deadline);
                    io
                })
        };
        // A dialer that already gave up leaves nothing behind; the peer never saw the session.
        if let Err(Ok(io)) = dial.reply.send(opened) {
            self.sessions.remove(&io.key);
        }
    }

    fn on_session(&mut self, msg: SessionMsg) {
        let (key, generation) = match &msg {
            SessionMsg::Output {
                key, generation, ..
            }
            | SessionMsg::Ended {
                key, generation, ..
            } => (key.clone(), *generation),
        };
        let Some(session) = self
            .sessions
            .get_mut(&key)
            .filter(|s| s.generation == generation)
        else {
            return;
        };
        let draining = matches!(session.state, SessionState::Closing { draining: Some(_) });
        match msg {
            SessionMsg::Output { bytes, .. } if session.holds_slot() || draining => {
                session.outbound.push_back(Outbound::Data(bytes));
                self.mark_dirty(&key);
            }
            SessionMsg::Ended { reason, .. } if draining => {
                session.state = SessionState::Closing { draining: None };
                session.outbound.push_back(Outbound::Close(reason));
                self.mark_dirty(&key);
            }
            SessionMsg::Ended { reason, .. } if session.holds_slot() => {
                self.close(&key, Some(reason));
            }
            _ => {}
        }
    }

    fn on_lifecycle(&mut self, change: Lifecycle) {
        let closing = self.sessions.values().filter(|s| !s.holds_slot()).count();
        let Some(session) = self.live(&change.key, change.generation) else {
            return;
        };
        let state = std::mem::replace(&mut session.state, SessionState::Closing { draining: None });
        session.expires_at_ms = None;
        match state {
            SessionState::IkHandshake(pipe) if !change.ended => {
                session.state = SessionState::Established(pipe);
            }
            // The I/O is gone: the slot frees now, and the pump's last output and its close follow.
            SessionState::IkHandshake(pipe) | SessionState::Established(pipe)
                if closing < MAX_SESSIONS =>
            {
                session.state = SessionState::Closing {
                    draining: Some(pipe.pump),
                };
            }
            SessionState::IkHandshake(_) | SessionState::Established(_) => {
                session.outbound.push_back(Outbound::Close(change.reason));
                self.mark_dirty(&change.key);
            }
            other => session.state = other,
        }
        self.bound_closing(MAX_CLOSING);
    }

    /// A new session may open while a live slot is free. Lifecycle changes already sent are
    /// applied first, and closing entries are reclaimed rather than ever refusing for them.
    fn has_slot(&mut self) -> bool {
        while let Ok(change) = self.lifecycle.try_recv() {
            self.on_lifecycle(change);
        }
        self.bound_closing(MAX_CLOSING - 1);
        let live = self.sessions.values().filter(|s| s.holds_slot()).count();
        live < MAX_SESSIONS
    }

    /// Reclaims the oldest closing entries beyond `keep`: their unsent output is dropped, but an IK
    /// close still reaches the peer through the control lane.
    fn bound_closing(&mut self, keep: usize) {
        let mut closing: Vec<(u64, SessionKey)> = self
            .sessions
            .iter()
            .filter(|(_, s)| !s.holds_slot())
            .map(|(key, s)| (s.generation, key.clone()))
            .collect();
        if closing.len() <= keep {
            return;
        }
        closing.sort_unstable();
        for (_, key) in closing.drain(..closing.len() - keep) {
            let Some(session) = self.sessions.remove(&key) else {
                continue;
            };
            let close = session.outbound.iter().find_map(|out| match out {
                Outbound::Close(reason) => Some(*reason),
                Outbound::Data(_) => None,
            });
            if let (true, Some(reason)) = (session.ik, close) {
                self.controls.push_back(Control {
                    key,
                    reason,
                    attempt: 0,
                });
            }
        }
        while self.controls.len() > MAX_CLOSING {
            self.controls.pop_front();
        }
    }

    fn mark_dirty(&mut self, key: &SessionKey) {
        if !self.dirty.contains(key) {
            self.dirty.push_back(key.clone());
        }
    }

    fn push_wire(&mut self, write: Wire) {
        self.wire.push_back(write);
        debug_assert!(
            self.wire.len() <= WIRE_QUEUE_MAX,
            "outbound queue over its bound"
        );
    }

    /// The live (not closing) session of this generation.
    fn live(&mut self, key: &SessionKey, generation: u64) -> Option<&mut Session> {
        self.sessions
            .get_mut(key)
            .filter(|s| s.generation == generation && s.holds_slot())
    }

    /// Tears the session down at once (its I/O and PAKE attempt drop here) and queues the close
    /// after anything already queued.
    fn close(&mut self, key: &SessionKey, reason: Option<CloseReason>) {
        let Some(session) = self.sessions.get_mut(key) else {
            return;
        };
        session.state = SessionState::Closing { draining: None };
        session.expires_at_ms = None;
        if let Some(reason) = reason {
            session.outbound.push_back(Outbound::Close(reason));
        }
        self.mark_dirty(key);
        self.bound_closing(MAX_CLOSING);
    }

    fn on_timer(&mut self) {
        let now = self.now_ms();
        let expired: Vec<SessionKey> = self
            .sessions
            .iter()
            .filter(|(_, s)| s.expires_at_ms.is_some_and(|at| at <= now))
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            self.close(&key, Some(CloseReason::Expired));
        }
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.retries)
            .into_iter()
            .partition(|(at, _)| *at <= now);
        self.retries = later;
        self.controls
            .extend(due.into_iter().map(|(_, control)| control));
        while self.barriers.front().is_some_and(|b| b.due_ms <= now) {
            if let Some(lost) = self.barriers.pop_front() {
                self.lost(lost);
            }
        }
    }

    /// A barrier that never came back: a lost probe latches the fallback for this relay instance
    /// (so no second probe can draw another strike), and its closes count as possibly refused.
    fn lost(&mut self, mut barrier: Barrier) {
        if barrier.probe {
            barrier.probe = false;
            self.latch_unsupported();
            for control in barrier.controls.drain(..).rev() {
                self.controls.push_front(control);
            }
        }
        barrier.capacity = true;
        self.resolve(barrier);
    }

    fn latch_unsupported(&mut self) {
        if self.relay.signals == SignalSupport::Unknown {
            tracing::warn!("relay predates session_close; IK closes fall back in-band");
            self.relay.signals = SignalSupport::Unsupported;
        }
        self.probing = false;
    }

    fn on_relay_error(&mut self, error: &str) {
        if error == RELAY_UNKNOWN_FRAME && self.relay.signals == SignalSupport::Unknown {
            self.latch_unsupported();
            // The probe itself was refused: resend that same close in-band straight away.
            let mut probes: Vec<Control> = Vec::new();
            for barrier in self.barriers.iter_mut().filter(|b| b.probe) {
                barrier.probe = false;
                probes.append(&mut barrier.controls);
            }
            if self.probe_unbarriered {
                self.probe_unbarriered = false;
                probes.append(&mut self.unbarriered);
            }
            for control in probes.into_iter().rev() {
                self.controls.push_front(control);
            }
        } else if error == RELAY_CAPACITY {
            for barrier in self.barriers.iter_mut() {
                barrier.capacity = true;
            }
        }
    }

    fn on_echo(&mut self, session_id: &str, frame: &[u8]) {
        let Some(id) = barrier_id(session_id, frame, self.relay.connections) else {
            return;
        };
        while self.barriers.front().is_some_and(|b| b.id <= id) {
            if let Some(barrier) = self.barriers.pop_front() {
                self.resolve(barrier);
            }
        }
    }

    fn resolve(&mut self, barrier: Barrier) {
        if barrier.probe {
            self.probing = false;
            if self.relay.signals == SignalSupport::Unknown && !barrier.capacity {
                self.relay.signals = SignalSupport::Supported;
            }
        }
        if barrier.capacity {
            let now = self.now_ms();
            for mut control in barrier.controls {
                control.attempt += 1;
                if control.attempt < CONTROL_MAX_ATTEMPTS {
                    let backoff = CONTROL_RETRY_BASE.saturating_mul(1 << control.attempt.min(8));
                    self.retries
                        .push((now + backoff.as_millis() as u64, control));
                }
            }
        }
    }

    /// Turns queued session output and closes into relay writes, in order, never past the bound.
    fn flush(&mut self) {
        for key in std::mem::take(&mut self.dirty) {
            if !self.flush_session(&key) {
                self.dirty.push_back(key);
            }
        }
        while self.wire.len() < WIRE_QUEUE_MAX
            && let Some(control) = self.controls.front().cloned()
        {
            if !self.send_control(control) {
                break;
            }
            self.controls.pop_front();
        }
        if !self.unbarriered.is_empty() && self.wire.len() < WIRE_QUEUE_MAX {
            let id = self.next_barrier;
            self.next_barrier += 1;
            let mut frame = vec![BARRIER_TAG];
            frame.extend_from_slice(&self.relay.connections.to_be_bytes());
            frame.extend_from_slice(&id.to_be_bytes());
            self.push_wire(Wire::Data {
                session_id: BARRIER_SESSION.into(),
                dest: self.node.clone(),
                bytes: frame,
            });
            self.barriers.push_back(Barrier {
                id,
                due_ms: self.now_ms() + BARRIER_TIMEOUT.as_millis() as u64,
                controls: std::mem::take(&mut self.unbarriered),
                probe: std::mem::take(&mut self.probe_unbarriered),
                capacity: false,
            });
        }
    }

    /// `false` while the session still has output waiting for room.
    fn flush_session(&mut self, key: &SessionKey) -> bool {
        loop {
            let Some(session) = self.sessions.get_mut(key) else {
                return true;
            };
            if session.outbound.is_empty() {
                if matches!(session.state, SessionState::Closing { draining: None }) {
                    self.sessions.remove(key);
                }
                return true;
            }
            if self.wire.len() >= WIRE_QUEUE_MAX {
                return false;
            }
            let ik = session.ik;
            let Some(next) = session.outbound.pop_front() else {
                continue;
            };
            let (session_id, dest) = (key.1.clone(), key.0.clone());
            match next {
                Outbound::Data(bytes) => self.push_wire(Wire::Data {
                    session_id,
                    dest,
                    bytes,
                }),
                Outbound::Close(reason) if !ik => self.push_wire(Wire::Data {
                    session_id,
                    dest,
                    bytes: mode2::encode_close(reason).to_vec(),
                }),
                Outbound::Close(reason) => self.controls.push_back(Control {
                    key: key.clone(),
                    reason,
                    attempt: 0,
                }),
            }
        }
    }

    /// Queues one IK close, tracked for retry either way; `false` while a probe is still out.
    fn send_control(&mut self, control: Control) -> bool {
        let (session_id, dest) = (control.key.1.clone(), control.key.0.clone());
        match self.relay.signals {
            SignalSupport::Unsupported => {
                self.push_wire(Wire::Data {
                    session_id,
                    dest,
                    bytes: IK_TEARDOWN.to_vec(),
                });
                self.unbarriered.push(control);
                return true;
            }
            SignalSupport::Unknown if self.probing => return false,
            SignalSupport::Unknown => {
                self.probing = true;
                self.probe_unbarriered = true;
            }
            SignalSupport::Supported => {}
        }
        self.push_wire(Wire::Close {
            session_id,
            dest,
            reason: control.reason,
        });
        self.unbarriered.push(control);
        true
    }
}

/// `Some(id)` for this connection's own barrier echo.
fn barrier_id(session_id: &str, frame: &[u8], connection: u64) -> Option<u64> {
    if session_id != BARRIER_SESSION {
        return None;
    }
    let (&tag, rest) = frame.split_first()?;
    let (conn, id) = rest.split_at_checked(8)?;
    (tag == BARRIER_TAG && conn == connection.to_be_bytes())
        .then(|| id.try_into().ok().map(u64::from_be_bytes))
        .flatten()
}

fn pairing_error_code(status: &Status) -> mode2::ErrorCode {
    match status.code() {
        Code::NotFound => mode2::ErrorCode::NotFound,
        Code::Unavailable | Code::ResourceExhausted => mode2::ErrorCode::LockedOut,
        Code::DeadlineExceeded => mode2::ErrorCode::Expired,
        _ => mode2::ErrorCode::Invalid,
    }
}

impl<H: CoordHttp> Core<H> {
    async fn pairing_frame(
        &self,
        key: &SessionKey,
        session: &mut PairingSession,
        frame: &[u8],
        origin_node: &str,
    ) -> (Vec<u8>, bool) {
        let (joiner_node, session_id) = (&key.0, &key.1);
        let path = pairing::PairPath::mode2(
            session_id,
            joiner_node,
            origin_node,
            self.keys.tls_leaf.spki_sha256,
        );
        let error = |code| {
            (
                mode2::encode_pairing_frame(&PairingFrame::Error(code)),
                true,
            )
        };
        let invalid = error(mode2::ErrorCode::Invalid);
        match mode2::decode_pairing_frame(frame) {
            Ok(PairingFrame::StartRequest(body)) if session.attempt.is_none() => {
                let Ok(request) = v1::PairStartRequest::decode(body) else {
                    return invalid;
                };
                match pairing::pair_start_on(&self.daemon, path, request).await {
                    Ok(response) => {
                        let (offer_id, expires_at_ms) = response
                            .context
                            .as_ref()
                            .map(|context| (context.offer_id.clone(), context.expires_at_ms))
                            .unwrap_or_default();
                        session.attempt = Some((offer_id, response.attempt_id.clone()));
                        session.expires_at_ms = expires_at_ms;
                        (
                            mode2::encode_pairing_frame(&PairingFrame::StartResponse(
                                &response.encode_to_vec(),
                            )),
                            false,
                        )
                    }
                    Err(status) => error(pairing_error_code(&status)),
                }
            }
            Ok(PairingFrame::FinishRequest(body)) => {
                let Ok(request) = v1::PairFinishRequest::decode(body) else {
                    return invalid;
                };
                // Only this session's own attempt may finish here; an attempt from a torn-down
                // session on the same key is never resurrected.
                let own = session
                    .attempt
                    .as_ref()
                    .is_some_and(|(offer_id, attempt_id)| {
                        *offer_id == request.offer_id && *attempt_id == request.attempt_id
                    });
                if !own {
                    return invalid;
                }
                session.attempt = None;
                match pairing::pair_finish_on(&self.daemon, path, request).await {
                    Ok(response) => (
                        mode2::encode_pairing_frame(&PairingFrame::FinishResponse(
                            &response.encode_to_vec(),
                        )),
                        true,
                    ),
                    Err(status) => error(pairing_error_code(&status)),
                }
            }
            // Any other frame (or a second start) contradicts the session and tears it down.
            _ => invalid,
        }
    }
}

/// Two daemons on one in-memory relay, for peer_router and integration gates.
#[cfg(any(test, feature = "mesh-test-hooks"))]
pub mod test_support {
    use super::*;

    /// The address both tunnels claim; only its normalized form is ever compared.
    pub const RELAY_URL: &str = "https://relay.test";

    /// An in-process relay: `send_data` lands on the destination node's link, numbered from 0.
    #[derive(Default)]
    pub(super) struct Hub {
        nodes: parking_lot::Mutex<HashMap<String, (mpsc::UnboundedSender<TunnelEvent>, u64)>>,
        /// Drops every frame without closing anything, like a relay that went quiet.
        pub(super) silent: std::sync::atomic::AtomicBool,
    }

    pub(super) struct BridgeLink {
        node: String,
        events: mpsc::UnboundedReceiver<TunnelEvent>,
        hub: Arc<Hub>,
    }

    impl Hub {
        /// Registers `daemon`'s node (its host ed25519 key); the link's first event is a welcome.
        pub(super) fn link(self: &Arc<Self>, daemon: &AkortDaemon) -> BridgeLink {
            let keys = daemon.mesh().host_keys().expect("host keys");
            let node = tunnel::node_id_from_pub(&keys.ed25519.verifying_key().to_bytes());
            let (tx, events) = mpsc::unbounded_channel();
            let _ = tx.send(TunnelEvent::Welcome {
                relay_instance_id: "relay-test".into(),
                resumed: false,
            });
            self.nodes.lock().insert(node.clone(), (tx, 0));
            BridgeLink {
                node,
                events,
                hub: self.clone(),
            }
        }
    }

    impl TunnelLink for BridgeLink {
        type Cursor = DeliveryCursor;

        fn node_id(&self) -> &str {
            &self.node
        }

        fn cursor(&self) -> DeliveryCursor {
            DeliveryCursor::default()
        }

        async fn recv(&mut self) -> Result<TunnelEvent, TunnelError> {
            Ok(self.events.recv().await.unwrap_or(TunnelEvent::Closed))
        }

        async fn ack(&mut self, _seq: u64) -> Result<(), TunnelError> {
            Ok(())
        }

        fn send_data(
            &mut self,
            session_id: &str,
            dest_node: &str,
            ciphertext: &[u8],
        ) -> impl Future<Output = Result<(), TunnelError>> + Send {
            if !self.hub.silent.load(std::sync::atomic::Ordering::SeqCst)
                && let Some((tx, next_seq)) = self.hub.nodes.lock().get_mut(dest_node)
            {
                let _ = tx.send(TunnelEvent::Data {
                    session_id: session_id.to_owned(),
                    source_node: self.node.clone(),
                    seq: *next_seq,
                    ciphertext: ciphertext.to_vec(),
                });
                *next_seq += 1;
            }
            async { Ok(()) }
        }

        fn send_signal(
            &mut self,
            session_id: &str,
            dest_node: &str,
            kind: SignalKind,
            payload: &[u8],
        ) -> impl Future<Output = Result<(), TunnelError>> + Send {
            if !self.hub.silent.load(std::sync::atomic::Ordering::SeqCst)
                && let Some((tx, next_seq)) = self.hub.nodes.lock().get_mut(dest_node)
            {
                let _ = tx.send(TunnelEvent::Signal {
                    session_id: session_id.to_owned(),
                    source_node: self.node.clone(),
                    seq: *next_seq,
                    kind,
                    ciphertext: payload.to_vec(),
                });
                *next_seq += 1;
            }
            async { Ok(()) }
        }
    }

    /// Hands out one link; later reconnects wait forever (the pair lives as long as its relay).
    struct BridgeConnector(parking_lot::Mutex<Option<BridgeLink>>);

    impl TunnelConnector for BridgeConnector {
        type Link = BridgeLink;

        fn connect(
            &self,
            _: DeliveryCursor,
        ) -> impl Future<Output = Result<BridgeLink, TunnelError>> + Send {
            let link = self.0.lock().take();
            async move {
                match link {
                    Some(link) => Ok(link),
                    None => std::future::pending().await,
                }
            }
        }
    }

    /// The coordination HTTP routes with nothing enrolled, revoked or registered.
    pub struct NullHttp;

    impl CoordHttp for NullHttp {
        async fn send(&self, request: HttpRequest) -> Result<HttpReply, DaemonError> {
            let body = match request.method {
                http::Method::GET => serde_json::json!({ "revocations": [] }),
                _ => serde_json::json!({}),
            };
            Ok(HttpReply {
                status: 200,
                body: serde_json::to_vec(&body)?,
            })
        }
    }

    /// Mode 2 running on both daemons over one in-memory relay; dropping it stops both.
    pub struct RelayPair {
        _a: CoordTunnel<NullHttp>,
        _b: CoordTunnel<NullHttp>,
    }

    /// Starts Mode 2 on `a` and `b` and adds each a `SelfHostedRelay` route to the other, so
    /// `dial_peer_via_relay` works both ways. Peer pins are the caller's: the relay never pins.
    pub async fn relay_pair(
        a: &Arc<AkortDaemon>,
        b: &Arc<AkortDaemon>,
    ) -> Result<RelayPair, DaemonError> {
        for (owner, peer) in [(a, b), (b, a)] {
            let peer_env = peer.environment_id().to_owned();
            owner
                .host(move |tx| {
                    let r#ref = Some(tx.make_ref("routes", &format!("mode2-{peer_env}"), 1));
                    tx.put(v1::ConnectionRoute {
                        r#ref,
                        environment_id: peer_env,
                        kind: Some(v1::ConnectionRouteKind::SelfHostedRelay as i32),
                        coordination_url: Some(RELAY_URL.into()),
                        ..Default::default()
                    });
                    Ok(())
                })
                .await
                .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?
                .map_err(|rejection| DaemonError::Invalid(format!("{rejection:?}")))?;
        }
        let hub = Arc::new(Hub::default());
        let config = CoordConfig {
            coordination_url: RELAY_URL.into(),
            enabled: true,
            ..CoordConfig::default()
        };
        let start = |daemon: &Arc<AkortDaemon>| {
            let connector = BridgeConnector(parking_lot::Mutex::new(Some(hub.link(daemon))));
            start_with(daemon, &config, connector, NullHttp)?
                .ok_or_else(|| DaemonError::Invalid("Mode 2 did not start".into()))
        };
        Ok(RelayPair {
            _a: start(a)?,
            _b: start(b)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chrono::{TimeZone, Utc};
    use ed25519_dalek::{Signer, SigningKey};
    use parking_lot::Mutex;
    use tokio::io::{AsyncWriteExt, DuplexStream};

    use super::*;
    use crate::clock::ManualClock;
    use crate::daemon::DaemonConfig;
    use crate::mesh::{DeviceGrant, Scope, ScopeSet};

    const ENV: &str = "env-origin";
    const OPERATOR_SEED: [u8; 32] = [42; 32];
    const NOW_MS: u64 = 1_764_547_200_000;

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Origin {
        daemon: Arc<AkortDaemon>,
        clock: Arc<ManualClock>,
        _dir: TempDir,
    }

    impl Origin {
        fn tick(&self, ms: i64) {
            self.clock.advance(chrono::Duration::milliseconds(ms));
        }
    }

    fn origin(label: &str) -> Origin {
        origin_with(label, |config| config)
    }

    fn origin_with(label: &str, extra: impl FnOnce(DaemonConfig) -> DaemonConfig) -> Origin {
        let path =
            std::env::temp_dir().join(format!("akort-coord-{label}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).expect("temp dir");
        let clock = Arc::new(ManualClock::new(
            Utc.timestamp_millis_opt(NOW_MS as i64).unwrap(),
        ));
        let daemon = AkortDaemon::open(extra(
            DaemonConfig::new(&path)
                .with_environment(ENV, ENV)
                .with_clock(clock.clone()),
        ))
        .expect("open daemon");
        Origin {
            daemon,
            clock,
            _dir: TempDir(path),
        }
    }

    fn operator() -> SigningKey {
        SigningKey::from_bytes(&OPERATOR_SEED)
    }

    fn config() -> CoordConfig {
        CoordConfig {
            coordination_url: "https://coord.example".into(),
            enabled: true,
            operator_pub: Some(operator().verifying_key().to_bytes()),
            wake_privacy: WakePrivacy::Typed,
            tls: None,
        }
    }

    type Script = Box<dyn FnMut(&HttpRequest) -> HttpReply + Send>;

    #[derive(Clone)]
    struct FakeHttp {
        log: Arc<Mutex<Vec<HttpRequest>>>,
        script: Arc<Mutex<Script>>,
        notify: Option<mpsc::UnboundedSender<String>>,
    }

    impl FakeHttp {
        fn new(script: impl FnMut(&HttpRequest) -> HttpReply + Send + 'static) -> Self {
            Self {
                log: Arc::default(),
                script: Arc::new(Mutex::new(Box::new(script))),
                notify: None,
            }
        }

        /// Reports each request's `METHOD /path` as it is sent, so tests await requests as events.
        fn notifying(mut self) -> (Self, mpsc::UnboundedReceiver<String>) {
            let (tx, rx) = mpsc::unbounded_channel();
            self.notify = Some(tx);
            (self, rx)
        }

        /// Enrollment succeeds; revocation fetches return `revocations`.
        fn relay(revocations: Arc<Mutex<Vec<RevocationEnvelope>>>) -> Self {
            Self::new(move |request| match request.method {
                http::Method::GET => reply(
                    200,
                    serde_json::json!({ "revocations": *revocations.lock() }),
                ),
                _ => reply(201, serde_json::json!({ "enrolled": true })),
            })
        }

        fn routes(&self) -> Vec<String> {
            self.log
                .lock()
                .iter()
                .map(|r| {
                    format!(
                        "{} {}",
                        r.method,
                        r.path_and_query.split('?').next().unwrap()
                    )
                })
                .collect()
        }

        fn bodies(&self) -> Vec<serde_json::Value> {
            self.log
                .lock()
                .iter()
                .filter_map(|r| r.json.as_ref())
                .map(|json| serde_json::from_slice(json).unwrap())
                .collect()
        }
    }

    impl CoordHttp for FakeHttp {
        fn send(
            &self,
            request: HttpRequest,
        ) -> impl Future<Output = Result<HttpReply, DaemonError>> + Send {
            let reply = (self.script.lock())(&request);
            if let Some(notify) = &self.notify {
                let path = request.path_and_query.split('?').next().unwrap_or_default();
                let _ = notify.send(format!("{} {path}", request.method));
            }
            self.log.lock().push(request);
            async move { Ok(reply) }
        }
    }

    fn reply(status: u16, body: serde_json::Value) -> HttpReply {
        HttpReply {
            status,
            body: serde_json::to_vec(&body).unwrap(),
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Sent {
        Ack(u64),
        Data {
            session_id: String,
            bytes: Vec<u8>,
        },
        Close {
            session_id: String,
            reason: Vec<u8>,
        },
        /// A `session_close` the relay refused with `error`.
        Rejected {
            session_id: String,
            error: &'static str,
        },
    }

    /// How the fake relay treats `session_close`, and whether its replies to us are held back.
    #[derive(Default)]
    struct RelayMode {
        /// Predates `session_close`: every signal draws `invalid_body`.
        old: bool,
        /// The next this many signals are refused for capacity.
        reject_controls: u32,
        /// The next this many in-band fallback closes are refused for capacity.
        reject_fallbacks: u32,
        /// Every write blocks forever, like a WebSocket whose peer stopped reading.
        stall: bool,
        /// Self-addressed frames and errors wait in `held` until [`Relay::release`].
        hold: bool,
        held: Vec<TunnelEvent>,
    }

    struct FakeLink {
        events: mpsc::UnboundedReceiver<TunnelEvent>,
        /// Weak, so dropping [`Relay::events`] still ends the connection.
        loopback: mpsc::WeakUnboundedSender<TunnelEvent>,
        seq: Arc<std::sync::atomic::AtomicU64>,
        mode: Arc<Mutex<RelayMode>>,
        sent: mpsc::UnboundedSender<Sent>,
        relay_instance_id: Option<String>,
        acked: Option<u64>,
    }

    struct Relay {
        events: mpsc::UnboundedSender<TunnelEvent>,
        sent: mpsc::UnboundedReceiver<Sent>,
        seq: Arc<std::sync::atomic::AtomicU64>,
        mode: Arc<Mutex<RelayMode>>,
        /// Closes seen while waiting for acks; [`Relay::until_ack`] sets them aside.
        closes: Vec<Sent>,
    }

    const ORIGIN_NODE: &str = "origin-node";
    const JOINER: &str = "joiner-node";

    impl FakeLink {
        /// What the relay sends back to us, in the order it would: errors before later echoes.
        fn reply(&self, event: TunnelEvent) {
            let mut mode = self.mode.lock();
            if mode.hold {
                mode.held.push(event);
            } else if let Some(loopback) = self.loopback.upgrade() {
                let _ = loopback.send(event);
            }
        }
    }

    impl TunnelLink for FakeLink {
        type Cursor = DeliveryCursor;

        fn node_id(&self) -> &str {
            ORIGIN_NODE
        }

        fn cursor(&self) -> DeliveryCursor {
            self.relay_instance_id
                .clone()
                .map(|relay| DeliveryCursor::restore(relay, ORIGIN_NODE.into(), self.acked))
                .unwrap_or_default()
        }

        async fn recv(&mut self) -> Result<TunnelEvent, TunnelError> {
            let event = self.events.recv().await.unwrap_or(TunnelEvent::Closed);
            if let TunnelEvent::Welcome {
                relay_instance_id, ..
            } = &event
            {
                self.relay_instance_id = Some(relay_instance_id.clone());
            }
            Ok(event)
        }

        fn ack(&mut self, seq: u64) -> impl Future<Output = Result<(), TunnelError>> + Send {
            self.acked = Some(self.acked.map_or(seq, |acked| acked.max(seq)));
            let _ = self.sent.send(Sent::Ack(seq));
            async { Ok(()) }
        }

        fn send_data(
            &mut self,
            session_id: &str,
            dest_node: &str,
            ciphertext: &[u8],
        ) -> impl Future<Output = Result<(), TunnelError>> + Send {
            let stall = self.mode.lock().stall;
            if stall {
            } else if dest_node == ORIGIN_NODE {
                self.reply(TunnelEvent::Data {
                    session_id: session_id.to_owned(),
                    source_node: ORIGIN_NODE.into(),
                    seq: self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
                    ciphertext: ciphertext.to_vec(),
                });
            } else if ciphertext == IK_TEARDOWN && self.mode.lock().reject_fallbacks > 0 {
                self.mode.lock().reject_fallbacks -= 1;
                let _ = self.sent.send(Sent::Rejected {
                    session_id: session_id.to_owned(),
                    error: RELAY_CAPACITY,
                });
                self.reply(TunnelEvent::RelayError {
                    error: RELAY_CAPACITY.into(),
                });
            } else {
                assert_eq!(dest_node, JOINER);
                let _ = self.sent.send(Sent::Data {
                    session_id: session_id.to_owned(),
                    bytes: ciphertext.to_vec(),
                });
            }
            async move {
                if stall {
                    std::future::pending::<()>().await;
                }
                Ok(())
            }
        }

        fn send_signal(
            &mut self,
            session_id: &str,
            dest_node: &str,
            kind: SignalKind,
            payload: &[u8],
        ) -> impl Future<Output = Result<(), TunnelError>> + Send {
            assert_eq!((dest_node, kind), (JOINER, SignalKind::SessionClose));
            let stall = self.mode.lock().stall;
            let refused = {
                let mut mode = self.mode.lock();
                if stall {
                    None
                } else if mode.old {
                    Some(RELAY_UNKNOWN_FRAME)
                } else if mode.reject_controls > 0 {
                    mode.reject_controls -= 1;
                    Some(RELAY_CAPACITY)
                } else {
                    None
                }
            };
            let session_id = session_id.to_owned();
            match refused {
                Some(error) => {
                    let _ = self.sent.send(Sent::Rejected { session_id, error });
                    self.reply(TunnelEvent::RelayError {
                        error: error.into(),
                    });
                }
                None if stall => {}
                None => {
                    let _ = self.sent.send(Sent::Close {
                        session_id,
                        reason: payload.to_vec(),
                    });
                }
            }
            async move {
                if stall {
                    std::future::pending::<()>().await;
                }
                Ok(())
            }
        }
    }

    fn fake_link() -> (FakeLink, Relay) {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (sent_tx, sent_rx) = mpsc::unbounded_channel();
        let seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mode = Arc::new(Mutex::new(RelayMode::default()));
        (
            FakeLink {
                events: events_rx,
                loopback: events_tx.downgrade(),
                seq: seq.clone(),
                mode: mode.clone(),
                sent: sent_tx,
                relay_instance_id: None,
                acked: None,
            },
            Relay {
                events: events_tx,
                sent: sent_rx,
                seq,
                mode,
                closes: Vec::new(),
            },
        )
    }

    impl Relay {
        fn welcome(&self, relay_instance_id: &str) {
            self.events
                .send(TunnelEvent::Welcome {
                    relay_instance_id: relay_instance_id.into(),
                    resumed: false,
                })
                .unwrap();
        }

        fn data(&mut self, session_id: &str, bytes: &[u8]) -> u64 {
            let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.data_at(session_id, bytes, seq)
        }

        /// Delivers at an explicit seq: one below every pending seq is acked as soon as it is
        /// processed, which makes it a sync point even while other sessions hold acks back.
        fn data_at(&mut self, session_id: &str, bytes: &[u8], seq: u64) -> u64 {
            self.events
                .send(TunnelEvent::Data {
                    session_id: session_id.into(),
                    source_node: JOINER.into(),
                    seq,
                    ciphertext: bytes.to_vec(),
                })
                .unwrap();
            seq
        }

        fn release(&self) {
            let mut mode = self.mode.lock();
            mode.hold = false;
            for event in mode.held.drain(..) {
                self.events.send(event).unwrap();
            }
        }

        async fn next(&mut self) -> Sent {
            self.sent.recv().await.expect("link alive")
        }

        /// Everything sent up to and including `done`.
        async fn until(&mut self, done: impl Fn(&Sent) -> bool) -> Vec<Sent> {
            let mut out = Vec::new();
            loop {
                let sent = self.next().await;
                let stop = done(&sent);
                out.push(sent);
                if stop {
                    return out;
                }
            }
        }

        /// Everything the origin sent up to an ack covering `seq`; closes are set aside.
        async fn until_ack(&mut self, seq: u64) -> Vec<Sent> {
            let sent = self
                .until(|s| matches!(s, Sent::Ack(acked) if *acked >= seq))
                .await;
            let (closes, out) = sent
                .into_iter()
                .partition(|s| matches!(s, Sent::Close { .. } | Sent::Rejected { .. }));
            self.closes.extend::<Vec<Sent>>(closes);
            out
        }
    }

    struct Driven {
        relay: Relay,
        served: mpsc::Receiver<Result<MeshIo, std::io::Error>>,
        task: JoinHandle<RelayState>,
        _worker: AbortOnDrop,
    }

    fn drive(
        core: &Arc<Core<FakeHttp>>,
        state: RelayState,
        served: Option<(Served, mpsc::Receiver<Result<MeshIo, std::io::Error>>)>,
    ) -> Driven {
        let (mut link, relay) = fake_link();
        let (served_tx, served_rx) = served.unwrap_or_else(|| mpsc::channel(8));
        let (new_instance, worker) = spawn_revocation_worker(core);
        let core = core.clone();
        let task = tokio::spawn(async move {
            let mut state = RelayState {
                new_instance: Some(new_instance),
                ..state
            };
            drive_connection(&core, &mut link, &mut state, &served_tx)
                .await
                .1
                .unwrap();
            state
        });
        Driven {
            relay,
            served: served_rx,
            task,
            _worker: worker,
        }
    }

    fn core(origin: &Origin, http: FakeHttp) -> Arc<Core<FakeHttp>> {
        Arc::new(Core::new(&origin.daemon, &config(), http).unwrap())
    }

    async fn mint(o: &Origin) -> v1::CreatePairingOfferResponse {
        pairing::create_offer(
            &o.daemon,
            &crate::daemon::Actor::owner(),
            &crate::mesh::ConnCtx::from_peer_transport(crate::daemon::PeerTransport::UnixSocket),
            v1::CreatePairingOfferRequest {
                joiner_kind: Some(v1::PairingJoinerKind::Device as i32),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    }

    /// A joiner's `PairStart` frame for `minted`'s QR.
    fn start_frame(minted: &v1::CreatePairingOfferResponse) -> Vec<u8> {
        let offer_id = minted.offer.as_ref().unwrap().offer_id.clone();
        let w = pake::password_scalar(&minted.secret, &pake::pake_salt_qr(&offer_id)).unwrap();
        let (_spake, p_a) = pake::Spake2::start(pake::Role::Joiner, &w).unwrap();
        mode2::encode_pairing_frame(&PairingFrame::StartRequest(
            &v1::PairStartRequest {
                offer: Some(v1::pair_start_request::Offer::OfferId(offer_id)),
                p_a,
            }
            .encode_to_vec(),
        ))
    }

    fn offer_id(minted: &v1::CreatePairingOfferResponse) -> String {
        minted.offer.as_ref().unwrap().offer_id.clone()
    }

    fn garbage_msg1() -> Vec<u8> {
        [0x00, 0x60].into_iter().chain([7u8; 96]).collect()
    }

    // ------------------------------------------------------------ on/off

    /// Reports every connect attempt on a channel the test awaits; the link never arrives.
    struct CountingConnector(mpsc::UnboundedSender<()>);

    impl TunnelConnector for CountingConnector {
        type Link = FakeLink;

        fn connect(
            &self,
            _: DeliveryCursor,
        ) -> impl Future<Output = Result<FakeLink, TunnelError>> + Send {
            let _ = self.0.send(());
            std::future::pending()
        }
    }

    /// Every mesh deadline fails, like a host without a usable boottime clock.
    struct FailingClock;

    impl crate::mesh::BootClock for FailingClock {
        fn now_ms(&self) -> i64 {
            NOW_MS as i64
        }

        fn boot_id(&self) -> String {
            "failing-boot".into()
        }

        fn boottime(&self) -> Duration {
            Duration::ZERO
        }

        fn boottime_deadline(&self, _: Duration) -> crate::Io<'_, Result<(), DaemonError>> {
            Box::pin(async {
                Err(DaemonError::Unsupported(
                    "boottime clock unavailable".into(),
                ))
            })
        }

        fn realtime_deadline(&self, _: i64) -> crate::Io<'_, Result<(), DaemonError>> {
            Box::pin(async {
                Err(DaemonError::Unsupported(
                    "realtime clock unavailable".into(),
                ))
            })
        }
    }

    async fn qr_coordination_url(daemon: &Arc<AkortDaemon>) -> Option<String> {
        pairing::create_offer(
            daemon,
            &crate::daemon::Actor::owner(),
            &crate::mesh::ConnCtx::from_peer_transport(crate::daemon::PeerTransport::UnixSocket),
            v1::CreatePairingOfferRequest {
                joiner_kind: Some(v1::PairingJoinerKind::Device as i32),
                ..Default::default()
            },
        )
        .await
        .expect("offer")
        .qr
        .and_then(|qr| qr.coordination_url)
    }

    #[tokio::test]
    async fn off_opens_no_socket_and_sends_no_http() {
        let o = origin("off");
        let (connects, mut connected) = mpsc::unbounded_channel();
        let http = FakeHttp::new(|_| panic!("Mode 2 off must not send HTTP"));
        let off = CoordConfig {
            enabled: false,
            ..config()
        };
        let tunnel = start_with(
            &o.daemon,
            &off,
            CountingConnector(connects.clone()),
            http.clone(),
        )
        .unwrap();
        assert!(tunnel.is_none());
        assert!(start(&o.daemon, off).unwrap().is_none());
        // Off spawns nothing, so no later connect can arrive; the connector is already dropped.
        assert!(connected.try_recv().is_err());
        assert!(http.log.lock().is_empty());

        let on = start_with(
            &o.daemon,
            &config(),
            CountingConnector(connects),
            FakeHttp::relay(Arc::default()),
        )
        .unwrap()
        .expect("on");
        connected.recv().await.expect("Mode 2 on connects");
        assert!(qr_coordination_url(&o.daemon).await.is_some());
        drop(on);
        assert!(
            qr_coordination_url(&o.daemon).await.is_none(),
            "turning Mode 2 off clears QR addressing"
        );
    }

    // ------------------------------------------------------------ demux

    #[tokio::test]
    async fn demux_classifies_first_frame_and_discards_unknown_tags_with_an_ack() {
        let o = origin("demux");
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let mut d = drive(&core, RelayState::default(), None);
        d.relay.welcome("r1");

        for (session, tag) in [("junk-02", 0x02u8), ("junk-7f", 0x7f), ("junk-0f", 0x0f)] {
            let seq = d.relay.data(session, &[tag, 1, 2, 3]);
            assert_eq!(d.relay.until_ack(seq).await, vec![Sent::Ack(seq)]);
        }
        // A discarded session left no state: a pairing start on it is classified afresh.
        let start = mode2::encode_pairing_frame(&PairingFrame::StartRequest(
            &v1::PairStartRequest {
                offer: Some(v1::pair_start_request::Offer::OfferId(
                    "no-such-offer".into(),
                )),
                ..Default::default()
            }
            .encode_to_vec(),
        ));
        let seq = d.relay.data("junk-02", &start);
        assert_eq!(
            d.relay.until_ack(seq).await,
            vec![
                Sent::Data {
                    session_id: "junk-02".into(),
                    bytes: mode2::encode_pairing_frame(&PairingFrame::Error(
                        mode2::ErrorCode::NotFound
                    )),
                },
                Sent::Ack(seq),
            ]
        );

        // 0x00 opens an IK session: later pairing-tagged bytes are stream bytes, never answered
        // in-band; here they make a bad msg1 length, so the session closes out of band.
        d.relay.data("ik", &[0x00]);
        d.relay.data("ik", &start);
        let sent = d.relay.until(|s| matches!(s, Sent::Close { .. })).await;
        assert!(!sent.iter().any(|s| matches!(s, Sent::Data { .. })));
        assert_eq!(
            sent.last(),
            Some(&Sent::Close {
                session_id: "ik".into(),
                reason: vec![CloseReason::Invalid as u8],
            })
        );
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    #[tokio::test]
    async fn pairing_mode_is_pinned_and_a_contradicting_frame_tears_it_down() {
        let o = origin("pin");
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let mut d = drive(&core, RelayState::default(), None);
        d.relay.welcome("r1");
        let seq = d
            .relay
            .data("p", &[mode2::TAG_PAIR_START_REQUEST, 0xff, 0xff]);
        let sent = d.relay.until_ack(seq).await;
        assert_eq!(
            sent[0],
            Sent::Data {
                session_id: "p".into(),
                bytes: mode2::encode_pairing_frame(&PairingFrame::Error(mode2::ErrorCode::Invalid))
            }
        );

        // A pinned pairing session given an IK-looking frame: rejected, not reinterpreted, and
        // its PAKE attempt dies with it.
        let minted = mint(&o).await;
        let seq = d.relay.data("p2", &start_frame(&minted));
        let sent = d.relay.until_ack(seq).await;
        assert!(matches!(
            &sent[0],
            Sent::Data { bytes, .. } if bytes[0] == mode2::TAG_PAIR_START_RESPONSE
        ));
        let seq = d.relay.data("p2", &[0x00, 0x60, 1]);
        assert_eq!(
            d.relay.until_ack(seq).await,
            vec![
                Sent::Data {
                    session_id: "p2".into(),
                    bytes: mode2::encode_pairing_frame(&PairingFrame::Error(
                        mode2::ErrorCode::Invalid
                    )),
                },
                Sent::Ack(seq),
            ]
        );
        assert_eq!(
            o.daemon.mesh().pairing().offer_state(&offer_id(&minted)),
            Some(pairing::OfferState::Burned)
        );
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    // ------------------------------------------------------------ IK

    async fn admit_device(o: &Origin) -> noise::StaticKeypair {
        admit_device_as(o, "phone", false).await
    }

    async fn admit_device_as(o: &Origin, device_id: &str, revoked: bool) -> noise::StaticKeypair {
        let device = noise::StaticKeypair::generate().unwrap();
        let grant = DeviceGrant {
            device_id: device_id.into(),
            principal_id: "owner".into(),
            ed25519_pub: [5; 32],
            x25519_pub: device.public,
            scopes: ScopeSet::of(&[Scope::Read]),
            revoked,
        };
        o.daemon
            .host(move |tx| crate::mesh::insert_device_key(tx, &grant, b"cert", 0))
            .await
            .unwrap()
            .unwrap();
        device
    }

    /// A joiner whose IK completed over the fake relay: its Noise stream, its side of the wire
    /// (origin bytes are written in, joiner bytes read out), and the origin's served session.
    struct Joined {
        stream: noise::NoiseStream<DuplexStream>,
        wire: DuplexStream,
        io: MeshIo,
    }

    /// Runs a joiner IK through the fake relay, chunking msg1 as `cuts` says.
    async fn joiner_ik(
        d: &mut Driven,
        session: &str,
        device: &noise::StaticKeypair,
        origin_noise: [u8; 32],
        cuts: &[usize],
    ) -> Joined {
        let (client_io, mut wire) = tokio::io::duplex(1 << 20);
        let device = noise::StaticKeypair::from_private(device.private.clone());
        let mut initiator =
            tokio::spawn(async move { noise::initiate(client_io, &device, &origin_noise).await });
        let mut msg1 = vec![0u8; 98];
        wire.read_exact(&mut msg1).await.unwrap();
        assert_eq!(&msg1[..2], &[0x00, 0x60]);
        let mut at = 0;
        for &cut in cuts.iter().chain(std::iter::once(&msg1.len())) {
            d.relay.data(session, &msg1[at..cut]);
            at = cut;
        }
        let done = loop {
            tokio::select! {
                done = &mut initiator => break done,
                sent = d.relay.next() => forward_replies(&mut wire, session, vec![sent]).await,
            }
        };
        let (stream, _session) = done.unwrap().expect("IK completes");
        let io = d.served.recv().await.expect("served open").expect("io");
        Joined { stream, wire, io }
    }

    async fn forward_replies(wire: &mut DuplexStream, session: &str, sent: Vec<Sent>) {
        for item in sent {
            if let Sent::Data { session_id, bytes } = item {
                assert_eq!(session_id, session);
                wire.write_all(&bytes).await.unwrap();
            }
        }
    }

    /// The next whole Noise record the joiner wrote.
    async fn joiner_record(j: &mut Joined, plaintext: &[u8]) -> Vec<u8> {
        j.stream.write_all(plaintext).await.unwrap();
        j.stream.flush().await.unwrap();
        let mut record = vec![0u8; 2 + plaintext.len() + 16];
        j.wire.read_exact(&mut record).await.unwrap();
        record
    }

    #[tokio::test]
    async fn ik_reassembles_arbitrary_chunking_and_every_reconnect_forces_a_fresh_ik() {
        let o = origin("ik");
        let device = admit_device(&o).await;
        let origin_noise = o.daemon.mesh().host_keys().unwrap().noise.public;
        let core = core(&o, FakeHttp::relay(Arc::default()));

        let mut d = drive(&core, RelayState::default(), None);
        d.relay.welcome("r1");
        let j = joiner_ik(&mut d, "ik-1", &device, origin_noise, &[1, 2, 7, 50, 97]).await;
        let mut io = j.io;
        assert_eq!(io.ctx().transport, Transport::CoordNoise);
        assert_eq!(io.ctx().device_static, Some(device.public));

        // The relay drops the connection: the admitted session dies with it.
        d.relay.events.send(TunnelEvent::Closed).unwrap();
        let state = d.task.await.unwrap();
        let mut buf = [0u8; 16];
        let read = io.read(&mut buf).await;
        assert!(
            matches!(read, Ok(0) | Err(_)),
            "old IK session is torn down"
        );

        // Reconnect (same relay instance, resumed): the old session id is unknown now, and a fresh
        // IK on a new session id is admitted.
        let mut d = drive(&core, state, None);
        d.relay.welcome("r1");
        let stale = d.relay.data("ik-1", &[0x13, 0x37]);
        assert_eq!(d.relay.until_ack(stale).await, vec![Sent::Ack(stale)]);
        let j = joiner_ik(&mut d, "ik-2", &device, origin_noise, &[]).await;
        assert_eq!(j.io.ctx().device_static, Some(device.public));
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    /// R6+R2 P1-A: a split record held its frames' acks until the tail came, so 64 such frames
    /// filled the relay's queue for this node and deadlocked every session to it. Frames are acked
    /// once buffered; a record whose tail is forged kills the session and nothing of it applies.
    #[tokio::test]
    async fn a_split_record_is_acked_as_buffered_and_a_forged_tail_kills_the_session_unapplied() {
        let o = origin("split");
        let device = admit_device(&o).await;
        let origin_noise = o.daemon.mesh().host_keys().unwrap().noise.public;
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let mut d = drive(&core, RelayState::default(), None);
        d.relay.welcome("r1");
        let mut j = joiner_ik(&mut d, "s", &device, origin_noise, &[]).await;

        let record = joiner_record(&mut j, b"hello").await;
        let head = d.relay.data("s", &record[..9]);
        d.relay.until_ack(head).await;
        let tail = d.relay.data("s", &record[9..]);
        d.relay.until_ack(tail).await;
        let mut plain = [0u8; 5];
        j.io.read_exact(&mut plain).await.unwrap();
        assert_eq!(&plain, b"hello");

        let mut record = joiner_record(&mut j, b"world").await;
        record[12] ^= 0x01;
        let head = d.relay.data("s", &record[..9]);
        d.relay.until_ack(head).await;
        d.relay.data("s", &record[9..]);
        let mut buf = [0u8; 16];
        assert!(
            j.io.read(&mut buf).await.is_err(),
            "no byte of the forged record is delivered"
        );
        drop(j.io);
        let sent = d
            .relay
            .until(|s| matches!(s, Sent::Close { session_id, .. } if session_id == "s"))
            .await;
        assert!(!sent.iter().any(|s| matches!(s, Sent::Data { .. })));
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    /// R6+R2 P1-A: WebSocket writes ran on the actor, so one stalled write froze the reaper.
    #[tokio::test]
    async fn a_stalled_relay_write_never_blocks_reaping() {
        let mesh_clock = Arc::new(crate::mesh::clock::FakeBootClock::new(NOW_MS as i64));
        let o = origin_with("stall", {
            let mesh_clock = mesh_clock.clone();
            move |config| config.with_mesh_clock(mesh_clock)
        });
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let (dial_tx, dial_rx) = mpsc::channel(1);
        let state = RelayState {
            dials: Some(dial_rx),
            ..RelayState::default()
        };
        let mut d = drive(&core, state, None);
        d.relay.welcome("r1");
        // One close first, so the relay is known to carry signals and later closes go out at once.
        d.relay.data("g", &garbage_msg1());
        d.relay.until(|s| matches!(s, Sent::Close { .. })).await;
        let sync = d.relay.data("sync", &[0x7f]);
        d.relay.until_ack(sync).await;
        let dial = async || {
            let (reply, opened) = tokio::sync::oneshot::channel();
            dial_tx
                .send(DialCommand {
                    dest_node: JOINER.into(),
                    reply,
                })
                .await
                .unwrap();
            opened.await.unwrap().unwrap()
        };
        let mut first = Vec::new();
        for _ in 0..3 {
            first.push(dial().await);
        }
        mesh_clock.advance(IK_HANDSHAKE_TIMEOUT / 2);
        let mut later = dial().await;

        d.relay.mode.lock().stall = true;
        mesh_clock.advance(IK_HANDSHAKE_TIMEOUT / 2);
        let mut buf = [0u8; 1];
        assert_eq!(first[0].read(&mut buf).await.unwrap(), 0, "reaped");
        // Those three closes are now stuck behind a write that never completes.
        mesh_clock.advance(IK_HANDSHAKE_TIMEOUT / 2);
        assert_eq!(
            later.read(&mut buf).await.unwrap(),
            0,
            "reaped while writes are stuck"
        );
    }

    /// R6+R2 P1-A: with a write stalled, a full outbound queue stopped the actor from taking
    /// session ends, so dead sessions (keepalive teardowns included: h2 drops the session's I/O)
    /// kept their slots; and the stalled write itself held the connection forever.
    #[tokio::test]
    async fn a_stalled_write_never_pins_ended_sessions_and_times_the_connection_out() {
        let mesh_clock = Arc::new(crate::mesh::clock::FakeBootClock::new(NOW_MS as i64));
        let o = origin_with("stall-flood", {
            let mesh_clock = mesh_clock.clone();
            move |config| config.with_mesh_clock(mesh_clock)
        });
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let (mut link, mut relay) = fake_link();
        let (dial_tx, dial_rx) = mpsc::channel(1);
        let (served, _served) = mpsc::channel(8);
        let task = tokio::spawn(async move {
            let mut state = RelayState {
                dials: Some(dial_rx),
                ..RelayState::default()
            };
            drive_connection(&core, &mut link, &mut state, &served)
                .await
                .1
        });
        relay.welcome("r1");
        let sync = relay.data("sync", &[0x7f]);
        relay.until_ack(sync).await;
        let dial = async || {
            let (reply, opened) = tokio::sync::oneshot::channel();
            dial_tx
                .send(DialCommand {
                    dest_node: JOINER.into(),
                    reply,
                })
                .await
                .unwrap();
            opened.await.unwrap()
        };
        let mut sessions = Vec::new();
        for _ in 0..MAX_SESSIONS {
            sessions.push(dial().await.unwrap());
        }
        assert!(
            matches!(dial().await, Err(status) if status.code() == Code::ResourceExhausted),
            "the map is full"
        );

        relay.mode.lock().stall = true;
        // Far more output than the outbound queue holds, then more relay input on top.
        for io in &mut sessions {
            io.write_all(&vec![7u8; 3 * SESSION_CHUNK_BYTES])
                .await
                .unwrap();
        }
        for i in 0..2 * WIRE_QUEUE_MAX {
            relay.data(
                &format!("flood-{i}"),
                &[mode2::TAG_PAIR_START_REQUEST, 0xff],
            );
        }
        drop(sessions);
        for _ in 0..MAX_SESSIONS {
            assert!(dial().await.is_ok(), "every ended session freed its slot");
        }

        mesh_clock.advance(WRITE_TIMEOUT);
        assert!(
            matches!(
                task.await.unwrap(),
                Err(TunnelError::Protocol("relay write timed out"))
            ),
            "a write stalled past the bound fails the connection"
        );
    }

    /// R6+R2 P1-A: with a write stalled, two waves of ended sessions left 512 closing entries
    /// and no live one, yet closing entries counted against admission, so every dial was refused.
    #[tokio::test]
    async fn closing_sessions_never_refuse_a_new_dial() {
        let o = origin("closing-cap");
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let (mut link, mut relay) = fake_link();
        let (dial_tx, dial_rx) = mpsc::channel(1);
        let (served, _served) = mpsc::channel(8);
        let _task = AbortOnDrop(tokio::spawn(async move {
            let mut state = RelayState {
                dials: Some(dial_rx),
                ..RelayState::default()
            };
            let _ = drive_connection(&core, &mut link, &mut state, &served).await;
        }));
        relay.welcome("r1");
        let sync = relay.data("sync", &[0x7f]);
        relay.until_ack(sync).await;
        let dial = async || {
            let (reply, opened) = tokio::sync::oneshot::channel();
            dial_tx
                .send(DialCommand {
                    dest_node: JOINER.into(),
                    reply,
                })
                .await
                .unwrap();
            opened.await.unwrap()
        };
        relay.mode.lock().stall = true;
        for wave in 0..2 {
            let mut sessions = Vec::new();
            for _ in 0..MAX_SESSIONS {
                sessions.push(
                    dial()
                        .await
                        .unwrap_or_else(|_| panic!("wave {wave} admitted")),
                );
            }
            // Output that the stalled relay never takes, so these entries cannot drain.
            for io in &mut sessions {
                io.write_all(&vec![7u8; 3 * SESSION_CHUNK_BYTES])
                    .await
                    .unwrap();
            }
            drop(sessions);
        }
        for _ in 0..MAX_SESSIONS {
            assert!(
                dial().await.is_ok(),
                "a new dial is admitted, not RESOURCE_EXHAUSTED"
            );
        }
    }

    /// R6+R2 P1-A: unacked bytes are bounded per session and per connection; overflow tears down.
    #[tokio::test]
    async fn inbound_bytes_past_a_session_or_connection_cap_tear_the_session_down() {
        let o = origin("caps");
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let (dial_tx, dial_rx) = mpsc::channel(1);
        let state = RelayState {
            dials: Some(dial_rx),
            ..RelayState::default()
        };
        let mut d = drive(&core, state, None);
        d.relay.welcome("r1");
        let sync = d.relay.data("sync", &[0x7f]);
        d.relay.until_ack(sync).await;
        // Dialed sessions nobody reads: every byte the relay sends them stays buffered.
        let mut held = Vec::new();
        let mut dial = async || {
            let (reply, opened) = tokio::sync::oneshot::channel();
            dial_tx
                .send(DialCommand {
                    dest_node: JOINER.into(),
                    reply,
                })
                .await
                .unwrap();
            let io = opened.await.unwrap().unwrap();
            let session = io.key.1.clone();
            held.push(io);
            session
        };
        let chunk = vec![0x13u8; SESSION_INBOUND_MAX / 4];

        let one = dial().await;
        for _ in 0..5 {
            d.relay.data(&one, &chunk);
        }
        let sent = d.relay.until(|s| matches!(s, Sent::Close { .. })).await;
        assert_eq!(
            sent.last(),
            Some(&Sent::Close {
                session_id: one,
                reason: vec![CloseReason::Invalid as u8],
            }),
            "the session cap"
        );

        let per_session = 3 * chunk.len();
        let mut closed = None;
        for _ in 0..=CONNECTION_INBOUND_MAX / per_session {
            let session = dial().await;
            for _ in 0..2 {
                d.relay.data(&session, &chunk);
            }
            let last = d.relay.data(&session, &chunk);
            d.relay.until_ack(last).await;
            if let Some(Sent::Close { session_id, .. }) = d.relay.closes.pop() {
                closed = Some((session_id, session));
                break;
            }
        }
        let (closed, last) = closed.expect("the connection cap");
        assert_eq!(closed, last, "the session that overflowed the connection");
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    #[tokio::test]
    async fn frames_for_a_failing_or_dead_ik_session_are_processed_then_acked() {
        // Re-delivered seqs at or below the ack watermark never reach the driver: `TunnelClient`
        // re-acks and skips them (akort-mesh tunnel tests), so this covers the driver's part.
        let o = origin("dup");
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let mut d = drive(&core, RelayState::default(), None);
        d.relay.welcome("r1");
        // An unpinned/garbage msg1 split over frames: each frame is acked once buffered.
        d.relay.data("bad", &[0x00]);
        d.relay.data("bad", &[0x60; 96]);
        let last = d.relay.data("bad", &[7]);
        let sent = d.relay.until_ack(last).await;
        assert!(sent.iter().all(|s| matches!(s, Sent::Ack(_))));
        d.relay.until(|s| matches!(s, Sent::Close { .. })).await;
        // Later frames on that session are discarded as unknown; each is acked.
        for _ in 0..3 {
            let seq = d.relay.data("bad", &[0x13, 0x37]);
            let sent = d.relay.until_ack(seq).await;
            assert!(sent.iter().all(|s| matches!(s, Sent::Ack(_))), "{sent:?}");
            assert_eq!(sent.last(), Some(&Sent::Ack(seq)));
        }
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    /// P2: a session's close went out on another channel than its data and could overtake it.
    #[tokio::test]
    async fn a_close_never_overtakes_the_data_queued_before_it() {
        let o = origin("order");
        let device = admit_device(&o).await;
        let origin_noise = o.daemon.mesh().host_keys().unwrap().noise.public;
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let mut d = drive(&core, RelayState::default(), None);
        d.relay.welcome("r1");
        let mut j = joiner_ik(&mut d, "s", &device, origin_noise, &[]).await;
        let payload: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        j.io.write_all(&payload).await.unwrap();
        j.io.flush().await.unwrap();
        drop(j.io);
        let sent = d
            .relay
            .until(|s| matches!(s, Sent::Close { session_id, .. } if session_id == "s"))
            .await;
        forward_replies(&mut j.wire, "s", sent).await;
        drop(j.wire);
        let mut received = Vec::new();
        let _ = j.stream.read_to_end(&mut received).await;
        assert_eq!(
            received.len(),
            payload.len(),
            "every byte precedes the close"
        );
        assert!(received == payload);
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    /// P2: a static shared by a live pin and a revoked device passed the pre-msg2 check.
    #[tokio::test]
    async fn a_static_shared_with_a_revoked_device_never_gets_msg2() {
        let o = origin("shared");
        let shared = admit_device_as(&o, "revoked-phone", true).await;
        let pin = crate::mesh::PeerPin {
            env_id: "env-shared".into(),
            ed25519_pub: [8; 32],
            noise_x25519_pub: shared.public,
            sealing_x25519_pub: [9; 32],
            revoked: false,
        };
        o.daemon
            .host(move |tx| crate::mesh::pin_peer(tx, &pin, 0))
            .await
            .unwrap()
            .unwrap();
        let origin_noise = o.daemon.mesh().host_keys().unwrap().noise.public;
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let mut d = drive(&core, RelayState::default(), None);
        d.relay.welcome("r1");
        let (client_io, mut wire) = tokio::io::duplex(1 << 20);
        let initiator =
            tokio::spawn(async move { noise::initiate(client_io, &shared, &origin_noise).await });
        let mut msg1 = vec![0u8; 98];
        wire.read_exact(&mut msg1).await.unwrap();
        d.relay.data("shared", &msg1);
        let sent = d.relay.until(|s| matches!(s, Sent::Close { .. })).await;
        assert!(
            !sent.iter().any(|s| matches!(s, Sent::Data { .. })),
            "no msg2: {sent:?}"
        );
        assert_eq!(
            sent.last(),
            Some(&Sent::Close {
                session_id: "shared".into(),
                reason: vec![CloseReason::Revoked as u8],
            })
        );
        drop(wire);
        assert!(initiator.await.unwrap().is_err());
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    // ------------------------------------------------------------ session lifecycle

    /// R6: abandoned sessions lived until the connection died, so 256 of them shut Mode 2 out.
    #[tokio::test]
    async fn abandoned_sessions_are_reaped_on_the_mesh_clock_and_never_fill_the_map() {
        let mesh_clock = Arc::new(crate::mesh::clock::FakeBootClock::new(NOW_MS as i64));
        let o = origin_with("reap", {
            let mesh_clock = mesh_clock.clone();
            move |config| config.with_mesh_clock(mesh_clock)
        });
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let mut d = drive(&core, RelayState::default(), None);
        d.relay.welcome("r1");

        // One pairing session whose joiner never finishes.
        let minted = mint(&o).await;
        let seq = d.relay.data("pair", &start_frame(&minted));
        let sent = d.relay.until_ack(seq).await;
        assert!(
            matches!(&sent[0], Sent::Data { bytes, .. } if bytes[0] == mode2::TAG_PAIR_START_RESPONSE)
        );
        // The rest of the map: IK sessions stuck before msg1 completes.
        d.relay
            .seq
            .store(1_000, std::sync::atomic::Ordering::SeqCst);
        for i in 1..MAX_SESSIONS {
            d.relay.data(&format!("ik-{i}"), &[0x00]);
        }
        let bogus = mode2::encode_pairing_frame(&PairingFrame::StartRequest(
            &v1::PairStartRequest::default().encode_to_vec(),
        ));
        let late = d.relay.data_at("late", &bogus, 500);
        let sent = d.relay.until(|s| *s == Sent::Ack(late)).await;
        assert!(
            sent.iter().all(|s| matches!(s, Sent::Ack(_))),
            "the map is full: discarded unanswered"
        );

        mesh_clock.advance(Duration::from_secs(u64::from(pairing::DEFAULT_TTL_SECS)));
        let mut closes = 0;
        let mut pairing_closed = false;
        while closes < MAX_SESSIONS - 1 || !pairing_closed {
            match d.relay.next().await {
                Sent::Close { reason, .. } => {
                    assert_eq!(reason, vec![CloseReason::Expired as u8]);
                    closes += 1;
                }
                Sent::Data { session_id, bytes } => {
                    assert_eq!(
                        (session_id.as_str(), bytes),
                        ("pair", mode2::encode_close(CloseReason::Expired).to_vec())
                    );
                    pairing_closed = true;
                }
                Sent::Ack(_) => {}
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(
            o.daemon.mesh().pairing().offer_state(&offer_id(&minted)),
            Some(pairing::OfferState::Burned),
            "the reaped session's PAKE attempt is abandoned"
        );
        let seq = d.relay.data("after", &bogus);
        let sent = d.relay.until_ack(seq).await;
        assert!(
            sent.iter()
                .any(|s| matches!(s, Sent::Data { session_id, .. } if session_id == "after")),
            "the reaped map has room again: {sent:?}"
        );
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    /// R6: a peer close tore the session down, but a later finish could still resurrect its PAKE.
    #[tokio::test]
    async fn a_torn_down_sessions_pake_attempt_is_abandoned_and_never_finished_on_a_new_session() {
        let o = origin("pake-gen");
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let mut d = drive(&core, RelayState::default(), None);
        d.relay.welcome("r1");
        let first = mint(&o).await;
        let seq = d.relay.data("pair", &start_frame(&first));
        let sent = d.relay.until_ack(seq).await;
        let Sent::Data { bytes, .. } = &sent[0] else {
            panic!("start answered");
        };
        let Ok(PairingFrame::StartResponse(body)) = mode2::decode_pairing_frame(bytes) else {
            panic!("start answered");
        };
        let old_attempt = v1::PairStartResponse::decode(body).unwrap().attempt_id;

        let seq = d
            .relay
            .data("pair", &mode2::encode_close(CloseReason::Invalid));
        assert_eq!(d.relay.until_ack(seq).await, vec![Sent::Ack(seq)]);
        let table = o.daemon.mesh().pairing();
        assert_eq!(
            table.offer_state(&offer_id(&first)),
            Some(pairing::OfferState::Burned)
        );

        let second = mint(&o).await;
        let seq = d.relay.data("pair", &start_frame(&second));
        d.relay.until_ack(seq).await;
        let old_finish = mode2::encode_pairing_frame(&PairingFrame::FinishRequest(
            &v1::PairFinishRequest {
                offer_id: offer_id(&first),
                attempt_id: old_attempt,
                c_a: vec![0; 32],
                join_ciphertext: vec![1],
            }
            .encode_to_vec(),
        ));
        let seq = d.relay.data("pair", &old_finish);
        assert_eq!(
            d.relay.until_ack(seq).await,
            vec![
                Sent::Data {
                    session_id: "pair".into(),
                    bytes: mode2::encode_pairing_frame(&PairingFrame::Error(
                        mode2::ErrorCode::Invalid
                    )),
                },
                Sent::Ack(seq),
            ]
        );
        assert_eq!(
            table.offer_state(&offer_id(&first)),
            Some(pairing::OfferState::Burned)
        );
        assert_ne!(
            table.offer_state(&offer_id(&second)),
            Some(pairing::OfferState::Consumed)
        );
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    // ------------------------------------------------------------ control signals

    /// R2: the relay had no room for the close and it was never resent.
    #[tokio::test]
    async fn a_close_the_relay_has_no_room_for_is_retried_on_the_mesh_clock() {
        let mesh_clock = Arc::new(crate::mesh::clock::FakeBootClock::new(NOW_MS as i64));
        let o = origin_with("retry", {
            let mesh_clock = mesh_clock.clone();
            move |config| config.with_mesh_clock(mesh_clock)
        });
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let mut d = drive(&core, RelayState::default(), None);
        d.relay.mode.lock().reject_controls = 1;
        d.relay.welcome("r1");
        d.relay.data("full", &garbage_msg1());
        let rejected = d.relay.until(|s| matches!(s, Sent::Rejected { .. })).await;
        assert_eq!(
            rejected.last(),
            Some(&Sent::Rejected {
                session_id: "full".into(),
                error: RELAY_CAPACITY,
            })
        );
        // The barrier echo is queued behind the refusal; a later frame syncs past both.
        let sync = d.relay.data("sync", &[0x7f]);
        d.relay.until_ack(sync).await;
        mesh_clock.advance(CONTROL_RETRY_BASE * 2);
        let retried = d.relay.until(|s| matches!(s, Sent::Close { .. })).await;
        assert_eq!(
            retried.last(),
            Some(&Sent::Close {
                session_id: "full".into(),
                reason: vec![CloseReason::Invalid as u8],
            })
        );
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    /// R2: on a relay predating `session_close`, the refused close itself was never resent.
    #[tokio::test]
    async fn an_old_relay_refuses_one_signal_and_that_same_close_falls_back_at_once() {
        let o = origin("old-relay");
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let mut d = drive(&core, RelayState::default(), None);
        d.relay.mode.lock().old = true;
        d.relay.welcome("r1");
        d.relay.data("first", &garbage_msg1());
        let sent = d.relay.until(|s| matches!(s, Sent::Data { .. })).await;
        let rejected: Vec<_> = sent
            .iter()
            .filter(|s| matches!(s, Sent::Rejected { .. }))
            .collect();
        assert_eq!(rejected.len(), 1);
        assert_eq!(
            sent.last(),
            Some(&Sent::Data {
                session_id: "first".into(),
                bytes: IK_TEARDOWN.to_vec(),
            }),
            "the refused close is resent in-band straight away"
        );
        d.relay.data("second", &garbage_msg1());
        let sent = d.relay.until(|s| matches!(s, Sent::Data { .. })).await;
        assert!(!sent.iter().any(|s| matches!(s, Sent::Rejected { .. })));
        assert_eq!(
            sent.last(),
            Some(&Sent::Data {
                session_id: "second".into(),
                bytes: IK_TEARDOWN.to_vec(),
            })
        );
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    /// R6: concurrent closes each probed an old relay, and three strikes disconnect.
    #[tokio::test]
    async fn concurrent_closes_on_an_old_relay_send_one_unsupported_signal_and_never_disconnect() {
        let o = origin("old-relay-many");
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let mut d = drive(&core, RelayState::default(), None);
        {
            let mut mode = d.relay.mode.lock();
            mode.old = true;
            mode.hold = true;
        }
        d.relay.welcome("r1");
        // Each first frame overflows its session's budget, so all three are torn down in the actor,
        // in order, before the ack of the last one goes out.
        let mut last = 0;
        for session in ["a", "b", "c"] {
            let mut frame = vec![0x13u8; SESSION_INBOUND_MAX + 1];
            frame[..2].copy_from_slice(&[0x00, 0x60]);
            last = d.relay.data(session, &frame);
        }
        let sent = d
            .relay
            .until(|s| matches!(s, Sent::Ack(a) if *a >= last))
            .await;
        let signals = sent
            .iter()
            .filter(|s| matches!(s, Sent::Rejected { .. } | Sent::Close { .. }))
            .count();
        assert_eq!(
            signals, 1,
            "one probe while the outcome is unknown: {sent:?}"
        );
        d.relay.release();
        let mut fallbacks = std::collections::BTreeSet::new();
        while fallbacks.len() < 3 {
            match d.relay.next().await {
                Sent::Data { session_id, bytes } => {
                    assert_eq!(bytes, IK_TEARDOWN.to_vec());
                    fallbacks.insert(session_id);
                }
                Sent::Ack(_) => {}
                other => panic!("no second signal on this relay instance: {other:?}"),
            }
        }
        assert!(!d.task.is_finished(), "never disconnected");
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    /// R6+R2 P1-B: an old relay could refuse the in-band fallback for capacity, and that send
    /// bypassed the retry bookkeeping.
    #[tokio::test]
    async fn a_fallback_close_the_old_relay_has_no_room_for_is_retried() {
        let mesh_clock = Arc::new(crate::mesh::clock::FakeBootClock::new(NOW_MS as i64));
        let o = origin_with("fallback-retry", {
            let mesh_clock = mesh_clock.clone();
            move |config| config.with_mesh_clock(mesh_clock)
        });
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let mut d = drive(&core, RelayState::default(), None);
        {
            let mut mode = d.relay.mode.lock();
            mode.old = true;
            mode.reject_fallbacks = 1;
        }
        d.relay.welcome("r1");
        d.relay.data("a", &garbage_msg1());
        let refused = d
            .relay
            .until(|s| {
                *s == Sent::Rejected {
                    session_id: "a".into(),
                    error: RELAY_CAPACITY,
                }
            })
            .await;
        assert_eq!(
            refused
                .iter()
                .filter(
                    |s| matches!(s, Sent::Rejected { error, .. } if *error == RELAY_UNKNOWN_FRAME)
                )
                .count(),
            1
        );
        let sync = d.relay.data("sync", &[0x7f]);
        d.relay.until_ack(sync).await;
        mesh_clock.advance(CONTROL_RETRY_BASE * 2);
        let retried = d.relay.until(|s| matches!(s, Sent::Data { .. })).await;
        assert_eq!(
            retried.last(),
            Some(&Sent::Data {
                session_id: "a".into(),
                bytes: IK_TEARDOWN.to_vec(),
            })
        );
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    /// R6+R2 P1-B: a probe whose outcome never came back let the next close probe again.
    #[tokio::test]
    async fn a_probe_that_times_out_latches_the_fallback_for_the_relay_instance() {
        let mesh_clock = Arc::new(crate::mesh::clock::FakeBootClock::new(NOW_MS as i64));
        let o = origin_with("probe-timeout", {
            let mesh_clock = mesh_clock.clone();
            move |config| config.with_mesh_clock(mesh_clock)
        });
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let mut d = drive(&core, RelayState::default(), None);
        d.relay.mode.lock().hold = true;
        d.relay.welcome("r1");
        d.relay.data("a", &garbage_msg1());
        d.relay.until(|s| matches!(s, Sent::Close { .. })).await;
        mesh_clock.advance(BARRIER_TIMEOUT);
        let resent = d.relay.until(|s| matches!(s, Sent::Data { .. })).await;
        assert_eq!(
            resent.last(),
            Some(&Sent::Data {
                session_id: "a".into(),
                bytes: IK_TEARDOWN.to_vec(),
            })
        );
        d.relay.data("b", &garbage_msg1());
        let sent = d.relay.until(|s| matches!(s, Sent::Data { .. })).await;
        assert!(
            !sent
                .iter()
                .any(|s| matches!(s, Sent::Close { .. } | Sent::Rejected { .. })),
            "no second probe: {sent:?}"
        );
        assert_eq!(
            sent.last(),
            Some(&Sent::Data {
                session_id: "b".into(),
                bytes: IK_TEARDOWN.to_vec(),
            })
        );
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    /// R6+R2 P2: a short-TTL offer could expire while its rendezvous was still being published.
    #[tokio::test]
    async fn mode_2_refuses_offers_too_short_to_publish_and_one_expiring_mid_publish() {
        let o = Arc::new(origin("short-ttl"));
        let clock = o.clone();
        let http = FakeHttp::new(move |request| {
            if request.path_and_query == "/v1/rendezvous" {
                clock.tick(i64::from(pairing::MIN_PUBLISHED_TTL_SECS) * 1000);
            }
            reply(201, serde_json::json!({}))
        });
        let (connects, _connected) = mpsc::unbounded_channel();
        let on = start_with(&o.daemon, &config(), CountingConnector(connects), http)
            .unwrap()
            .expect("on");
        let offer = |ttl_secs| {
            let daemon = o.daemon.clone();
            async move {
                pairing::create_offer(
                    &daemon,
                    &crate::daemon::Actor::owner(),
                    &crate::mesh::ConnCtx::from_peer_transport(
                        crate::daemon::PeerTransport::UnixSocket,
                    ),
                    v1::CreatePairingOfferRequest {
                        joiner_kind: Some(v1::PairingJoinerKind::Device as i32),
                        ttl_secs: Some(ttl_secs),
                        ..Default::default()
                    },
                )
                .await
            }
        };
        let short = offer(pairing::MIN_PUBLISHED_TTL_SECS - 1)
            .await
            .unwrap_err();
        assert_eq!(short.code(), Code::InvalidArgument);
        let table = o.daemon.mesh().pairing();
        let expired = offer(pairing::MIN_PUBLISHED_TTL_SECS).await.unwrap_err();
        assert_eq!(expired.code(), Code::Unavailable);
        assert!(
            format!("{table:?}").contains("live_offers: 0"),
            "the expired offer is withdrawn"
        );
        drop(on);
    }

    // ------------------------------------------------------------ S4 enrollment

    #[tokio::test]
    async fn welcome_from_a_new_relay_instance_re_enrolls_before_fetching_revocations() {
        let o = origin("welcome");
        let (http, mut requests) = FakeHttp::relay(Arc::default()).notifying();
        let core = core(&o, http.clone());
        let ns = core.ns.clone();
        let mut d = drive(&core, RelayState::default(), None);
        let signers = format!("POST /v2/ns/{ns}/signers");
        let fetch = format!("GET /v2/ns/{ns}/revocations");
        d.relay.welcome("r1");
        assert_eq!(requests.recv().await.unwrap(), signers);
        assert_eq!(requests.recv().await.unwrap(), fetch);
        // A resumed welcome from the same instance re-enrolls nothing.
        d.relay.welcome("r1");
        let s = d.relay.data("sync", &[0x7f]);
        d.relay.until_ack(s).await;
        o.tick(250);
        d.relay.welcome("r2");
        assert_eq!(requests.recv().await.unwrap(), signers);
        assert_eq!(requests.recv().await.unwrap(), fetch);
        assert_eq!(
            http.routes(),
            vec![signers.clone(), fetch.clone(), signers, fetch]
        );
        let bodies = http.bodies();
        assert_ne!(
            bodies[0]["nonce_b64"], bodies[1]["nonce_b64"],
            "fresh nonce"
        );
        let first = bodies[0]["issued_at_ms"].as_u64().unwrap();
        assert_eq!(first, NOW_MS);
        assert_eq!(bodies[1]["issued_at_ms"].as_u64().unwrap(), first + 250);

        // The enrollment verifies under the host key and binds ns.
        let env_pub = core.env_pub();
        let msg = canon::coord_enroll_v2(
            &ns,
            bodies[0]["operator_pub_b64"].as_str().unwrap(),
            first,
            bodies[0]["nonce_b64"].as_str().unwrap(),
        )
        .unwrap();
        let sig: [u8; 64] = URL_SAFE_NO_PAD
            .decode(bodies[0]["sig_b64"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        VerifyingKey::from_bytes(&env_pub)
            .unwrap()
            .verify_strict(msg.as_bytes(), &Signature::from_bytes(&sig))
            .unwrap();
        assert_eq!(ns, canon::coord_namespace(&env_pub));
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    /// R6: revocation fetches ran on the session actor, so a slow server stalled every session.
    #[tokio::test]
    async fn a_hung_revocation_fetch_never_stalls_frame_processing() {
        let o = origin("hung-fetch");
        let core = Arc::new(Core::new(&o.daemon, &config(), HungHttp(None)).unwrap());
        let (mut link, mut relay) = fake_link();
        let (new_instance, _worker) = spawn_revocation_worker(&core);
        let (served, _rx) = mpsc::channel(8);
        let task = tokio::spawn(async move {
            let mut state = RelayState {
                new_instance: Some(new_instance),
                ..RelayState::default()
            };
            drive_connection(&core, &mut link, &mut state, &served)
                .await
                .1
        });
        relay.welcome("r1");
        let seq = relay.data("junk", &[0x7f]);
        assert_eq!(relay.until_ack(seq).await, vec![Sent::Ack(seq)]);
        drop(relay.events);
        task.await.unwrap().unwrap();
    }

    /// Every coordination request hangs, like a server that accepted the socket and went silent.
    struct HungHttp(Option<mpsc::UnboundedSender<()>>);

    impl CoordHttp for HungHttp {
        async fn send(&self, _: HttpRequest) -> Result<HttpReply, DaemonError> {
            if let Some(requested) = &self.0 {
                let _ = requested.send(());
            }
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn forbidden_fetch_re_enrolls_once_and_retries() {
        let o = origin("403");
        let mut gets = 0;
        let http = FakeHttp::new(move |request| match request.method {
            http::Method::GET => {
                gets += 1;
                if gets == 1 {
                    reply(403, serde_json::json!({ "error": "signer_not_enrolled" }))
                } else {
                    reply(200, serde_json::json!({ "revocations": [] }))
                }
            }
            _ => reply(201, serde_json::json!({ "enrolled": true })),
        });
        let core = core(&o, http.clone());
        core.fetch_revocations(0).await.unwrap();
        let routes = http.routes();
        assert_eq!(routes.len(), 3);
        assert!(
            routes[0].starts_with("GET")
                && routes[1].starts_with("POST")
                && routes[2].starts_with("GET")
        );

        let always = FakeHttp::new(|request| match request.method {
            http::Method::GET => reply(403, serde_json::json!({ "error": "signer_not_enrolled" })),
            _ => reply(201, serde_json::json!({ "enrolled": true })),
        });
        o.tick(1_000);
        let core2 = Arc::new(Core::new(&o.daemon, &config(), always.clone()).unwrap());
        assert!(core2.fetch_revocations(0).await.is_err());
        assert_eq!(
            always.routes().len(),
            3,
            "exactly one re-enroll and one retry"
        );
    }

    #[tokio::test]
    async fn stale_enrollment_re_signs_once_with_last_plus_one_and_never_loops() {
        let o = Arc::new(origin("stale"));
        let clock = o.clone();
        let http = FakeHttp::new(move |_| {
            clock.tick(7);
            reply(409, serde_json::json!({ "error": "stale_enrollment" }))
        });
        let core = core(&o, http.clone());
        assert!(core.enroll_signers().await.is_err());
        let issued: Vec<u64> = http
            .bodies()
            .iter()
            .map(|b| b["issued_at_ms"].as_u64().unwrap())
            .collect();
        assert_eq!(
            issued,
            vec![NOW_MS, NOW_MS + 7],
            "re-signed once at the current now"
        );
        assert!(
            core.operator_pin().await.unwrap().is_none(),
            "no pin without success"
        );

        // The last signed value is persisted: after a restart, a clock that has not moved past it
        // never signs ahead of itself; it fails retryably, and succeeds once the clock passes.
        let ok = FakeHttp::relay(Arc::default());
        let core = self::core(&o, ok.clone());
        o.clock
            .set(Utc.timestamp_millis_opt((NOW_MS - 5_000) as i64).unwrap());
        assert!(core.enroll_signers().await.is_err());
        assert!(ok.log.lock().is_empty(), "nothing signed in the future");
        o.clock
            .set(Utc.timestamp_millis_opt((NOW_MS + 20) as i64).unwrap());
        assert!(core.enroll_signers().await.unwrap());
        assert_eq!(
            ok.bodies()[0]["issued_at_ms"].as_u64().unwrap(),
            NOW_MS + 20
        );
        assert_eq!(
            core.operator_pin().await.unwrap(),
            Some((operator().verifying_key().to_bytes(), NOW_MS + 20))
        );

        // A different operator never silently re-pins.
        let other = CoordConfig {
            operator_pub: Some([9; 32]),
            ..config()
        };
        let core = Arc::new(Core::new(&o.daemon, &other, FakeHttp::relay(Arc::default())).unwrap());
        assert!(core.enroll_signers().await.is_err());
    }

    /// Hands out scripted links and records the cursor each connect was given.
    struct ScriptedConnector {
        links: Mutex<Vec<FakeLink>>,
        cursors: mpsc::UnboundedSender<DeliveryCursor>,
    }

    impl TunnelConnector for ScriptedConnector {
        type Link = FakeLink;

        fn connect(
            &self,
            cursor: DeliveryCursor,
        ) -> impl Future<Output = Result<FakeLink, TunnelError>> + Send {
            let _ = self.cursors.send(cursor);
            let link = self.links.lock().pop();
            async move {
                match link {
                    Some(link) => Ok(link),
                    None => std::future::pending().await,
                }
            }
        }
    }

    #[tokio::test]
    async fn delivery_cursor_survives_a_restart_so_acked_frames_are_not_redelivered() {
        let o = origin("cursor");
        let (link, mut relay) = fake_link();
        let (cursors, mut connected) = mpsc::unbounded_channel();
        let connector = ScriptedConnector {
            links: Mutex::new(vec![link]),
            cursors,
        };
        let (served, _rx) = mpsc::channel(8);
        let first = tokio::spawn(run(
            core(&o, FakeHttp::relay(Arc::default())),
            connector,
            served,
            None,
        ));
        relay.welcome("r1");
        for _ in 0..3 {
            let seq = relay.data("s", &[0x7f]);
            relay.until_ack(seq).await;
        }
        let initial = connected.recv().await.expect("first connect");
        assert_eq!(initial, DeliveryCursor::default(), "nothing persisted yet");
        relay.events.send(TunnelEvent::Closed).unwrap();
        // The reconnect only starts after the closing connection persisted its cursor.
        let reconnect = connected.recv().await.expect("reconnect after close");
        first.abort();
        assert_eq!(reconnect.acked(), Some(2), "frames 0..=2 acked");

        // Restart: a fresh core reads the persisted cursor, so TunnelClient resumes at acked=3 and
        // re-acks (never surfaces) any frame with seq <= 3.
        let (cursors, mut restarted) = mpsc::unbounded_channel();
        let connector = ScriptedConnector {
            links: Mutex::new(Vec::new()),
            cursors,
        };
        let (served, _rx) = mpsc::channel(8);
        let second = tokio::spawn(run(
            core(&o, FakeHttp::relay(Arc::default())),
            connector,
            served,
            None,
        ));
        let resumed = restarted.recv().await.expect("connect after restart");
        second.abort();
        assert_eq!(
            resumed,
            DeliveryCursor::restore("r1".into(), ORIGIN_NODE.into(), Some(2))
        );
    }

    #[tokio::test]
    async fn stale_enrollment_400_or_409_is_retried_once_and_then_succeeds() {
        for status in [400u16, 409] {
            let o = Arc::new(origin("stale-once"));
            let clock = o.clone();
            let mut posts = 0;
            let http = FakeHttp::new(move |_| {
                posts += 1;
                clock.tick(3);
                if posts == 1 {
                    reply(status, serde_json::json!({ "error": "stale_enrollment" }))
                } else {
                    reply(201, serde_json::json!({ "enrolled": true }))
                }
            });
            let core = core(&o, http.clone());
            assert!(
                core.enroll_signers().await.unwrap(),
                "status {status} is not fatal"
            );
            let issued: Vec<u64> = http
                .bodies()
                .iter()
                .map(|b| b["issued_at_ms"].as_u64().unwrap())
                .collect();
            assert_eq!(issued, vec![NOW_MS, NOW_MS + 3]);
            assert_eq!(
                core.operator_pin().await.unwrap(),
                Some((operator().verifying_key().to_bytes(), NOW_MS + 3))
            );
        }
    }

    // ------------------------------------------------------------ S4 revocations

    fn envelope(
        signer: &SigningKey,
        ns: &str,
        env_id: &str,
        device_id: &str,
        issued_at_ms: u64,
        nonce: &str,
    ) -> RevocationEnvelope {
        let msg = canon::coord_revocation_v2(ns, env_id, device_id, issued_at_ms, nonce).unwrap();
        RevocationEnvelope {
            environment_id: env_id.into(),
            device_id: device_id.into(),
            operator_pub_b64: b64(&signer.verifying_key().to_bytes()),
            issued_at_ms,
            nonce_b64: nonce.into(),
            signature_b64: b64(&signer.sign(msg.as_bytes()).to_bytes()),
        }
    }

    async fn seen_rows(o: &Origin) -> i64 {
        o.daemon
            .host(|tx| {
                Ok(tx
                    .sql
                    .query_row("SELECT count(*) FROM coord_revocations_seen", [], |r| {
                        r.get(0)
                    })
                    .unwrap())
            })
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn verified_revocation_is_recorded_and_applied_in_one_transaction() {
        let o = origin("revoke");
        let device = admit_device(&o).await;
        let list = Arc::new(Mutex::new(Vec::new()));
        let core = core(&o, FakeHttp::relay(list.clone()));
        assert!(core.enroll_signers().await.unwrap());
        list.lock().push(envelope(
            &operator(),
            &core.ns,
            ENV,
            "phone",
            NOW_MS + 10,
            "n-1",
        ));

        let report = core.fetch_revocations(0).await.unwrap();
        assert_eq!((report.applied, report.rejected), (1, 0));
        assert_eq!(seen_rows(&o).await, 1);
        let grant = o.daemon.mesh().device_by_static(&device.public).unwrap();
        assert!(grant.revoked, "RevokeDevice applied to the live registry");

        let again = core.fetch_revocations(0).await.unwrap();
        assert_eq!((again.applied, again.duplicates), (0, 1));
        assert_eq!(seen_rows(&o).await, 1);
    }

    #[tokio::test]
    async fn forged_foreign_and_stale_revocations_are_rejected() {
        let o = origin("forged");
        let device = admit_device(&o).await;
        let list = Arc::new(Mutex::new(Vec::new()));
        let core = core(&o, FakeHttp::relay(list.clone()));
        assert!(core.enroll_signers().await.unwrap());
        let foreign_ns = canon::coord_namespace(&[7; 32]);
        let mallory = SigningKey::from_bytes(&[13; 32]);
        let mut forged_sig = envelope(&operator(), &core.ns, ENV, "phone", NOW_MS + 10, "n-4");
        forged_sig.device_id = "someone-else".into();
        *list.lock() = vec![
            envelope(&mallory, &core.ns, ENV, "phone", NOW_MS + 10, "n-1"),
            envelope(&operator(), &foreign_ns, ENV, "phone", NOW_MS + 10, "n-2"),
            envelope(
                &operator(),
                &core.ns,
                "env-other",
                "phone",
                NOW_MS + 10,
                "n-3",
            ),
            forged_sig,
            envelope(&operator(), &core.ns, ENV, "phone", NOW_MS, "n-5"),
        ];
        let report = core.fetch_revocations(0).await.unwrap();
        assert_eq!((report.applied, report.rejected), (0, 5));
        assert_eq!(seen_rows(&o).await, 0);
        assert!(
            !o.daemon
                .mesh()
                .device_by_static(&device.public)
                .unwrap()
                .revoked
        );
    }

    /// Serves the namespace's list honoring `since_ms`, as the relay does.
    fn filtering_relay(revocations: Arc<Mutex<Vec<RevocationEnvelope>>>) -> FakeHttp {
        FakeHttp::new(move |request| match request.method {
            http::Method::GET => {
                let since = request
                    .path_and_query
                    .split_once("since_ms=")
                    .and_then(|(_, since)| since.parse::<u64>().ok())
                    .unwrap_or(0);
                let list: Vec<_> = revocations
                    .lock()
                    .iter()
                    .filter(|e| e.issued_at_ms >= since)
                    .cloned()
                    .collect();
                reply(200, serde_json::json!({ "revocations": list }))
            }
            _ => reply(201, serde_json::json!({ "enrolled": true })),
        })
    }

    /// R6: polls asked for `since_ms = newest - 60s`, so a revocation dated further back that
    /// reached the relay later was never fetched.
    #[tokio::test]
    async fn a_revocation_dated_far_behind_the_newest_is_still_applied_and_a_refetch_is_a_no_op() {
        let o = origin("behind");
        let phone = admit_device(&o).await;
        let tablet = admit_device_as(&o, "tablet", false).await;
        let list = Arc::new(Mutex::new(Vec::new()));
        let core = core(&o, filtering_relay(list.clone()));
        assert!(core.enroll_signers().await.unwrap());
        let revoked = |device: &noise::StaticKeypair| {
            o.daemon
                .mesh()
                .device_by_static(&device.public)
                .unwrap()
                .revoked
        };

        list.lock().push(envelope(
            &operator(),
            &core.ns,
            ENV,
            "tablet",
            NOW_MS + 120_000,
            "newest",
        ));
        core.poll_revocations().await;
        assert!(revoked(&tablet));

        list.lock().push(envelope(
            &operator(),
            &core.ns,
            ENV,
            "phone",
            NOW_MS + 10,
            "late",
        ));
        core.poll_revocations().await;
        assert!(revoked(&phone), "110 s behind the newest, still applied");
        assert_eq!(seen_rows(&o).await, 2);
        core.poll_revocations().await;
        assert_eq!(seen_rows(&o).await, 2, "a refetch changes nothing");
    }

    #[tokio::test]
    async fn a_post_welcome_revocation_is_fetched_on_the_next_mesh_clock_tick() {
        let mesh_clock = Arc::new(crate::mesh::clock::FakeBootClock::new(NOW_MS as i64));
        let o = origin_with("tick", {
            let mesh_clock = mesh_clock.clone();
            move |config| config.with_mesh_clock(mesh_clock)
        });
        let device = admit_device(&o).await;
        let list = Arc::new(Mutex::new(Vec::new()));
        let (http, mut requests) = FakeHttp::relay(list.clone()).notifying();
        let core = core(&o, http);
        let d = drive(&core, RelayState::default(), None);
        d.relay.welcome("r1");
        assert!(requests.recv().await.unwrap().starts_with("POST"));
        assert!(requests.recv().await.unwrap().starts_with("GET"));
        let mut authz = o.daemon.mesh().subscribe_authz("phone");
        assert!(
            !o.daemon
                .mesh()
                .device_by_static(&device.public)
                .unwrap()
                .revoked
        );

        list.lock().push(envelope(
            &operator(),
            &core.ns,
            ENV,
            "phone",
            NOW_MS + 10,
            "late",
        ));
        mesh_clock.advance(REVOCATION_POLL);
        assert!(requests.recv().await.unwrap().starts_with("GET"));
        authz.changed().await.unwrap();
        assert!(
            o.daemon
                .mesh()
                .device_by_static(&device.public)
                .unwrap()
                .revoked
        );
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_reconnect_backoff_stops_the_tunnel_instead_of_spinning() {
        let o = origin_with("failing-backoff", |config| {
            config.with_mesh_clock(Arc::new(FailingClock))
        });
        struct FailingOnceConnector(Arc<std::sync::atomic::AtomicUsize>);
        impl TunnelConnector for FailingOnceConnector {
            type Link = FakeLink;

            fn connect(
                &self,
                _: DeliveryCursor,
            ) -> impl Future<Output = Result<FakeLink, TunnelError>> + Send {
                let attempt = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    assert_eq!(attempt, 0, "reconnected without backoff");
                    Err(TunnelError::Closed)
                }
            }
        }
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let (served, _served_rx) = mpsc::channel(8);
        let task = tokio::spawn(run(
            core,
            FailingOnceConnector(attempts.clone()),
            served,
            None,
        ));
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("run must stop when its backoff timer fails")
            .unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failed_revocation_timer_serves_new_instance_notifications() {
        let o = origin_with("failing-poll-timer", |config| {
            config.with_mesh_clock(Arc::new(FailingClock))
        });
        let gets = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = gets.clone();
        let (notify, mut notified) = mpsc::unbounded_channel();
        let http = FakeHttp::new(move |request| match request.method {
            http::Method::GET => {
                let n = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert!(n < 2, "revocation polling ran without its timer");
                let _ = notify.send(());
                reply(200, serde_json::json!({ "revocations": [] }))
            }
            _ => reply(201, serde_json::json!({ "enrolled": true })),
        });
        let core = core(&o, http);
        let (new_instance, _worker) = spawn_revocation_worker(&core);
        tokio::task::yield_now().await;
        assert_eq!(
            gets.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no hot-loop polling after the timer fails"
        );
        new_instance.send(()).unwrap();
        notified
            .recv()
            .await
            .expect("new relay instance triggers a revocation fetch");
        assert_eq!(gets.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// R6: `create_offer` returned before its rendezvous blob was published, so a joiner scanning
    /// the QR at once found nothing, and a failed publish still handed out a dead QR.
    #[tokio::test]
    async fn create_offer_returns_only_once_its_rendezvous_is_published_and_a_failed_one_mints_nothing()
     {
        let o = origin("publish-await");
        let http = FakeHttp::relay(Arc::default());
        let (connects, _connected) = mpsc::unbounded_channel();
        let on = start_with(
            &o.daemon,
            &config(),
            CountingConnector(connects),
            http.clone(),
        )
        .unwrap()
        .expect("on");
        mint(&o).await;
        assert!(
            http.routes().contains(&"POST /v1/rendezvous".to_owned()),
            "published before create_offer returned"
        );
        drop(on);

        let table = o.daemon.mesh().pairing();
        let live = format!("{table:?}");
        let failing = FakeHttp::new(|request| match request.path_and_query.as_str() {
            "/v1/rendezvous" => reply(503, serde_json::json!({ "error": "capacity" })),
            _ => reply(201, serde_json::json!({})),
        });
        let (connects, _connected) = mpsc::unbounded_channel();
        let on = start_with(&o.daemon, &config(), CountingConnector(connects), failing)
            .unwrap()
            .expect("on");
        let refused = pairing::create_offer(
            &o.daemon,
            &crate::daemon::Actor::owner(),
            &crate::mesh::ConnCtx::from_peer_transport(crate::daemon::PeerTransport::UnixSocket),
            v1::CreatePairingOfferRequest {
                joiner_kind: Some(v1::PairingJoinerKind::Device as i32),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code(), Code::Unavailable);
        assert_eq!(
            format!("{table:?}"),
            live,
            "the unpublished offer is withdrawn"
        );
        drop(on);
    }

    #[tokio::test]
    async fn a_rendezvous_publish_that_never_answers_times_out_on_the_mesh_clock() {
        let mesh_clock = Arc::new(crate::mesh::clock::FakeBootClock::new(NOW_MS as i64));
        let o = origin_with("publish-hang", {
            let mesh_clock = mesh_clock.clone();
            move |config| config.with_mesh_clock(mesh_clock)
        });
        let (connects, mut connected) = mpsc::unbounded_channel();
        let (requested, mut requests) = mpsc::unbounded_channel();
        let on = start_with(
            &o.daemon,
            &config(),
            CountingConnector(connects),
            HungHttp(Some(requested)),
        )
        .unwrap()
        .expect("on");
        connected.recv().await.unwrap();
        let daemon = o.daemon.clone();
        let minting = tokio::spawn(async move {
            pairing::create_offer(
                &daemon,
                &crate::daemon::Actor::owner(),
                &crate::mesh::ConnCtx::from_peer_transport(
                    crate::daemon::PeerTransport::UnixSocket,
                ),
                v1::CreatePairingOfferRequest {
                    joiner_kind: Some(v1::PairingJoinerKind::Device as i32),
                    ..Default::default()
                },
            )
            .await
        });
        let table = o.daemon.mesh().pairing();
        // The publish deadline is armed before the publisher can run, so this advance reaches it.
        requests.recv().await.unwrap();
        mesh_clock.advance(pairing::RENDEZVOUS_PUBLISH_TIMEOUT);
        let refused = minting.await.unwrap().unwrap_err();
        assert_eq!(refused.code(), Code::Unavailable);
        assert!(format!("{table:?}").contains("live_offers: 0"));
        drop(on);
    }

    // ------------------------------------------------------------ push / rendezvous

    #[tokio::test]
    async fn generic_privacy_hides_the_wake_kind_and_push_mutations_are_signed() {
        let o = origin("wake");
        let http = FakeHttp::relay(Arc::default());
        let generic = CoordConfig {
            wake_privacy: WakePrivacy::Generic,
            ..config()
        };
        let core = Arc::new(Core::new(&o.daemon, &generic, http.clone()).unwrap());
        core.set_push_registration(PushPlatform::Test, "tok", true)
            .await
            .unwrap();
        core.wake(WakeKind::CiFailed).await.unwrap();
        let log = http.log.lock().clone();
        assert_eq!(log[0].method, http::Method::PUT);
        let reg: serde_json::Value = serde_json::from_slice(log[0].json.as_ref().unwrap()).unwrap();
        let msg = format!(
            "akort-push-v2\nregister\n{ENV}\ntest\ntok\ngeneric\n{}",
            reg["issued_at_ms"]
        );
        let sig: [u8; 64] = URL_SAFE_NO_PAD
            .decode(reg["sig_b64"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        VerifyingKey::from_bytes(&core.env_pub())
            .unwrap()
            .verify_strict(msg.as_bytes(), &Signature::from_bytes(&sig))
            .unwrap();
        let wake: serde_json::Value =
            serde_json::from_slice(log[1].json.as_ref().unwrap()).unwrap();
        assert_eq!(wake["wake_kind"], "generic");
        assert_eq!(
            wake.as_object().unwrap().len(),
            3,
            "no fields beyond the contract"
        );
        assert_eq!(log[1].headers[0].0, "x-akort-sig");
    }

    #[test]
    fn typed_and_qr_joiners_open_the_same_rendezvous_blob() {
        let typed = pake::TypedCode {
            locator: "ABCDEFGH".into(),
            secret: Zeroizing::new(vec![1; pake::TYPED_SECRET_LEN]),
        };
        let code = pake::format_typed_code(&typed).unwrap();
        let offer = v1::RendezvousOffer {
            version: 1,
            origin_node_pub: vec![3; 32],
            origin_env_id: ENV.into(),
            offer_id: "offer-1".into(),
            expires_at_ms: NOW_MS,
        };
        let (handle, blob) = seal_rendezvous_offer(&offer, &typed.locator).unwrap();

        let typed_locator = pake::parse_typed_code(&code).unwrap().locator;
        let qr = v1::PairingQr {
            locator: Some(typed.locator.clone()),
            secret: vec![9; 32],
            ..Default::default()
        };
        let qr_locator = qr.locator.clone().unwrap();
        for locator in [typed_locator, qr_locator] {
            assert_eq!(canon::rendezvous_handle(&locator), handle);
            let opened =
                pake::open_rendezvous(RendezvousSecret::Typed(&locator), &handle, &blob).unwrap();
            assert_eq!(
                v1::RendezvousOffer::decode(opened.as_slice()).unwrap(),
                offer
            );
        }
    }

    #[test]
    fn tunnel_url_requires_https_and_maps_to_wss() {
        assert_eq!(
            tunnel_url("https://coord.example:8443/").unwrap(),
            "wss://coord.example:8443/v1/tunnel"
        );
        assert!(tunnel_url("http://coord.example").is_err());
    }

    #[tokio::test]
    async fn mode_2_publishes_each_new_offer_as_one_locator_sealed_rendezvous_blob() {
        let o = origin("publish");
        let (connects, _connected) = mpsc::unbounded_channel();
        let (http, mut requests) = FakeHttp::relay(Arc::default()).notifying();
        let on = start_with(
            &o.daemon,
            &config(),
            CountingConnector(connects),
            http.clone(),
        )
        .unwrap()
        .expect("on");
        let minted = pairing::create_offer(
            &o.daemon,
            &crate::daemon::Actor::owner(),
            &crate::mesh::ConnCtx::from_peer_transport(crate::daemon::PeerTransport::UnixSocket),
            v1::CreatePairingOfferRequest {
                joiner_kind: Some(v1::PairingJoinerKind::Device as i32),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(requests.recv().await.unwrap(), "POST /v1/rendezvous");
        let body = http.bodies().pop().unwrap();
        let offer = minted.offer.unwrap();
        let handle = body["handle"].as_str().unwrap();
        assert_eq!(handle, canon::rendezvous_handle(&offer.locator));
        let blob = URL_SAFE_NO_PAD
            .decode(body["ciphertext_b64"].as_str().unwrap())
            .unwrap();
        let opened =
            pake::open_rendezvous(RendezvousSecret::Typed(&offer.locator), handle, &blob).unwrap();
        let rdv = v1::RendezvousOffer::decode(opened.as_slice()).unwrap();
        assert_eq!(
            (rdv.version, rdv.offer_id.as_str()),
            (1, offer.offer_id.as_str())
        );
        drop(on);
        qr_coordination_url(&o.daemon).await;
        assert!(
            requests.try_recv().is_err(),
            "off: offers are no longer published"
        );
    }

    #[tokio::test]
    async fn the_persisted_cursor_never_moves_backwards_within_one_relay_queue() {
        let o = origin("cursor-mono");
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let at =
            |relay: &str, acked| DeliveryCursor::restore(relay.into(), ORIGIN_NODE.into(), acked);
        core.persist_cursor(&at("r1", Some(5))).await;
        core.persist_cursor(&at("r1", Some(3))).await;
        assert_eq!(
            core.load_cursor::<DeliveryCursor>().await,
            Some(at("r1", Some(5)))
        );
        core.persist_cursor(&at("r2", None)).await;
        assert_eq!(
            core.load_cursor::<DeliveryCursor>().await,
            Some(at("r2", None))
        );
    }

    // ------------------------------------------------------------ G3: daemon→daemon initiator

    use super::test_support::Hub;

    const COORD: &str = "https://coord.example";

    fn peer_pin_of(env_id: &str, daemon: &AkortDaemon) -> crate::mesh::PeerPin {
        let keys = daemon.mesh().host_keys().unwrap();
        crate::mesh::PeerPin {
            env_id: env_id.into(),
            ed25519_pub: keys.ed25519.verifying_key().to_bytes(),
            noise_x25519_pub: keys.noise.public,
            sealing_x25519_pub: keys.sealing_pub(),
            revoked: false,
        }
    }

    struct Linked {
        a: Origin,
        b: Origin,
        b_served: mpsc::Receiver<Result<MeshIo, std::io::Error>>,
        hub: Arc<Hub>,
        _tasks: Vec<AbortOnDrop>,
        _dialer: Arc<RelayDialer>,
    }

    const FAST_KEEPALIVE: transport::MeshKeepalive = transport::MeshKeepalive {
        interval: Duration::from_millis(50),
        timeout: Duration::from_millis(100),
    };

    /// Two daemons pinned to each other, A with a Mode 2 route to B; both welcomed on one relay.
    async fn linked_over_relay() -> Linked {
        let a = origin_with("d2d-a", |c| c.with_environment("env-a", "env-a"));
        let b = origin_with("d2d-b", |c| c.with_environment("env-b", "env-b"));
        let (pin_b, pin_a) = (
            peer_pin_of("env-b", &b.daemon),
            peer_pin_of("env-a", &a.daemon),
        );
        a.daemon
            .host(move |tx| {
                crate::mesh::pin_peer(tx, &pin_b, 0)?;
                let r#ref = Some(tx.make_ref("routes", "route-b", 1));
                tx.put(v1::ConnectionRoute {
                    r#ref,
                    environment_id: "env-b".into(),
                    kind: Some(v1::ConnectionRouteKind::SelfHostedRelay as i32),
                    coordination_url: Some(COORD.into()),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        b.daemon
            .host(move |tx| crate::mesh::pin_peer(tx, &pin_a, 0))
            .await
            .unwrap()
            .unwrap();

        let hub = Arc::new(Hub::default());
        let (mut link_a, mut link_b) = (hub.link(&a.daemon), hub.link(&b.daemon));
        let (http_a, mut welcomed_a) = FakeHttp::relay(Arc::default()).notifying();
        let (http_b, mut welcomed_b) = FakeHttp::relay(Arc::default()).notifying();
        let (core_a, core_b) = (core(&a, http_a), core(&b, http_b));
        let (dial_tx, dial_rx) = mpsc::channel(4);
        let (served_a, _) = mpsc::channel(4);
        let (served_b, b_served) = mpsc::channel(4);
        let (new_a, worker_a) = spawn_revocation_worker(&core_a);
        let (new_b, worker_b) = spawn_revocation_worker(&core_b);
        let task_a = tokio::spawn(async move {
            let mut relay = RelayState {
                dials: Some(dial_rx),
                new_instance: Some(new_a),
                ..RelayState::default()
            };
            let _ = drive_connection(&core_a, &mut link_a, &mut relay, &served_a).await;
        });
        let task_b = tokio::spawn(async move {
            let mut relay = RelayState {
                new_instance: Some(new_b),
                ..RelayState::default()
            };
            let _ = drive_connection(&core_b, &mut link_b, &mut relay, &served_b).await;
        });
        // A welcome enrolls first, so an enrollment POST means that link is welcomed.
        assert!(welcomed_a.recv().await.unwrap().starts_with("POST"));
        assert!(welcomed_b.recv().await.unwrap().starts_with("POST"));
        let dialer = Arc::new(RelayDialer {
            daemon: a.daemon.core().clone(),
            tunnel_url: tunnel_url(COORD).unwrap(),
            keys: a.daemon.mesh().host_keys().unwrap(),
            commands: dial_tx,
            keepalive: FAST_KEEPALIVE,
        });
        a.daemon
            .mesh()
            .set_coord_dialer(Some(Arc::downgrade(&dialer)));
        Linked {
            a,
            b,
            b_served,
            hub,
            _tasks: vec![AbortOnDrop(task_a), AbortOnDrop(task_b), worker_a, worker_b],
            _dialer: dialer,
        }
    }

    /// Serves B's next accepted session with h2 whose handler never answers; abort to close it.
    async fn serve_pending(l: &mut Linked) -> (crate::mesh::ConnCtx, JoinHandle<()>) {
        let io = l.b_served.recv().await.unwrap().unwrap();
        let ctx = io.ctx().clone();
        let serving = tokio::spawn(async move {
            let never = hyper::service::service_fn(|_request| {
                std::future::pending::<Result<http::Response<Full<Bytes>>, std::convert::Infallible>>(
                )
            });
            let _ = hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
                .serve_connection(hyper_util::rt::TokioIo::new(io), never)
                .await;
        });
        (ctx, serving)
    }

    fn dial_in_background(
        daemon: &Arc<AkortDaemon>,
        peer: &'static str,
    ) -> JoinHandle<Result<(tonic::transport::Channel, crate::mesh::ConnCtx), Status>> {
        let daemon = daemon.clone();
        tokio::spawn(async move { dial_peer_via_relay(&daemon, peer).await })
    }

    #[tokio::test]
    async fn a_daemon_dials_a_pinned_peer_through_the_relay_and_each_admits_the_other() {
        let mut l = linked_over_relay().await;
        let dial = dial_in_background(&l.a.daemon, "env-b");
        let (accepted, _serving) = serve_pending(&mut l).await;
        let (_channel, ctx) = dial.await.unwrap().unwrap();
        assert_eq!(ctx.transport, Transport::CoordNoise);
        let b_keys = l.b.daemon.mesh().host_keys().unwrap();
        assert_eq!(
            ctx.mesh_peer,
            Some(crate::mesh::MeshPeer {
                env_id: "env-b".into(),
                noise_static: b_keys.noise.public,
            })
        );
        let a_keys = l.a.daemon.mesh().host_keys().unwrap();
        assert_eq!(
            accepted.mesh_peer,
            Some(crate::mesh::MeshPeer {
                env_id: "env-a".into(),
                noise_static: a_keys.noise.public,
            }),
            "B admits A as a pinned peer"
        );
        assert_eq!(
            accepted.binding, ctx.binding,
            "both sides share the IK binding"
        );
    }

    #[tokio::test]
    async fn a_revoked_or_routeless_peer_is_refused_and_mode_2_off_is_unavailable() {
        let l = linked_over_relay().await;
        l.a.daemon
            .host(|tx| crate::mesh::revoke_peer_pin(tx, "env-b"))
            .await
            .unwrap()
            .unwrap();
        let revoked = dial_peer_via_relay(&l.a.daemon, "env-b").await.unwrap_err();
        assert_eq!(revoked.code(), Code::PermissionDenied);

        let routeless_pin = crate::mesh::PeerPin {
            env_id: "env-c".into(),
            ed25519_pub: [1; 32],
            noise_x25519_pub: [2; 32],
            sealing_x25519_pub: [3; 32],
            revoked: false,
        };
        l.a.daemon
            .host(move |tx| crate::mesh::pin_peer(tx, &routeless_pin, 0))
            .await
            .unwrap()
            .unwrap();
        let routeless = dial_peer_via_relay(&l.a.daemon, "env-c").await.unwrap_err();
        assert_eq!(routeless.code(), Code::Unavailable);

        l.a.daemon.mesh().set_coord_dialer(None);
        let off = dial_peer_via_relay(&l.a.daemon, "env-b").await.unwrap_err();
        assert_eq!(off.code(), Code::Unavailable);
    }

    #[tokio::test]
    async fn relay_pair_carries_a_unary_rpc_from_a_to_b() {
        let a = origin_with("pair-a", |c| c.with_environment("env-a", "env-a"));
        let b = origin_with("pair-b", |c| c.with_environment("env-b", "env-b"));
        let (pin_b, pin_a) = (
            peer_pin_of("env-b", &b.daemon),
            peer_pin_of("env-a", &a.daemon),
        );
        a.daemon
            .host(move |tx| crate::mesh::pin_peer(tx, &pin_b, 0))
            .await
            .unwrap()
            .unwrap();
        b.daemon
            .host(move |tx| crate::mesh::pin_peer(tx, &pin_a, 0))
            .await
            .unwrap()
            .unwrap();
        let pair = test_support::relay_pair(&a.daemon, &b.daemon)
            .await
            .unwrap();
        let (channel, ctx) = dial_peer_via_relay(&a.daemon, "env-b").await.unwrap();
        assert_eq!(ctx.mesh_peer.unwrap().env_id, "env-b");
        let pins =
            akort_rpc::v1::environment_service_client::EnvironmentServiceClient::new(channel)
                .get_host_pins(v1::GetHostPinsRequest {})
                .await
                .unwrap()
                .into_inner()
                .pins
                .unwrap();
        assert_eq!(pins.env_id, "env-b");
        let (_, back) = dial_peer_via_relay(&b.daemon, "env-a").await.unwrap();
        assert_eq!(back.mesh_peer.unwrap().env_id, "env-a");
        drop(pair);
        let off = dial_peer_via_relay(&a.daemon, "env-b").await.unwrap_err();
        assert_eq!(
            off.code(),
            Code::Unavailable,
            "dropping the pair stops Mode 2"
        );
    }

    #[tokio::test]
    async fn a_flipped_ik_byte_closes_the_joiner_at_once_not_at_a_deadline() {
        let o = origin("flip");
        let device = admit_device(&o).await;
        let origin_noise = o.daemon.mesh().host_keys().unwrap().noise.public;
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let mut d = drive(&core, RelayState::default(), None);
        d.relay.welcome("r1");
        let (client_io, mut wire) = tokio::io::duplex(1 << 20);
        let started = std::time::Instant::now();
        let initiator = tokio::spawn(async move {
            noise::initiate(client_io, &device, &origin_noise)
                .await
                .map(|_| ())
        });
        let mut msg1 = vec![0u8; 98];
        wire.read_exact(&mut msg1).await.unwrap();
        msg1[50] ^= 0x01;
        d.relay.data("flip", &msg1);
        let close = loop {
            match d.relay.sent.recv().await.unwrap() {
                close @ Sent::Close { .. } => break close,
                Sent::Data { .. } => panic!("no msg2 for a corrupted msg1"),
                Sent::Ack(_) | Sent::Rejected { .. } => {}
            }
        };
        assert_eq!(
            close,
            Sent::Close {
                session_id: "flip".into(),
                reason: vec![CloseReason::Invalid as u8],
            }
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the close is sent at once, not at a deadline"
        );
        // The joiner's tunnel client tears the session down on the signal; its IK fails.
        drop(wire);
        assert!(initiator.await.unwrap().is_err());
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    #[tokio::test]
    async fn a_revoked_initiator_and_a_peer_closing_mid_request_fail_the_other_side_at_once() {
        let mut l = linked_over_relay().await;
        // B closes mid-request: A's in-flight call fails as soon as the close signal lands.
        let dial = dial_in_background(&l.a.daemon, "env-b");
        let (_, serving) = serve_pending(&mut l).await;
        let (channel, _) = dial.await.unwrap().unwrap();
        let call = tokio::spawn(async move {
            akort_rpc::v1::environment_service_client::EnvironmentServiceClient::new(channel)
                .get_host_pins(v1::GetHostPinsRequest {})
                .await
        });
        let started = std::time::Instant::now();
        serving.abort();
        assert!(call.await.unwrap().is_err());
        assert!(started.elapsed() < Duration::from_secs(1));

        // B revokes A: A's next dial fails promptly instead of looking successful.
        l.b.daemon
            .host(|tx| crate::mesh::revoke_peer_pin(tx, "env-a"))
            .await
            .unwrap()
            .unwrap();
        let started = std::time::Instant::now();
        let refused = dial_peer_via_relay(&l.a.daemon, "env-b").await.unwrap_err();
        assert!(
            matches!(refused.code(), Code::Unavailable | Code::PermissionDenied),
            "{refused:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// A peer that drops a session silently (no close, no WS close) fails in-flight calls by keepalive.
    #[tokio::test]
    async fn a_silently_dropped_session_fails_the_in_flight_call_within_the_keepalive_bound() {
        let mut l = linked_over_relay().await;
        let dial = dial_in_background(&l.a.daemon, "env-b");
        let (_, serving) = serve_pending(&mut l).await;
        let (channel, _) = dial.await.unwrap().unwrap();
        let call = tokio::spawn(async move {
            akort_rpc::v1::environment_service_client::EnvironmentServiceClient::new(channel)
                .get_host_pins(v1::GetHostPinsRequest {})
                .await
        });
        l.hub
            .silent
            .store(true, std::sync::atomic::Ordering::SeqCst);
        serving.abort();
        let started = std::time::Instant::now();
        let failed = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("the keepalive fails the call")
            .unwrap();
        assert!(failed.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn an_unpinned_initiator_gets_no_msg2_only_a_revoked_close() {
        let o = origin("no-msg2");
        let stranger = noise::StaticKeypair::generate().unwrap();
        let origin_noise = o.daemon.mesh().host_keys().unwrap().noise.public;
        let core = core(&o, FakeHttp::relay(Arc::default()));
        let mut d = drive(&core, RelayState::default(), None);
        d.relay.welcome("r1");
        let (client_io, mut wire) = tokio::io::duplex(1 << 20);
        let started = std::time::Instant::now();
        let initiator =
            tokio::spawn(async move { noise::initiate(client_io, &stranger, &origin_noise).await });
        let mut msg1 = vec![0u8; 98];
        wire.read_exact(&mut msg1).await.unwrap();
        d.relay.data("stranger", &msg1);
        let close = loop {
            match d.relay.sent.recv().await.unwrap() {
                close @ Sent::Close { .. } => break close,
                Sent::Data { .. } => panic!("a refused initiator never receives msg2"),
                Sent::Ack(_) | Sent::Rejected { .. } => {}
            }
        };
        assert_eq!(
            close,
            Sent::Close {
                session_id: "stranger".into(),
                reason: vec![CloseReason::Revoked as u8],
            }
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(wire);
        assert!(initiator.await.unwrap().is_err());
        drop(d.relay.events);
        d.task.await.unwrap();
    }

    /// K3: a server-streaming response over a Mode 2 IK session must deliver its headers and
    /// first message while the stream stays open.
    #[tokio::test]
    async fn a_server_streaming_response_delivers_headers_and_its_first_message_over_mode_2() {
        use http_body_util::StreamBody;
        use tokio_stream::StreamExt as _;
        use tower::{Service, ServiceExt};

        let mut l = linked_over_relay().await;
        let dial = dial_in_background(&l.a.daemon, "env-b");
        let io = l.b_served.recv().await.unwrap().unwrap();
        let _serving = AbortOnDrop(tokio::spawn(async move {
            let streaming = hyper::service::service_fn(|_request| async {
                let frames = tokio_stream::iter([Ok::<_, std::convert::Infallible>(
                    hyper::body::Frame::data(Bytes::from_static(b"first")),
                )])
                .chain(tokio_stream::pending());
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .header("x-streaming", "1")
                        .body(StreamBody::new(frames))
                        .unwrap(),
                )
            });
            let _ = hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
                .serve_connection(hyper_util::rt::TokioIo::new(io), streaming)
                .await;
        }));
        let (mut channel, _) = dial.await.unwrap().unwrap();
        let request = http::Request::builder()
            .method("POST")
            .uri("http://akort-mesh.invalid/akort.v1.Test/Stream")
            .body(tonic::body::Body::empty())
            .unwrap();
        let response = channel.ready().await.unwrap().call(request).await.unwrap();
        assert_eq!(response.headers()["x-streaming"], "1");
        let mut body = response.into_body();
        let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(&first[..], b"first");
    }

    /// K3: relay seqs skip numbers per node, so an ack only ever names a seq delivered here.
    #[test]
    fn acks_name_only_seqs_delivered_on_this_connection_across_gaps() {
        let mut acks = Acks::default();
        for seq in [3, 7, 12] {
            acks.delivered(seq);
        }
        assert_eq!(acks.take(), Some(12), "never 11 or 13: not delivered here");
        assert_eq!(acks.take(), None);
        acks.delivered(20);
        assert_eq!(acks.take(), Some(20));
    }

    // ------------------------------------------------------------ push sync and wakeups

    /// Hands out one prepared link, then never connects again.
    struct OnceConnector(Mutex<Option<FakeLink>>);

    impl TunnelConnector for OnceConnector {
        type Link = FakeLink;

        fn connect(
            &self,
            _: DeliveryCursor,
        ) -> impl Future<Output = Result<FakeLink, TunnelError>> + Send {
            let link = self.0.lock().take();
            async move {
                match link {
                    Some(link) => Ok(link),
                    None => std::future::pending().await,
                }
            }
        }
    }

    struct PushRig {
        o: Origin,
        http: FakeHttp,
        routes: mpsc::UnboundedReceiver<String>,
        relay: Relay,
        tunnel: Option<CoordTunnel<FakeHttp>>,
    }

    impl PushRig {
        fn start(o: Origin, config: CoordConfig) -> Self {
            Self::start_with_http(o, config, FakeHttp::relay(Arc::default()))
        }

        fn start_with_http(o: Origin, config: CoordConfig, http: FakeHttp) -> Self {
            let (http, routes) = http.notifying();
            let (link, relay) = fake_link();
            let tunnel = start_with(
                &o.daemon,
                &config,
                OnceConnector(Mutex::new(Some(link))),
                http.clone(),
            )
            .unwrap()
            .expect("on");
            Self {
                o,
                http,
                routes,
                relay,
                tunnel: Some(tunnel),
            }
        }

        async fn next_route(&mut self) -> String {
            tokio::time::timeout(Duration::from_secs(10), self.routes.recv())
                .await
                .expect("a request within the bound")
                .expect("http alive")
        }

        async fn expect_routes(&mut self, expected: &[&str]) {
            for route in expected {
                assert_eq!(&self.next_route().await, route);
            }
        }

        fn calls(&self, method: http::Method, path: &str) -> Vec<serde_json::Value> {
            self.http
                .log
                .lock()
                .iter()
                .filter(|r| r.method == method && r.path_and_query == path)
                .map(|r| serde_json::from_slice(r.json.as_ref().unwrap()).unwrap())
                .collect()
        }

        fn wake_kinds(&self) -> Vec<String> {
            self.calls(http::Method::POST, "/v1/wakeups")
                .iter()
                .map(|body| body["wake_kind"].as_str().unwrap().to_owned())
                .collect()
        }

        /// Returns once the worker is done with every commit so far; assumes one wake per commit and a current_thread runtime.
        async fn commits_handled(&self) {
            let events = &self.o.daemon.store.events;
            tokio::time::timeout(Duration::from_secs(10), async {
                while !events.is_empty() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                // The worker locks this in the poll that receives a commit and holds it through the token check.
                drop(self.tunnel.as_ref().unwrap().core.synced_push.lock().await);
            })
            .await
            .expect("the worker handles the commits within the bound");
        }

        async fn next_wake_kind(&mut self) -> String {
            assert_eq!(self.next_route().await, "POST /v1/wakeups");
            self.wake_kinds().pop().unwrap()
        }
    }

    const PUSH_PATH: &str = "/v1/push/registrations";

    async fn push_token(
        daemon: &Arc<AkortDaemon>,
        device: &str,
        platform: &str,
        token: &str,
        unregister: bool,
    ) {
        let receipt = daemon
            .submit(
                &crate::daemon::Actor::owner(),
                v1::RegisterPushTokenRequest {
                    meta: Some(v1::CommandMeta {
                        client_request_id: akort_proto::new_request_id(),
                        target: Some(v1::Target {
                            environment_id: ENV.into(),
                            ..Default::default()
                        }),
                        expected_revision: 0,
                        device_id: "desktop-local".into(),
                    }),
                    device_id: device.into(),
                    platform: platform.into(),
                    token: token.into(),
                    endpoint: None,
                    topic: None,
                    unregister,
                },
            )
            .await
            .expect("push token command");
        assert_eq!(receipt.phase(), v1::ReceiptPhase::Completed);
    }

    fn agent_row(id: &str, state: v1::AgentState) -> v1::Agent {
        v1::Agent {
            r#ref: Some(v1::Ref {
                kind: v1::Agent::KIND.into(),
                id: id.into(),
                revision: 1,
                environment_id: ENV.into(),
            }),
            state: Some(state as i32),
            ..Default::default()
        }
    }

    fn request_row(id: &str, body: v1::owner_request::Body) -> v1::OwnerRequest {
        v1::OwnerRequest {
            r#ref: Some(v1::Ref {
                kind: v1::OwnerRequest::KIND.into(),
                id: id.into(),
                revision: 1,
                environment_id: ENV.into(),
            }),
            body: Some(body),
            ..Default::default()
        }
    }

    fn decision() -> v1::owner_request::Body {
        v1::owner_request::Body::Decision(Default::default())
    }

    fn failed_ci() -> v1::owner_request::Body {
        v1::owner_request::Body::FailedCi(Default::default())
    }

    /// One commit holding every row, so a single broadcast batch carries all their events.
    async fn commit(
        daemon: &Arc<AkortDaemon>,
        agents: Vec<v1::Agent>,
        requests: Vec<v1::OwnerRequest>,
    ) {
        daemon
            .host(move |tx| {
                for agent in agents {
                    tx.put(agent);
                }
                for request in requests {
                    tx.put(request);
                }
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
    }

    fn no_operator() -> CoordConfig {
        CoordConfig {
            operator_pub: None,
            ..config()
        }
    }

    #[tokio::test]
    async fn connect_syncs_persisted_push_tokens_even_without_an_operator() {
        let o = origin("push-connect");
        push_token(&o.daemon, "phone-a", "ios", "tok-ios", false).await;
        push_token(&o.daemon, "phone-b", "android", "tok-and", false).await;
        let mut rig = PushRig::start(o, no_operator());
        assert!(
            rig.http.log.lock().is_empty(),
            "nothing leaves before a welcome"
        );
        rig.relay.welcome("r1");
        rig.expect_routes(&["PUT /v1/push/registrations"; 2]).await;
        let bodies = rig.calls(http::Method::PUT, PUSH_PATH);
        assert_eq!(bodies[0]["platform"], "apns");
        assert_eq!(bodies[0]["push_token"], "tok-ios");
        assert_eq!(bodies[1]["platform"], "fcm");
        assert_eq!(bodies[1]["push_token"], "tok-and");
        assert_eq!(
            rig.http.log.lock().len(),
            2,
            "no enrollment or revocation without an operator"
        );
    }

    #[tokio::test]
    async fn live_register_rotate_and_unregister_are_mirrored_to_the_server() {
        let o = origin("push-live");
        let mut rig = PushRig::start(o, no_operator());
        push_token(&rig.o.daemon, "phone", "ios", "tok-1", false).await;
        rig.expect_routes(&["PUT /v1/push/registrations"]).await;
        rig.relay.welcome("r1");
        rig.expect_routes(&["PUT /v1/push/registrations"]).await;
        push_token(&rig.o.daemon, "phone", "ios", "tok-2", false).await;
        rig.expect_routes(&[
            "DELETE /v1/push/registrations",
            "PUT /v1/push/registrations",
        ])
        .await;
        push_token(&rig.o.daemon, "phone", "", "", true).await;
        rig.expect_routes(&["DELETE /v1/push/registrations"]).await;
        let put = rig.calls(http::Method::PUT, PUSH_PATH);
        let delete = rig.calls(http::Method::DELETE, PUSH_PATH);
        assert_eq!(put[0]["push_token"], "tok-1");
        assert_eq!(put[1]["push_token"], "tok-1", "the welcome re-registers");
        assert_eq!(delete[0]["push_token"], "tok-1");
        assert_eq!(put[2]["push_token"], "tok-2");
        assert_eq!(delete[1]["push_token"], "tok-2");
        assert_eq!(put.len() + delete.len(), 5);
    }

    #[tokio::test]
    async fn a_new_relay_instance_re_registers_every_persisted_token() {
        let o = origin("push-restart");
        push_token(&o.daemon, "phone-a", "ios", "tok-ios", false).await;
        push_token(&o.daemon, "phone-b", "android", "tok-and", false).await;
        let mut rig = PushRig::start(o, no_operator());
        rig.relay.welcome("r1");
        rig.expect_routes(&["PUT /v1/push/registrations"; 2]).await;
        rig.relay.welcome("r1");
        rig.relay.welcome("r2");
        rig.expect_routes(&["PUT /v1/push/registrations"; 2]).await;
        let put = rig.calls(http::Method::PUT, PUSH_PATH);
        assert_eq!(put.len(), 4, "the repeated r1 welcome sent nothing");
        assert_eq!(put[2]["push_token"], "tok-ios");
        assert_eq!(put[3]["push_token"], "tok-and");
    }

    #[tokio::test]
    async fn needs_you_request_and_agent_in_one_commit_send_one_signed_wakeup() {
        let o = origin("wake-dedupe");
        push_token(&o.daemon, "phone", "ios", "tok", false).await;
        commit(
            &o.daemon,
            vec![agent_row("old", v1::AgentState::NeedsYou)],
            vec![request_row("old-q", decision())],
        )
        .await;
        let mut rig = PushRig::start(o, no_operator());
        rig.relay.welcome("r1");
        rig.expect_routes(&["PUT /v1/push/registrations"]).await;
        commit(
            &rig.o.daemon,
            vec![agent_row("a1", v1::AgentState::NeedsYou)],
            vec![request_row("q1", decision())],
        )
        .await;
        assert_eq!(rig.next_wake_kind().await, "needs_you");
        commit(
            &rig.o.daemon,
            vec![agent_row("a2", v1::AgentState::Done)],
            vec![],
        )
        .await;
        assert_eq!(
            rig.next_wake_kind().await,
            "wave_done",
            "the seeded rows and the merged commit produced no extra wakeups"
        );
        let wake = &rig.calls(http::Method::POST, "/v1/wakeups")[0];
        assert_eq!(wake.as_object().unwrap().len(), 3, "zero-knowledge body");
        assert_eq!(wake["environment_id"], ENV);
        let request = rig
            .http
            .log
            .lock()
            .iter()
            .find(|r| r.path_and_query == "/v1/wakeups")
            .cloned()
            .unwrap();
        assert!(
            request
                .headers
                .iter()
                .any(|(name, _)| *name == "x-akort-sig")
        );
    }

    #[tokio::test]
    async fn terminal_agents_and_failed_ci_requests_wake_once_per_transition() {
        let o = origin("wake-kinds");
        push_token(&o.daemon, "phone", "android", "tok", false).await;
        let mut rig = PushRig::start(o, no_operator());
        rig.relay.welcome("r1");
        rig.expect_routes(&["PUT /v1/push/registrations"]).await;
        let daemon = rig.o.daemon.clone();
        commit(&daemon, vec![agent_row("a", v1::AgentState::Done)], vec![]).await;
        assert_eq!(rig.next_wake_kind().await, "wave_done");
        commit(&daemon, vec![agent_row("a", v1::AgentState::Done)], vec![]).await;
        commit(
            &daemon,
            vec![agent_row("b", v1::AgentState::Failed)],
            vec![],
        )
        .await;
        assert_eq!(
            rig.next_wake_kind().await,
            "needs_you",
            "an unchanged state is not a transition"
        );
        commit(&daemon, vec![], vec![request_row("ci", failed_ci())]).await;
        assert_eq!(rig.next_wake_kind().await, "ci_failed");
        commit(&daemon, vec![], vec![request_row("ci", failed_ci())]).await;
        commit(
            &daemon,
            vec![agent_row("c", v1::AgentState::Running)],
            vec![],
        )
        .await;
        commit(
            &daemon,
            vec![agent_row("c", v1::AgentState::NeedsYou)],
            vec![],
        )
        .await;
        assert_eq!(rig.next_wake_kind().await, "needs_you");
        assert_eq!(
            rig.wake_kinds(),
            ["wave_done", "needs_you", "ci_failed", "needs_you"]
        );
    }

    #[tokio::test]
    async fn generic_privacy_downgrades_every_automatic_wakeup() {
        let o = origin("wake-generic");
        push_token(&o.daemon, "phone", "ios", "tok", false).await;
        let config = CoordConfig {
            wake_privacy: WakePrivacy::Generic,
            ..no_operator()
        };
        let mut rig = PushRig::start(o, config);
        rig.relay.welcome("r1");
        rig.expect_routes(&["PUT /v1/push/registrations"]).await;
        let daemon = rig.o.daemon.clone();
        commit(&daemon, vec![agent_row("a", v1::AgentState::Done)], vec![]).await;
        assert_eq!(rig.next_wake_kind().await, "generic");
        commit(&daemon, vec![], vec![request_row("ci", failed_ci())]).await;
        assert_eq!(rig.next_wake_kind().await, "generic");
        commit(
            &daemon,
            vec![agent_row("b", v1::AgentState::NeedsYou)],
            vec![],
        )
        .await;
        assert_eq!(rig.next_wake_kind().await, "generic");
    }

    #[tokio::test]
    async fn without_push_tokens_no_wakeup_is_sent() {
        let o = origin("wake-no-tokens");
        let mut rig = PushRig::start(o, no_operator());
        rig.relay.welcome("r1");
        let daemon = rig.o.daemon.clone();
        commit(
            &daemon,
            vec![agent_row("a", v1::AgentState::NeedsYou)],
            vec![request_row("q", decision())],
        )
        .await;
        commit(&daemon, vec![agent_row("a", v1::AgentState::Done)], vec![]).await;
        rig.commits_handled().await;
        // Both commits were checked against an empty token table, so earlier wakes would show first.
        push_token(&daemon, "phone", "ios", "tok", false).await;
        rig.expect_routes(&["PUT /v1/push/registrations"]).await;
        assert!(rig.wake_kinds().is_empty());
    }

    #[tokio::test]
    async fn dropping_the_tunnel_clears_the_push_bridge_and_stops_wakeups() {
        let o = origin("push-teardown");
        push_token(&o.daemon, "phone", "ios", "tok", false).await;
        let mut rig = PushRig::start(o, no_operator());
        rig.relay.welcome("r1");
        rig.expect_routes(&["PUT /v1/push/registrations"]).await;
        let mesh = rig.o.daemon.mesh().clone();
        assert!(mesh.trigger_push_wake(WakeKind::WaveDone));
        assert_eq!(rig.next_wake_kind().await, "wave_done");
        assert!(mesh.notify_push_tokens_changed(true));
        rig.expect_routes(&["PUT /v1/push/registrations"]).await;
        drop(rig.tunnel.take());
        assert!(mesh.coord_push().is_none());
        assert!(!mesh.trigger_push_wake(WakeKind::NeedsYou));
        let sent = rig.http.log.lock().len();
        commit(
            &rig.o.daemon,
            vec![agent_row("a", v1::AgentState::NeedsYou)],
            vec![],
        )
        .await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert_eq!(rig.http.log.lock().len(), sent);
    }

    fn failing_delete(status: u16) -> FakeHttp {
        FakeHttp::new(move |request| match request.method {
            http::Method::DELETE => reply(status, serde_json::json!({ "error": "not_found" })),
            _ => reply(201, serde_json::json!({})),
        })
    }

    #[tokio::test]
    async fn an_unregister_the_server_answers_with_404_is_done_and_never_retried() {
        let o = origin("push-404");
        push_token(&o.daemon, "phone", "ios", "tok-1", false).await;
        let mut rig = PushRig::start_with_http(o, no_operator(), failing_delete(404));
        rig.relay.welcome("r1");
        rig.expect_routes(&["PUT /v1/push/registrations"]).await;
        push_token(&rig.o.daemon, "phone", "", "", true).await;
        rig.expect_routes(&["DELETE /v1/push/registrations"]).await;
        let core = rig.tunnel.as_ref().unwrap().core.clone();
        assert!(
            core.synced_push.lock().await.is_empty(),
            "the absent token left the synced set"
        );
        push_token(&rig.o.daemon, "phone", "android", "tok-2", false).await;
        rig.expect_routes(&["PUT /v1/push/registrations"]).await;
        assert_eq!(rig.calls(http::Method::DELETE, PUSH_PATH).len(), 1);
    }

    #[tokio::test]
    async fn a_failed_unregister_never_lets_a_wakeup_out_once_no_tokens_remain() {
        let o = origin("push-wedge");
        push_token(&o.daemon, "phone", "ios", "tok-1", false).await;
        let mut rig = PushRig::start_with_http(o, no_operator(), failing_delete(500));
        rig.relay.welcome("r1");
        rig.expect_routes(&["PUT /v1/push/registrations"]).await;
        push_token(&rig.o.daemon, "phone", "", "", true).await;
        rig.expect_routes(&["DELETE /v1/push/registrations"]).await;
        let daemon = rig.o.daemon.clone();
        commit(
            &daemon,
            vec![agent_row("a", v1::AgentState::NeedsYou)],
            vec![],
        )
        .await;
        commit(&daemon, vec![agent_row("a", v1::AgentState::Done)], vec![]).await;
        // Each wake attempt retries the stale unregister, but none sends a wakeup.
        rig.expect_routes(&["DELETE /v1/push/registrations"; 2])
            .await;
        push_token(&daemon, "phone", "android", "tok-2", false).await;
        rig.expect_routes(&[
            "DELETE /v1/push/registrations",
            "PUT /v1/push/registrations",
        ])
        .await;
        assert!(rig.wake_kinds().is_empty());
    }

    #[tokio::test]
    async fn a_revoked_devices_push_token_is_excluded_and_unregistered_on_revocation() {
        let o = origin("push-revoked");
        admit_device_as(&o, "gone", true).await;
        admit_device_as(&o, "phone", false).await;
        push_token(&o.daemon, "gone", "ios", "tok-gone", false).await;
        push_token(&o.daemon, "phone", "ios", "tok-phone", false).await;
        push_token(&o.daemon, "desktop", "android", "tok-desktop", false).await;
        let mut rig = PushRig::start(o, no_operator());
        rig.relay.welcome("r1");
        rig.expect_routes(&["PUT /v1/push/registrations"; 2]).await;
        let tokens: Vec<_> = rig
            .calls(http::Method::PUT, PUSH_PATH)
            .iter()
            .map(|body| body["push_token"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            tokens,
            ["tok-desktop", "tok-phone"],
            "the revoked device is skipped"
        );
        rig.o
            .daemon
            .host(|tx| crate::mesh::revoke_device_key(tx, "phone"))
            .await
            .unwrap()
            .unwrap();
        rig.expect_routes(&["DELETE /v1/push/registrations"]).await;
        assert_eq!(
            rig.calls(http::Method::DELETE, PUSH_PATH)[0]["push_token"],
            "tok-phone"
        );
        let remaining: i64 = rig
            .o
            .daemon
            .query_ledger(|sql| {
                Ok(sql.query_row(
                    "SELECT count(*) FROM push_tokens WHERE device_id = 'phone'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(
            remaining, 0,
            "revocation deletes the row in its transaction"
        );
    }

    #[tokio::test]
    async fn a_lagged_event_stream_re_syncs_tokens_and_wakes_for_missed_transitions() {
        let o = origin("push-lagged");
        push_token(&o.daemon, "phone", "ios", "tok", false).await;
        commit(
            &o.daemon,
            vec![agent_row("a", v1::AgentState::Done)],
            vec![request_row("ci", failed_ci())],
        )
        .await;
        let (http, mut routes) = FakeHttp::relay(Arc::default()).notifying();
        let core = core(&o, http.clone());
        let (events, rx) = broadcast::channel(1);
        for head in 0..3 {
            events
                .send(Arc::new(CommitBatch {
                    events: Vec::new(),
                    head,
                }))
                .unwrap();
        }
        let (_commands, command_rx) = mpsc::unbounded_channel();
        let worker = AbortOnDrop(tokio::spawn(push_worker(
            core,
            rx,
            command_rx,
            PushWatch::default(),
        )));
        let mut seen = Vec::new();
        for _ in 0..3 {
            seen.push(
                tokio::time::timeout(Duration::from_secs(10), routes.recv())
                    .await
                    .expect("a request within the bound")
                    .unwrap(),
            );
        }
        assert_eq!(
            seen,
            [
                "PUT /v1/push/registrations",
                "POST /v1/wakeups",
                "POST /v1/wakeups"
            ]
        );
        let kinds: Vec<_> = http
            .bodies()
            .iter()
            .filter_map(|body| body["wake_kind"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(kinds, ["wave_done", "ci_failed"]);
        drop(worker);
    }
}
