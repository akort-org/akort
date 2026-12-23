//! Client side of the S1 mesh transports, Mode 2 rendezvous and pairing sessions, and S5 signers.

use std::error::Error as StdError;
use std::fmt;
use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use akort_mesh::canon::{self, CanonicalMessage, DestinationBinding, GatewayBinding};
use akort_mesh::mode2::{self, Mode2Error, PairingFrame};
use akort_mesh::noise::{self, NoiseStream, StaticKeypair};
use akort_mesh::tls::{self, ClockMs, RotationPolicy, SpkiPolicy, TlsError};
use akort_mesh::tunnel::{
    SignalKind, TunnelClient, TunnelConfig, TunnelError, TunnelEvent, node_id_from_pub,
};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::SigningKey;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use parking_lot::RwLock;
use rand::RngCore;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tonic::transport::{Channel, Endpoint, Uri};
use zeroize::Zeroizing;

use crate::{ClientError, PairingFailure, v1};

pub use crate::pairing::{PendingContext, PendingPair};

/// Signed forwards and read proofs must expire within `(now, now + 5 min]`.
pub const MAX_SIGNED_TTL_MS: u64 = 5 * 60 * 1000;
pub const DEVICE_KEYS_LEN: usize = 1 + 32 + 32;
const DEVICE_KEYS_VERSION: u8 = 1;
const TUNNEL_PIPE_BYTES: usize = 256 * 1024;
const TUNNEL_CHUNK_BYTES: usize = 64 * 1024;
const PAIRING_REPLY_TIMEOUT: Duration = Duration::from_secs(30);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// Bounds S1 recovery against a host that accepts TLS but never answers `GetHostPins`.
pub(crate) const RECOVERY_TIMEOUT: Duration = Duration::from_secs(10);
const RENDEZVOUS_MAX_BODY_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum MeshError {
    #[error("presented TLS SPKI is not covered by a signed rotation record; re-pair required")]
    SpkiPinMismatch,
    #[error("refusing plaintext gRPC to non-loopback host `{0}`")]
    InsecureListener(String),
    #[error("host is not paired: {0}")]
    NotPaired(&'static str),
    #[error("server did not negotiate ALPN h2")]
    Alpn,
    #[error("expires_at must lie in (now, now + {MAX_SIGNED_TTL_MS} ms]")]
    ExpiryWindow,
    #[error("method `{0}` is not a full gRPC path like `/akort.v1.<Service>/<Rpc>`")]
    MethodPath(String),
    #[error("malformed device key material")]
    MalformedKeys,
    #[error("invalid endpoint `{0}`")]
    Endpoint(String),
    #[error("tls: {0}")]
    Tls(#[from] TlsError),
    #[error("noise: {0}")]
    Noise(#[from] noise::NoiseError),
    #[error("tunnel: {0}")]
    Tunnel(#[from] TunnelError),
    #[error("canon: {0}")]
    Canon(#[from] canon::CanonError),
    #[error("i/o: {0}")]
    Io(#[from] io::Error),
    #[error("mode 2: {0}")]
    Mode2(#[from] Mode2Error),
    #[error("no live rendezvous offer for this code")]
    RendezvousNotFound,
    #[error("coordination server rate-limited this pairing")]
    RendezvousLockedOut,
    #[error("cannot forward: {0}")]
    Forward(&'static str),
    #[error("handshake timed out")]
    HandshakeTimeout,
    #[error("transport: {0}")]
    Transport(String),
}

impl From<MeshError> for ClientError {
    fn from(error: MeshError) -> Self {
        match error {
            MeshError::SpkiPinMismatch => Self::SpkiPinMismatch,
            MeshError::NotPaired(_) => Self::Unauthorized(error.to_string()),
            MeshError::InsecureListener(_)
            | MeshError::Endpoint(_)
            | MeshError::ExpiryWindow
            | MeshError::MethodPath(_)
            | MeshError::MalformedKeys
            | MeshError::Forward(_)
            | MeshError::Mode2(Mode2Error::InsecureUrl | Mode2Error::Handle) => {
                Self::InvalidArgument(error.to_string())
            }
            MeshError::RendezvousNotFound => Self::Pairing(PairingFailure::NotFound),
            MeshError::RendezvousLockedOut => Self::Pairing(PairingFailure::LockedOut),
            _ => Self::Transport(error.to_string()),
        }
    }
}

/// The device's ed25519 signing key and x25519 Noise static, both zeroized on drop.
pub struct DeviceKeys {
    signing: SigningKey,
    noise: StaticKeypair,
}

impl DeviceKeys {
    pub fn generate() -> Result<Self, MeshError> {
        let mut seed = Zeroizing::new([0u8; 32]);
        rand::rng().fill_bytes(&mut seed[..]);
        Ok(Self {
            signing: SigningKey::from_bytes(&seed),
            noise: StaticKeypair::generate()?,
        })
    }

    /// Stable storage form: `version(1) ‖ ed25519 seed(32) ‖ x25519 private(32)`.
    pub fn to_bytes(&self) -> Zeroizing<[u8; DEVICE_KEYS_LEN]> {
        let mut out = Zeroizing::new([0u8; DEVICE_KEYS_LEN]);
        out[0] = DEVICE_KEYS_VERSION;
        out[1..33].copy_from_slice(self.signing.as_bytes());
        out[33..].copy_from_slice(&self.noise.private[..]);
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, MeshError> {
        if bytes.len() != DEVICE_KEYS_LEN || bytes[0] != DEVICE_KEYS_VERSION {
            return Err(MeshError::MalformedKeys);
        }
        let mut seed = Zeroizing::new([0u8; 32]);
        seed.copy_from_slice(&bytes[1..33]);
        let mut private = Zeroizing::new([0u8; 32]);
        private.copy_from_slice(&bytes[33..]);
        Ok(Self {
            signing: SigningKey::from_bytes(&seed),
            noise: StaticKeypair::from_private(private),
        })
    }

    pub fn ed25519_public(&self) -> [u8; 32] {
        self.signing.verifying_key().to_bytes()
    }

    pub fn noise_public(&self) -> [u8; 32] {
        self.noise.public
    }

    pub fn noise(&self) -> &StaticKeypair {
        &self.noise
    }

    fn sign(&self, message: &CanonicalMessage) -> [u8; 64] {
        canon::sign(&self.signing, message)
    }
}

/// A one-connection tunnel node key, so the relay never sees the device's long-term identity.
fn fresh_node_key() -> Zeroizing<[u8; 32]> {
    let mut key = Zeroizing::new([0u8; 32]);
    rand::rng().fill_bytes(&mut key[..]);
    key
}

impl fmt::Debug for DeviceKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceKeys")
            .field("ed25519_public", &self.ed25519_public())
            .field("noise_public", &self.noise.public)
            .finish_non_exhaustive()
    }
}

impl PartialEq for DeviceKeys {
    fn eq(&self, other: &Self) -> bool {
        self.ed25519_public() == other.ed25519_public() && self.noise.public == other.noise.public
    }
}

impl Eq for DeviceKeys {}

/// The per-connection channel binding a read proof signs (S1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelBinding {
    TlsExporter([u8; 32]),
    Noise([u8; 32]),
}

impl ChannelBinding {
    /// `h_cg` for a proof the directly connected gateway checks.
    pub fn gateway_hash(&self) -> [u8; 32] {
        match self {
            Self::TlsExporter(v) => canon::h_cg(GatewayBinding::TlsExporter(v)),
            Self::Noise(v) => canon::h_cg(GatewayBinding::NoiseHandshake(v)),
        }
    }

    /// `h_cd` when this connection ends at the destination itself; TLS never does.
    pub fn destination_hash(&self) -> Option<[u8; 32]> {
        match self {
            Self::TlsExporter(_) => None,
            Self::Noise(v) => Some(canon::h_cd(DestinationBinding::NoiseHandshake(v))),
        }
    }
}

/// What one established connection looks like to this client: its binding and, for TLS, the leaf SPKI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservedConnection {
    pub binding: ChannelBinding,
    pub spki_sha256: Option<[u8; 32]>,
}

/// The origin identity a paired channel is pinned to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginPin {
    pub env_id: String,
    pub ed25519_pub: [u8; 32],
}

/// Live state of a mesh channel: the newest connection's binding and the SPKI rollover policy.
#[derive(Debug, Clone, Default)]
pub struct MeshLink {
    /// The newest connection and its generation, which every reconnect bumps.
    connection: Arc<RwLock<Option<(u64, ObservedConnection)>>>,
    rotation: Option<Arc<RotationPolicy>>,
    origin: Option<OriginPin>,
    pins: Arc<RwLock<Option<MeshPins>>>,
    closed: CloseSignal,
}

type Closed = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Raised by [`MeshLink::close`]. The connectors and the tunnel pump watch it, so a closed channel drops its
/// live connection and never redials.
#[derive(Debug, Clone)]
struct CloseSignal(Arc<tokio::sync::watch::Sender<bool>>);

impl Default for CloseSignal {
    fn default() -> Self {
        Self(Arc::new(tokio::sync::watch::channel(false).0))
    }
}

impl CloseSignal {
    fn close(&self) {
        self.0.send_replace(true);
    }

    fn is_closed(&self) -> bool {
        *self.0.borrow()
    }

    fn closed(&self) -> Closed {
        let mut rx = self.0.subscribe();
        Box::pin(async move {
            let _ = rx.wait_for(|closed| *closed).await;
        })
    }
}

/// A connection that fails once its link closes, which ends the h2 connection above it.
struct Closing<S> {
    inner: S,
    closed: Closed,
    done: bool,
}

impl<S> Closing<S> {
    fn new(inner: S, signal: &CloseSignal) -> Self {
        Self {
            inner,
            closed: signal.closed(),
            done: false,
        }
    }

    fn is_closed(&mut self, cx: &mut std::task::Context<'_>) -> bool {
        self.done = self.done || self.closed.as_mut().poll(cx).is_ready();
        self.done
    }
}

fn link_closed() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "channel closed")
}

impl<S: AsyncRead + Unpin> AsyncRead for Closing<S> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.is_closed(cx) {
            return std::task::Poll::Ready(Err(link_closed()));
        }
        std::pin::Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Closing<S> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.is_closed(cx) {
            return std::task::Poll::Ready(Err(link_closed()));
        }
        std::pin::Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.is_closed(cx) {
            return std::task::Poll::Ready(Err(link_closed()));
        }
        std::pin::Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

impl MeshLink {
    /// Ends this channel: the live connection (a Mode 2 tunnel session included) is dropped and nothing redials.
    pub(crate) fn close(&self) {
        self.closed.close();
    }

    /// Pinned origin of a paired direct channel; `None` on pairing and Mode 2 channels.
    pub fn origin(&self) -> Option<&OriginPin> {
        self.origin.as_ref()
    }

    /// Binding of the connection tonic most recently established; proofs must be re-signed after a reconnect.
    pub fn binding(&self) -> Option<ChannelBinding> {
        self.connection().map(|c| c.binding)
    }

    /// Binding and leaf SPKI of the newest connection, read together so they never tear across a reconnect.
    pub fn connection(&self) -> Option<ObservedConnection> {
        self.current().map(|(_, connection)| connection)
    }

    /// The newest connection with its generation; a proof bound to it is valid only while the generation holds.
    pub(crate) fn current(&self) -> Option<(u64, ObservedConnection)> {
        *self.connection.read()
    }

    /// IK handshake hash of the newest connection, so after a redial it names the new session; `None` for TLS
    /// links and before any connection.
    pub fn handshake_hash(&self) -> Option<[u8; 32]> {
        match self.binding()? {
            ChannelBinding::Noise(hash) => Some(hash),
            ChannelBinding::TlsExporter(_) => None,
        }
    }

    /// Leaf SPKI the newest TLS connection presented; `None` for Noise channels.
    pub fn observed_spki(&self) -> Option<[u8; 32]> {
        self.connection().and_then(|c| c.spki_sha256)
    }

    /// Install newer signed `SpkiRotationRecord`s (from `GetHostPins`) here.
    pub fn rotation(&self) -> Option<&Arc<RotationPolicy>> {
        self.rotation.as_ref()
    }

    /// The newest signed rotation record this link accepted, ready to persist; `None` off paired TLS.
    pub fn pins(&self) -> Option<MeshPins> {
        self.pins.read().clone()
    }

    /// Installs a verified rotation record into the live policy and, when it is the newest, into [`Self::pins`].
    pub(crate) fn install_rotation(
        &self,
        record: &[u8],
        signature: &[u8],
    ) -> Result<(), MeshError> {
        let (Some(policy), Some(origin)) = (&self.rotation, &self.origin) else {
            return Err(MeshError::NotPaired(
                "host pins need a paired TLS connection",
            ));
        };
        let mut pins = self.pins.write();
        match policy.install(record, signature) {
            Ok(_) => {
                *pins = Some(MeshPins {
                    env_id: origin.env_id.clone(),
                    origin_ed25519_pub: origin.ed25519_pub,
                    rotation_record: record.to_vec(),
                    rotation_signature: signature.to_vec(),
                });
                Ok(())
            }
            Err(TlsError::StaleRotationRecord) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn set(&self, binding: ChannelBinding, spki_sha256: Option<[u8; 32]>) {
        let mut connection = self.connection.write();
        let generation = connection.map_or(1, |(generation, _)| generation + 1);
        *connection = Some((
            generation,
            ObservedConnection {
                binding,
                spki_sha256,
            },
        ));
    }
}

/// Pairing output for a direct host: the origin identity and its newest signed rotation record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshPins {
    pub env_id: String,
    pub origin_ed25519_pub: [u8; 32],
    pub rotation_record: Vec<u8>,
    pub rotation_signature: Vec<u8>,
}

impl MeshPins {
    /// Pins from a pairing result, checking both host-pin signatures against the key the result names.
    /// Trust comes from the pairing that authenticated that key (`open_result`); call it only on such a result.
    pub fn from_pairing(result: &v1::PairingResult) -> Result<Self, ClientError> {
        let pins = result.host_pins.as_ref().ok_or_else(|| {
            ClientError::Unauthorized("pairing result carries no host pins".into())
        })?;
        let origin_ed25519_pub: [u8; 32] =
            pins.ed25519_pub.as_slice().try_into().map_err(|_| {
                ClientError::InvalidArgument("host pins carry no origin key".into())
            })?;
        let verified = crate::pairing::verify_host_pins(pins, &origin_ed25519_pub, &pins.env_id)?;
        Ok(Self {
            env_id: pins.env_id.clone(),
            origin_ed25519_pub,
            rotation_record: verified.rotation_record,
            rotation_signature: verified.rotation_signature,
        })
    }

    pub fn rotation_policy(&self) -> Result<Arc<RotationPolicy>, MeshError> {
        let policy = RotationPolicy::new(self.env_id.clone(), self.origin_ed25519_pub);
        policy.install(&self.rotation_record, &self.rotation_signature)?;
        Ok(Arc::new(policy))
    }
}

/// Pairing output for a Mode 2 host reached through the coordination relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordPeer {
    /// Environment named in the tunnel hello (the origin's).
    pub environment_id: String,
    pub origin_node_pub: [u8; 32],
    pub origin_noise_pub: [u8; 32],
    /// The paired device: its Noise static runs IK, and it proves every subscribe to the origin.
    pub device: crate::DeviceSigner,
}

/// Plaintext h2 is allowed only to loopback hosts (S1 `InsecureListener`).
pub fn require_loopback(endpoint: &str) -> Result<(), MeshError> {
    let host = endpoint_host(endpoint)?;
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if loopback {
        Ok(())
    } else {
        Err(MeshError::InsecureListener(host))
    }
}

fn endpoint_host(endpoint: &str) -> Result<String, MeshError> {
    let authority = endpoint
        .split_once("://")
        .map_or(endpoint, |(_, rest)| rest);
    let uri: Uri = format!("http://{authority}")
        .parse()
        .map_err(|_| MeshError::Endpoint(endpoint.to_owned()))?;
    let host = uri
        .host()
        .ok_or_else(|| MeshError::Endpoint(endpoint.to_owned()))?;
    Ok(host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned())
}

fn is_pin_mismatch(error: &rustls::Error) -> bool {
    matches!(
        error,
        rustls::Error::InvalidCertificate(rustls::CertificateError::Other(other))
            if matches!(other.0.downcast_ref::<TlsError>(), Some(TlsError::SpkiPinMismatch))
    )
}

fn classify_io(error: io::Error) -> MeshError {
    let pin = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        .is_some_and(is_pin_mismatch);
    if pin {
        MeshError::SpkiPinMismatch
    } else {
        MeshError::Io(error)
    }
}

/// Recovers the connector's `MeshError` class from tonic's boxed error chain.
fn connect_error(error: &(dyn StdError + 'static)) -> MeshError {
    let mut current = Some(error);
    let mut detail = String::new();
    while let Some(err) = current {
        let mesh = err
            .downcast_ref::<io::Error>()
            .and_then(|io| io.get_ref())
            .and_then(|inner| inner.downcast_ref::<MeshError>());
        match mesh {
            Some(MeshError::SpkiPinMismatch) => return MeshError::SpkiPinMismatch,
            Some(MeshError::Alpn) => return MeshError::Alpn,
            _ => {}
        }
        detail.push_str(&format!("{err}; "));
        current = err.source();
    }
    MeshError::Transport(detail.trim_end_matches("; ").to_owned())
}

/// Maps an RPC failure, keeping a pin rejection from a tonic reconnect as [`ClientError::SpkiPinMismatch`].
pub(crate) fn status_error(status: tonic::Status) -> ClientError {
    if matches!(connect_error(&status), MeshError::SpkiPinMismatch) {
        ClientError::SpkiPinMismatch
    } else {
        ClientError::from(status)
    }
}

/// TLS 1.3 + ALPN `h2` to `authority` (`host:port`), accepted only under `policy`; yields the connection's identity.
async fn tls_dial(
    authority: &str,
    policy: Arc<dyn SpkiPolicy>,
    clock: ClockMs,
) -> Result<(TlsStream<TcpStream>, ObservedConnection), MeshError> {
    let host = endpoint_host(authority)?;
    let name = ServerName::try_from(host).map_err(|_| MeshError::Endpoint(authority.to_owned()))?;
    let config = clocked_client_config(policy, clock)?;
    let tcp = TcpStream::connect(authority).await?;
    let stream = TlsConnector::from(config)
        .connect(name, tcp)
        .await
        .map_err(classify_io)?;
    let conn = stream.get_ref().1;
    if conn.alpn_protocol() != Some(tls::ALPN_H2) {
        return Err(MeshError::Alpn);
    }
    let leaf = conn
        .peer_certificates()
        .and_then(|chain| chain.first())
        .ok_or(MeshError::Alpn)?;
    let observed = ObservedConnection {
        binding: ChannelBinding::TlsExporter(tls::tls_exporter(conn)?),
        spki_sha256: Some(tls::spki_sha256(leaf)?),
    };
    Ok((stream, observed))
}

/// Wall-clock milliseconds: the default clock pin checks run against.
pub fn system_clock() -> ClockMs {
    Arc::new(|| u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0))
}

/// `tls::pinned_client_config` with its verifier re-made on `clock`, so rollover deadlines hold to the millisecond.
fn clocked_client_config(
    policy: Arc<dyn SpkiPolicy>,
    clock: ClockMs,
) -> Result<Arc<rustls::ClientConfig>, MeshError> {
    let mut config =
        Arc::unwrap_or_clone(tls::pinned_client_config(policy.clone(), &[tls::ALPN_H2])?);
    let verifier = tls::PinnedVerifier::with_clock(policy, &tls::crypto_provider(), clock);
    config
        .dangerous()
        .set_certificate_verifier(Arc::new(verifier));
    Ok(Arc::new(config))
}

/// TLS 1.3 + ALPN `h2` to `authority` (`host:port`), accepted only under `policy` at `clock`; yields the RFC 9266 exporter.
pub async fn tls_connect(
    authority: &str,
    policy: Arc<RotationPolicy>,
    clock: ClockMs,
) -> Result<(TlsStream<TcpStream>, ChannelBinding), MeshError> {
    let (stream, observed) = tls_dial(authority, policy, clock).await?;
    Ok((stream, observed.binding))
}

/// Connects tonic over pinned TLS; every reconnect re-dials under `policy` at `clock` and refreshes `link`.
async fn connect_tls_channel(
    authority: &str,
    policy: Arc<dyn SpkiPolicy>,
    link: MeshLink,
    clock: ClockMs,
) -> Result<(Channel, MeshLink), MeshError> {
    let endpoint = Endpoint::from_shared(format!("http://{authority}"))
        .map_err(|_| MeshError::Endpoint(authority.to_owned()))?;
    let endpoint = Keepalive::MESH.apply(endpoint);
    let (authority, slot) = (authority.to_owned(), link.clone());
    let channel = endpoint
        .connect_with_connector(tower::service_fn(move |_: Uri| {
            let (authority, policy, slot, clock) = (
                authority.clone(),
                policy.clone(),
                slot.clone(),
                clock.clone(),
            );
            async move {
                if slot.closed.is_closed() {
                    return Err(link_closed());
                }
                let (stream, observed) =
                    pinned_dial(&authority, policy, &slot, clock, RECOVERY_TIMEOUT)
                        .await
                        .map_err(io::Error::other)?;
                slot.set(observed.binding, observed.spki_sha256);
                Ok::<_, io::Error>(TokioIo::new(Closing::new(stream, &slot.closed)))
            }
        }))
        .await
        .map_err(|error| connect_error(&error))?;
    Ok((channel, link))
}

/// One pinned dial; on a pin mismatch over a paired link, one S1 authenticated recovery and one redial.
async fn pinned_dial(
    authority: &str,
    policy: Arc<dyn SpkiPolicy>,
    link: &MeshLink,
    clock: ClockMs,
    recovery_timeout: Duration,
) -> Result<(TlsStream<TcpStream>, ObservedConnection), MeshError> {
    match tls_dial(authority, policy.clone(), clock.clone()).await {
        Err(MeshError::SpkiPinMismatch) if link.origin.is_some() => {
            tokio::time::timeout(
                recovery_timeout,
                recover_rotation(authority, link, clock.clone()),
            )
            .await
            .map_err(|_| MeshError::SpkiPinMismatch)??;
            tls_dial(authority, policy, clock).await
        }
        dialed => dialed,
    }
}

/// S1 authenticated recovery over the presented connection: fetch `GetHostPins` (pre-auth, no metadata,
/// nothing else on that channel) and install its record only if the pinned origin signed it, its `seq`
/// is higher than the stored one, and it covers the SPKI that connection presented. Otherwise fail closed.
async fn recover_rotation(
    authority: &str,
    link: &MeshLink,
    clock: ClockMs,
) -> Result<(), MeshError> {
    let (Some(policy), Some(origin)) = (&link.rotation, &link.origin) else {
        return Err(MeshError::SpkiPinMismatch);
    };
    let presented = Arc::new(RwLock::new(None));
    let (target, seen, dial_clock) = (authority.to_owned(), presented.clone(), clock.clone());
    let channel = Endpoint::from_shared(format!("http://{authority}"))
        .map_err(|_| MeshError::Endpoint(authority.to_owned()))?
        .connect_with_connector(tower::service_fn(move |_: Uri| {
            let (target, seen, clock) = (target.clone(), seen.clone(), dial_clock.clone());
            async move {
                let (stream, observed) = tls_dial(&target, Arc::new(PairingPolicy(None)), clock)
                    .await
                    .map_err(io::Error::other)?;
                *seen.write() = observed.spki_sha256;
                Ok::<_, io::Error>(TokioIo::new(stream))
            }
        }))
        .await
        .map_err(|_| MeshError::SpkiPinMismatch)?;
    let pins = v1::environment_service_client::EnvironmentServiceClient::new(channel)
        .get_host_pins(v1::GetHostPinsRequest::default())
        .await
        .ok()
        .and_then(|response| response.into_inner().pins)
        .ok_or(MeshError::SpkiPinMismatch)?;
    let verified = crate::pairing::verify_host_pins(&pins, &origin.ed25519_pub, &origin.env_id)
        .map_err(|_| MeshError::SpkiPinMismatch)?;
    let candidate = RotationPolicy::new(origin.env_id.clone(), origin.ed25519_pub);
    let seq = candidate
        .install(&verified.rotation_record, &verified.rotation_signature)
        .map_err(|_| MeshError::SpkiPinMismatch)?;
    let presented = (*presented.read()).ok_or(MeshError::SpkiPinMismatch)?;
    let newer = policy.rotation_seq().is_none_or(|stored| seq > stored);
    if !newer || !candidate.accepts(&presented, clock()) {
        return Err(MeshError::SpkiPinMismatch);
    }
    link.install_rotation(&verified.rotation_record, &verified.rotation_signature)
}

/// S1 direct client channel; every (re)connect re-runs the pin check and refreshes the link's binding.
pub async fn connect_grpc_tls(
    authority: &str,
    pins: &MeshPins,
) -> Result<(Channel, MeshLink), MeshError> {
    connect_grpc_tls_with_clock(authority, pins, system_clock()).await
}

/// [`connect_grpc_tls`] checking SPKI coverage against `clock` instead of wall time.
pub async fn connect_grpc_tls_with_clock(
    authority: &str,
    pins: &MeshPins,
    clock: ClockMs,
) -> Result<(Channel, MeshLink), MeshError> {
    let policy = pins.rotation_policy()?;
    let link = MeshLink {
        connection: Arc::default(),
        rotation: Some(policy.clone()),
        origin: Some(OriginPin {
            env_id: pins.env_id.clone(),
            ed25519_pub: pins.origin_ed25519_pub,
        }),
        pins: Arc::new(RwLock::new(Some(pins.clone()))),
        closed: CloseSignal::default(),
    };
    connect_tls_channel(authority, policy, link, clock).await
}

/// S2 pairing channel: `Some(spki)` (QR) accepts only that leaf; `None` (typed code) observes whatever leaf is
/// presented, and the joiner binds the observed SPKI into the PAKE AAD. Serves nothing but pairing.
pub(crate) async fn connect_pairing(
    authority: &str,
    expected_spki: Option<[u8; 32]>,
) -> Result<(Channel, MeshLink), MeshError> {
    let link = MeshLink::default();
    connect_tls_channel(
        authority,
        Arc::new(PairingPolicy(expected_spki)),
        link,
        system_clock(),
    )
    .await
}

#[derive(Debug)]
struct PairingPolicy(Option<[u8; 32]>);

impl SpkiPolicy for PairingPolicy {
    fn accepts(&self, spki_sha256: &[u8; 32], _now_ms: u64) -> bool {
        self.0.as_ref().is_none_or(|pinned| pinned == spki_sha256)
    }
}

/// IK initiator with an empty payload; the binding is the handshake hash `Noise(h)`.
pub async fn dial_noise<S: AsyncRead + AsyncWrite + Unpin>(
    io: S,
    device: &DeviceKeys,
    origin_noise_pub: &[u8; 32],
) -> Result<(NoiseStream<S>, ChannelBinding), MeshError> {
    let (stream, session) = noise::initiate(io, device.noise(), origin_noise_pub).await?;
    Ok((stream, ChannelBinding::Noise(session.handshake_hash.0)))
}

/// Mode 2: a fresh tunnel connection, node key, `session_id` and IK every time.
pub async fn coord_connect(
    tunnel_url: &str,
    peer: &CoordPeer,
) -> Result<(NoiseStream<TunnelPipe>, ChannelBinding), MeshError> {
    coord_dial(tunnel_url, peer, None).await
}

/// `tls: None` trusts the bundled web roots for the relay.
pub(crate) async fn coord_dial(
    tunnel_url: &str,
    peer: &CoordPeer,
    tls: Option<Arc<rustls::ClientConfig>>,
) -> Result<(NoiseStream<TunnelPipe>, ChannelBinding), MeshError> {
    coord_dial_until(tunnel_url, peer, tls, CloseSignal::default()).await
}

/// [`coord_dial`] whose tunnel session ends, with a `SessionClose`, when `closed` is raised.
async fn coord_dial_until(
    tunnel_url: &str,
    peer: &CoordPeer,
    tls: Option<Arc<rustls::ClientConfig>>,
    closed: CloseSignal,
) -> Result<(NoiseStream<TunnelPipe>, ChannelBinding), MeshError> {
    let tunnel = TunnelClient::connect(TunnelConfig {
        url: tunnel_url.to_owned(),
        environment_id: peer.environment_id.clone(),
        node_signing_key: fresh_node_key(),
        tls,
    })
    .await?;
    let (local, relay_side) = tokio::io::duplex(TUNNEL_PIPE_BYTES);
    let local = TunnelPipe {
        inner: local,
        consumed: Arc::default(),
        processed: Arc::default(),
        progress: Arc::default(),
    };
    tokio::spawn(pump_tunnel(
        tunnel,
        relay_side,
        PumpSession {
            session_id: mode2::new_session_id()?,
            dest_node: node_id_from_pub(&peer.origin_node_pub),
            processed: local.processed.clone(),
            progress: local.progress.clone(),
            closed,
            bound: akort_mesh::liveness::H2_KEEPALIVE_TIMEOUT,
        },
    ));
    tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        dial_noise(local, peer.device.keys(), &peer.origin_noise_pub),
    )
    .await
    .map_err(|_| MeshError::HandshakeTimeout)?
}

/// Outcome of a Mode 2 pairing: the verified result plus the relay route that reaches the origin.
#[derive(Debug, Clone, PartialEq)]
pub struct Mode2Pairing {
    pub result: v1::PairingResult,
    pub tunnel_url: String,
    pub origin_node_pub: [u8; 32],
    /// The relay trust pairing used; the steady-state backend reuses it.
    pub relay_tls: Option<crate::RelayTls>,
}

impl Mode2Pairing {
    /// The steady-state backend; `device` must be the identity the paired cert was issued to.
    pub fn backend(&self, device: crate::DeviceSigner) -> Result<crate::BackendMode, MeshError> {
        let (Some(cert), Some(pins)) = (&self.result.cert, &self.result.host_pins) else {
            return Err(MeshError::NotPaired(
                "pairing result carries no cert or host pins",
            ));
        };
        let keys = device.keys();
        if cert.ed25519_pub != keys.ed25519_public()
            || cert.x25519_pub != keys.noise_public()
            || cert.device_id != device.device_id()
        {
            return Err(MeshError::NotPaired(
                "device keys differ from the paired cert",
            ));
        }
        let origin_noise_pub = pins
            .noise_x25519_pub
            .as_slice()
            .try_into()
            .map_err(|_| MeshError::NotPaired("host pins carry no Noise key"))?;
        Ok(crate::BackendMode::Coord {
            tunnel_url: self.tunnel_url.clone(),
            peer: Some(CoordPeer {
                environment_id: pins.env_id.clone(),
                origin_node_pub: self.origin_node_pub,
                origin_noise_pub,
                device,
            }),
            tls: self.relay_tls.clone(),
        })
    }
}

/// Bundled web roots for the coordination server, which presents an ordinary CA-issued certificate.
fn web_tls(alpn: &[u8]) -> Result<Arc<rustls::ClientConfig>, MeshError> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut config = rustls::ClientConfig::builder_with_provider(tls::crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(TlsError::from)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![alpn.to_vec()];
    Ok(Arc::new(config))
}

/// Takes the one-shot wrapped offer at `url` (from `mode2::rendezvous_url`); a miss is `RendezvousNotFound`.
pub(crate) async fn fetch_rendezvous(
    url: &str,
    tls: Option<Arc<rustls::ClientConfig>>,
) -> Result<Vec<u8>, MeshError> {
    let endpoint = || MeshError::Endpoint(url.to_owned());
    let uri: Uri = url.parse().map_err(|_| endpoint())?;
    let authority = uri.authority().ok_or_else(endpoint)?.clone();
    let host = endpoint_host(authority.as_str())?;
    let handle = uri.path().rsplit('/').next().unwrap_or_default().to_owned();
    let config = match tls {
        Some(config) => config,
        None => web_tls(b"http/1.1")?,
    };
    let name = ServerName::try_from(host.clone()).map_err(|_| endpoint())?;
    let tcp = TcpStream::connect((host.as_str(), authority.port_u16().unwrap_or(443))).await?;
    let stream = TlsConnector::from(config).connect(name, tcp).await?;
    let transport = |e: hyper::Error| MeshError::Transport(format!("rendezvous: {e}"));
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(transport)?;
    tokio::spawn(conn);
    let request = hyper::Request::get(uri.path())
        .header(hyper::header::HOST, authority.as_str())
        .header(hyper::header::ACCEPT, "application/json")
        .body(Empty::<Bytes>::new())
        .map_err(|_| endpoint())?;
    let response = sender.send_request(request).await.map_err(transport)?;
    match response.status() {
        hyper::StatusCode::OK => {}
        hyper::StatusCode::NOT_FOUND => return Err(MeshError::RendezvousNotFound),
        hyper::StatusCode::TOO_MANY_REQUESTS => return Err(MeshError::RendezvousLockedOut),
        status => return Err(MeshError::Transport(format!("rendezvous: HTTP {status}"))),
    }
    let body = Limited::new(response.into_body(), RENDEZVOUS_MAX_BODY_BYTES)
        .collect()
        .await
        .map_err(|e| MeshError::Transport(format!("rendezvous body: {e}")))?
        .to_bytes();
    let malformed = || MeshError::Transport("rendezvous: malformed offer".into());
    let json: serde_json::Value = serde_json::from_slice(&body).map_err(|_| malformed())?;
    if json
        .get("handle")
        .is_some_and(|h| h.as_str() != Some(handle.as_str()))
    {
        return Err(malformed());
    }
    let ciphertext = json
        .get("ciphertext_b64")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(malformed)?;
    URL_SAFE_NO_PAD.decode(ciphertext).map_err(|_| malformed())
}

/// One S2 pairing session over the relay: an ephemeral node key and a fresh `session_id`.
pub(crate) struct PairingTunnel {
    tunnel: TunnelClient,
    session_id: String,
    origin_node: String,
    /// The origin's last reply, acked only once the caller has processed it (S4).
    unacked: Option<u64>,
}

impl PairingTunnel {
    pub(crate) async fn open(
        tunnel_url: &str,
        environment_id: &str,
        origin_node_pub: &[u8; 32],
        tls: Option<Arc<rustls::ClientConfig>>,
    ) -> Result<Self, MeshError> {
        let tunnel = TunnelClient::connect(TunnelConfig {
            url: tunnel_url.to_owned(),
            environment_id: environment_id.to_owned(),
            node_signing_key: fresh_node_key(),
            tls,
        })
        .await?;
        Ok(Self {
            tunnel,
            session_id: mode2::new_session_id()?,
            origin_node: node_id_from_pub(origin_node_pub),
            unacked: None,
        })
    }

    /// S2 Mode 2 `path_binding` over this session's `session_id` and both node ids.
    pub(crate) fn path_binding(&self) -> [u8; 32] {
        canon::pair_path_binding_mode2(&self.session_id, self.tunnel.node_id(), &self.origin_node)
    }

    /// Acks the origin's last reply; call it once that reply is processed (accepted or deterministically refused).
    pub(crate) async fn ack_processed(&mut self) -> Result<(), MeshError> {
        if let Some(seq) = self.unacked.take() {
            self.tunnel.ack(seq).await?;
        }
        Ok(())
    }

    /// Sends one pairing frame and returns the origin's next frame on this session, unacked until processed.
    pub(crate) async fn exchange(
        &mut self,
        frame: &PairingFrame<'_>,
    ) -> Result<Vec<u8>, MeshError> {
        let bytes = mode2::encode_pairing_frame(frame);
        self.tunnel
            .send_data(&self.session_id, &self.origin_node, &bytes)
            .await?;
        let reply = async {
            loop {
                match self.tunnel.recv().await? {
                    TunnelEvent::Data {
                        session_id,
                        source_node,
                        seq,
                        ciphertext,
                    } => {
                        if session_id == self.session_id && source_node == self.origin_node {
                            self.unacked = Some(seq);
                            return Ok(ciphertext);
                        }
                        self.tunnel.ack(seq).await?;
                    }
                    TunnelEvent::Signal { seq, .. } => self.tunnel.ack(seq).await?,
                    TunnelEvent::Welcome { .. } | TunnelEvent::RelayError { .. } => {}
                    TunnelEvent::Closed => return Err(MeshError::Tunnel(TunnelError::Closed)),
                }
            }
        };
        tokio::time::timeout(PAIRING_REPLY_TIMEOUT, reply)
            .await
            .map_err(|_| MeshError::HandshakeTimeout)?
    }

    pub(crate) async fn close(mut self) {
        let _ = self.ack_processed().await;
        let _ = self.tunnel.close().await;
    }

    /// Ends the session without acking an unprocessed reply, telling the origin why (S4 close frame).
    pub(crate) async fn abandon(mut self, reason: mode2::CloseReason) {
        let close = mode2::encode_close(reason);
        let _ = self
            .tunnel
            .send_data(&self.session_id, &self.origin_node, &close)
            .await;
        let _ = self.tunnel.close().await;
    }
}

/// The joiner's end of a Mode 2 session pipe. `NoiseStream` re-reads its input only after every
/// complete record it already holds has decrypted, so the bytes consumed *before* a read starts are
/// authenticated up to the last record boundary; `processed` publishes that count to the pump.
pub struct TunnelPipe {
    inner: DuplexStream,
    consumed: Arc<std::sync::atomic::AtomicU64>,
    processed: Arc<std::sync::atomic::AtomicU64>,
    progress: Arc<tokio::sync::Notify>,
}

impl AsyncRead for TunnelPipe {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let entry = self.consumed.load(std::sync::atomic::Ordering::SeqCst);
        if self
            .processed
            .swap(entry, std::sync::atomic::Ordering::SeqCst)
            != entry
        {
            self.progress.notify_one();
        }
        let before = buf.filled().len();
        let polled = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        let read = (buf.filled().len() - before) as u64;
        if read > 0 {
            self.consumed
                .fetch_add(read, std::sync::atomic::Ordering::SeqCst);
        }
        polled
    }
}

impl AsyncWrite for TunnelPipe {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Ends of the 2-byte length-prefixed Noise records (handshake and transport alike) in a session's
/// delivered byte stream, so an ack can stop at the last record that has authenticated.
#[derive(Debug, Default)]
pub(crate) struct RecordFramer {
    pos: u64,
    header: Option<u8>,
    record_end: Option<u64>,
    boundaries: std::collections::VecDeque<u64>,
    authenticated: u64,
}

impl RecordFramer {
    pub(crate) fn push(&mut self, mut bytes: &[u8]) {
        while let Some((&first, rest)) = bytes.split_first() {
            match (self.record_end, self.header) {
                (Some(end), _) => {
                    let take = (end - self.pos).min(bytes.len() as u64);
                    self.pos += take;
                    bytes = &bytes[take as usize..];
                    if self.pos == end {
                        self.boundaries.push_back(end);
                        self.record_end = None;
                    }
                }
                (None, None) => {
                    self.header = Some(first);
                    self.pos += 1;
                    bytes = rest;
                }
                (None, Some(high)) => {
                    self.header = None;
                    self.pos += 1;
                    bytes = rest;
                    let end = self.pos + u64::from(u16::from_be_bytes([high, first]));
                    if end == self.pos {
                        self.boundaries.push_back(end);
                    } else {
                        self.record_end = Some(end);
                    }
                }
            }
        }
    }

    /// The end of the last whole record within `processed` bytes: everything before it decrypted.
    pub(crate) fn authenticated(&mut self, processed: u64) -> u64 {
        while let Some(&end) = self.boundaries.front()
            && end <= processed
        {
            self.authenticated = end;
            self.boundaries.pop_front();
        }
        self.authenticated
    }
}

/// S4 ack bookkeeping: a frame is acked once every session byte delivered up to and including it has
/// authenticated (see [`RecordFramer`]). Discarded frames queue too, because a cumulative ack would otherwise cover earlier session bytes.
#[derive(Debug, Default)]
pub(crate) struct AckLedger {
    delivered: u64,
    waiting: std::collections::VecDeque<(u64, u64)>,
    owed: Option<u64>,
}

impl AckLedger {
    /// Records frame `seq`, which added `session_bytes` to the pipe (0 for a discarded frame).
    pub(crate) fn delivered(&mut self, seq: u64, session_bytes: u64) {
        self.delivered += session_bytes;
        self.waiting.push_back((self.delivered, seq));
    }

    /// The highest `seq` whose bytes are all consumed and that is not yet acked. It stays owed until
    /// [`AckLedger::acked`] confirms the ack went out, so a cancelled or failed ack is retried, never lost.
    pub(crate) fn ready(&mut self, consumed: u64) -> Option<u64> {
        while let Some(&(end, seq)) = self.waiting.front()
            && end <= consumed
        {
            self.owed = Some(seq);
            self.waiting.pop_front();
        }
        self.owed
    }

    /// The ack for `seq` reached the relay; cumulative, so it settles everything owed up to it.
    pub(crate) fn acked(&mut self, seq: u64) {
        if self.owed.is_some_and(|owed| owed <= seq) {
            self.owed = None;
        }
    }
}

/// Moves Noise bytes between the pipe and one tunnel session, acking frames only once authenticated (S4).
/// What `pump_tunnel` shares with the Noise stream on the other end of its pipe, and its liveness bound.
struct PumpSession {
    session_id: String,
    dest_node: String,
    /// Bytes the Noise session has consumed, which gate the tunnel acks.
    processed: Arc<std::sync::atomic::AtomicU64>,
    progress: Arc<tokio::sync::Notify>,
    closed: CloseSignal,
    /// The most any one relay write, and the final flush as a whole, may take.
    bound: Duration,
}

/// Why one pump I/O step gave up.
enum Stop {
    /// The link was closed locally.
    Closed,
    /// The relay did not take or give the bytes within the bound.
    Stalled,
}

/// One pump I/O step, cancelled by `closed` and bounded by `bound`: a relay that stops reading must never
/// trap the pump outside its shutdown `select!`.
async fn io_step<T>(
    closed: &CloseSignal,
    bound: Duration,
    step: impl std::future::Future<Output = T>,
) -> Result<T, Stop> {
    tokio::select! {
        () = closed.closed() => Err(Stop::Closed),
        done = tokio::time::timeout(bound, step) => done.map_err(|_| Stop::Stalled),
    }
}

/// Moves Noise bytes between the pipe and one tunnel session, acking frames only once authenticated (S4).
/// Ends on either side closing, the origin's `SessionClose`, `closed` or a relay that stalls for `bound`;
/// a local abandon sends `SessionClose`. Every step, and the final flush as a whole, takes at most `bound`.
async fn pump_tunnel(mut tunnel: TunnelClient, mut pipe: DuplexStream, session: PumpSession) {
    let PumpSession {
        session_id,
        dest_node,
        processed,
        progress,
        closed,
        bound,
    } = session;
    let mut buf = vec![0u8; TUNNEL_CHUNK_BYTES];
    let mut ledger = AckLedger::default();
    let mut framer = RecordFramer::default();
    let mut closing = closed.closed();
    let abandoned = loop {
        tokio::select! {
            () = &mut closing => break true,
            read = pipe.read(&mut buf) => match read {
                Ok(0) | Err(_) => break true,
                Ok(n) => {
                    match io_step(&closed, bound, tunnel.send_data(&session_id, &dest_node, &buf[..n])).await {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) | Err(Stop::Stalled) => break false,
                        Err(Stop::Closed) => break true,
                    }
                }
            },
            event = tunnel.recv() => match event {
                Ok(TunnelEvent::Data { session_id: sid, source_node, seq, ciphertext }) => {
                    let ours = sid == session_id && source_node == dest_node;
                    if ours {
                        match io_step(&closed, bound, pipe.write_all(&ciphertext)).await {
                            Ok(Ok(())) => {}
                            Ok(Err(_)) | Err(Stop::Closed) => break true,
                            Err(Stop::Stalled) => break false,
                        }
                        framer.push(&ciphertext);
                    }
                    ledger.delivered(seq, if ours { ciphertext.len() as u64 } else { 0 });
                }
                Ok(TunnelEvent::Signal { session_id: sid, source_node, seq, kind, .. }) => {
                    ledger.delivered(seq, 0);
                    if kind == SignalKind::SessionClose && sid == session_id && source_node == dest_node {
                        // Teardown: dropping the pipe ends the Noise stream and fails every call on it.
                        break false;
                    }
                }
                Ok(TunnelEvent::Welcome { .. } | TunnelEvent::RelayError { .. }) => {}
                Ok(TunnelEvent::Closed) | Err(_) => break false,
            },
            () = progress.notified() => {}
        }
        let authenticated =
            framer.authenticated(processed.load(std::sync::atomic::Ordering::SeqCst));
        if let Some(seq) = ledger.ready(authenticated) {
            match io_step(&closed, bound, tunnel.ack(seq)).await {
                Ok(Ok(())) => ledger.acked(seq),
                Ok(Err(_)) | Err(Stop::Stalled) => break false,
                Err(Stop::Closed) => break true,
            }
        }
    };
    // Whatever authenticated before the end (and a processed close behind it) is still acked, the peer told,
    // and the socket closed: together they get one `bound`, however stuck the relay is.
    let _ = tokio::time::timeout(bound, async {
        let authenticated =
            framer.authenticated(processed.load(std::sync::atomic::Ordering::SeqCst));
        if let Some(seq) = ledger.ready(authenticated)
            && tunnel.ack(seq).await.is_ok()
        {
            ledger.acked(seq);
        }
        if abandoned {
            let reason = [mode2::CloseReason::Invalid as u8];
            let _ = tunnel
                .send_signal(&session_id, &dest_node, SignalKind::SessionClose, &reason)
                .await;
        }
        let _ = tunnel.close().await;
    })
    .await;
}

/// Mode 2 channel to `peer` through `tunnel_url`; tonic reconnects re-dial the tunnel and re-run IK.
pub async fn connect_coord(
    tunnel_url: &str,
    peer: &CoordPeer,
) -> Result<(Channel, MeshLink), MeshError> {
    coord_channel_with(tunnel_url, peer, None, Keepalive::MESH).await
}

/// [`connect_coord`] for a self-hosted relay whose certificate chains to a private CA trusted by `tls`.
pub async fn connect_coord_with_tls(
    tunnel_url: &str,
    peer: &CoordPeer,
    tls: Arc<rustls::ClientConfig>,
) -> Result<(Channel, MeshLink), MeshError> {
    coord_channel_with(tunnel_url, peer, Some(relay_tls(&tls)), Keepalive::MESH).await
}

/// A caller's relay trust with ALPN forced to HTTP/1.1, which both the WebSocket tunnel and the
/// rendezvous fetch speak; an offered `h2` would otherwise be negotiated and break both.
pub(crate) fn relay_tls(tls: &rustls::ClientConfig) -> Arc<rustls::ClientConfig> {
    let mut config = tls.clone();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(config)
}

/// The h2 keepalive of a mesh channel: how a connection whose peer went silent without closing is noticed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Keepalive {
    interval: Duration,
    timeout: Duration,
}

impl Keepalive {
    /// What every production channel uses.
    pub(crate) const MESH: Self = Self {
        interval: akort_mesh::liveness::H2_KEEPALIVE_INTERVAL,
        timeout: akort_mesh::liveness::H2_KEEPALIVE_TIMEOUT,
    };

    fn apply(self, endpoint: Endpoint) -> Endpoint {
        endpoint
            .http2_keep_alive_interval(self.interval)
            .keep_alive_timeout(self.timeout)
            .keep_alive_while_idle(true)
    }
}

pub(crate) async fn coord_channel_with(
    tunnel_url: &str,
    peer: &CoordPeer,
    tls: Option<Arc<rustls::ClientConfig>>,
    keepalive: Keepalive,
) -> Result<(Channel, MeshLink), MeshError> {
    let link = MeshLink::default();
    let (url, peer, slot) = (tunnel_url.to_owned(), peer.clone(), link.clone());
    let channel = keepalive
        .apply(Endpoint::from_static("http://akort.mesh"))
        .connect_with_connector(tower::service_fn(move |_: Uri| {
            let (url, peer, slot, tls) = (url.clone(), peer.clone(), slot.clone(), tls.clone());
            async move {
                if slot.closed.is_closed() {
                    return Err(link_closed());
                }
                let (stream, binding) = coord_dial_until(&url, &peer, tls, slot.closed.clone())
                    .await
                    .map_err(io::Error::other)?;
                slot.set(binding, None);
                Ok::<_, io::Error>(TokioIo::new(Closing::new(stream, &slot.closed)))
            }
        }))
        .await
        .map_err(|error| connect_error(&error))?;
    Ok((channel, link))
}

fn check_expiry(now_ms: u64, expires_at_ms: u64) -> Result<(), MeshError> {
    if expires_at_ms > now_ms && expires_at_ms - now_ms <= MAX_SIGNED_TTL_MS {
        Ok(())
    } else {
        Err(MeshError::ExpiryWindow)
    }
}

/// A signed `method` is the full gRPC path (`/akort.v1.<Service>/<Rpc>`), never a request type name.
fn check_method(method: &str) -> Result<(), MeshError> {
    let ident = |s: &str| {
        s.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && s.chars().all(|c| c.is_ascii_alphanumeric())
    };
    let shaped = method
        .strip_prefix("/akort.v1.")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(service, rpc)| ident(service) && ident(rpc));
    if shaped {
        Ok(())
    } else {
        Err(MeshError::MethodPath(method.to_owned()))
    }
}

/// What the caller chooses about a forward; everything else is read from the command itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForwardOptions<'a> {
    pub operation_scope: &'a str,
    /// The fence of the target lane's active remote dispatch, or 0 when it has none.
    pub dispatch_fence: u64,
    pub expires_at_ms: u64,
}

/// Signs an `akort-fwd-cmd-v1` envelope for a bound `command`, deriving what the destination checks
/// from it: `method` from `grpc_path`, the payload from `encode`, and `client_request_id`, `device_id`,
/// `target_env_id` and `owner_epoch` from `meta`. Keyed recovery commands carry no meta and cannot be forwarded.
pub fn sign_forwarded_command(
    signer: &crate::DeviceSigner,
    command: &crate::Command,
    options: ForwardOptions<'_>,
    now_ms: u64,
) -> Result<v1::ForwardedCommandEnvelope, MeshError> {
    let meta = command.meta().ok_or(MeshError::Forward(
        "keyed recovery commands cannot be forwarded",
    ))?;
    let target = meta
        .target
        .as_ref()
        .ok_or(MeshError::Forward("the command names no target"))?;
    if meta.client_request_id.is_empty()
        || target.environment_id.is_empty()
        || meta.device_id != signer.device_id()
    {
        return Err(MeshError::Forward(
            "bind the command to this device and its target before forwarding",
        ));
    }
    let (method, payload) = (command.grpc_path(), command.encode());
    sign_forwarded_fields(
        signer.keys(),
        &canon::ForwardedCommandFields {
            device_id: &meta.device_id,
            principal_id: signer.principal_id(),
            target_env_id: &target.environment_id,
            method: &method,
            payload: &payload,
            client_request_id: &meta.client_request_id,
            owner_epoch: target.owner_epoch,
            dispatch_fence: options.dispatch_fence,
            operation_scope: options.operation_scope,
            expires_at_ms: options.expires_at_ms,
        },
        Some(meta.clone()),
        now_ms,
    )
}

/// Signs an `akort-fwd-cmd-v1` envelope from raw fields; `canonical_command_sha256` is `SHA-256(payload)`.
pub(crate) fn sign_forwarded_fields(
    device: &DeviceKeys,
    fields: &canon::ForwardedCommandFields<'_>,
    meta: Option<v1::CommandMeta>,
    now_ms: u64,
) -> Result<v1::ForwardedCommandEnvelope, MeshError> {
    check_method(fields.method)?;
    check_expiry(now_ms, fields.expires_at_ms)?;
    let signature = device.sign(&canon::forwarded_command(fields));
    Ok(v1::ForwardedCommandEnvelope {
        meta,
        device_id: fields.device_id.to_owned(),
        principal_id: fields.principal_id.to_owned(),
        target_env_id: fields.target_env_id.to_owned(),
        client_request_id: fields.client_request_id.to_owned(),
        owner_epoch: fields.owner_epoch,
        operation_scope: fields.operation_scope.to_owned(),
        canonical_command_sha256: canon::sha256(fields.payload).to_vec(),
        device_ed25519_sig: signature.to_vec(),
        command_payload: fields.payload.to_vec(),
        method: fields.method.to_owned(),
        dispatch_fence: fields.dispatch_fence,
        expires_at: Some(canon::timestamp_from_ms(fields.expires_at_ms)?),
    })
}

/// Signs an `akort-read-proof-v1` proof; take `channel_binding_hash` from [`ChannelBinding`] or `h_cd(DestChallenge)`.
pub fn sign_read_proof(
    device: &DeviceKeys,
    fields: &canon::DeviceReadProofFields<'_>,
    now_ms: u64,
) -> Result<v1::DeviceReadProof, MeshError> {
    check_method(fields.method)?;
    check_expiry(now_ms, fields.expires_at_ms)?;
    let signature = device.sign(&canon::device_read_proof(fields));
    Ok(v1::DeviceReadProof {
        device_id: fields.device_id.to_owned(),
        principal_id: fields.principal_id.to_owned(),
        destination_env_id: fields.destination_env_id.to_owned(),
        subscription_id: fields.subscription_id.map(str::to_owned),
        interest_scope_digest: fields.interest_scope_digest.to_vec(),
        channel_binding_hash: fields.channel_binding_hash.to_vec(),
        read_nonce: fields.read_nonce.to_vec(),
        issued_at: Some(canon::timestamp_from_ms(fields.issued_at_ms)?),
        expires_at: Some(canon::timestamp_from_ms(fields.expires_at_ms)?),
        device_ed25519_sig: signature.to_vec(),
        method: fields.method.to_owned(),
        request_sha256: fields.request_sha256.to_vec(),
    })
}

/// In-memory coordination server for tests: rendezvous `GET` and `/v1/tunnel` on one TLS listener,
/// speaking the exact `akort_mesh::tunnel` JSON frames, with the origin node played in-process.
#[cfg(test)]
pub(crate) mod fake_coord {
    use std::collections::HashMap;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use akort_mesh::mode2::FirstFrame;
    use akort_mesh::noise::NoiseSession;
    use akort_mesh::tls::LeafIdentity;
    use ed25519_dalek::{Signature, VerifyingKey};
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio::io::{ReadBuf, WriteHalf};
    use tokio::net::TcpListener;
    use tokio::sync::{Mutex as AsyncMutex, mpsc};
    use tokio_rustls::TlsAcceptor;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;

    const NONCE_B64: &str = "CQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQk";
    /// Smaller than the real relay's 2 MiB so tests exercise ack-driven flow control.
    const RELAY_WINDOW_BYTES: usize = 256 * 1024;

    /// The pairing session a frame arrived on, as the origin sees it.
    pub(crate) struct PairingCtx {
        pub session_id: String,
        pub joiner_node: String,
        pub origin_node: String,
    }

    pub(crate) type PairingHandler = Box<dyn FnMut(&PairingCtx, &[u8]) -> Vec<u8> + Send>;

    /// Where the origin's completed IK streams go when a test serves something on them.
    pub(crate) type IkStreams =
        Arc<parking_lot::Mutex<Option<mpsc::UnboundedSender<NoiseStream<DuplexStream>>>>>;

    #[derive(Default)]
    pub(crate) struct Seen {
        /// Node ids that completed a tunnel hello, in order.
        pub hellos: Vec<String>,
        /// `(session_id, source node, mode)` for every session's first frame.
        pub sessions: Vec<(String, String, FirstFrame)>,
        pub pairing_frames: usize,
        /// Session ids the client ended with a `SessionClose` signal.
        pub closes: Vec<String>,
    }

    pub(crate) struct FakeCoord {
        pub url: String,
        pub tls: Arc<rustls::ClientConfig>,
        pub origin_node_pub: [u8; 32],
        pub seen: Arc<parking_lot::Mutex<Seen>>,
        rendezvous: Arc<parking_lot::Mutex<HashMap<String, Vec<u8>>>>,
        ik: AsyncMutex<mpsc::UnboundedReceiver<(String, NoiseSession)>>,
        ik_streams: IkStreams,
        blackhole: Arc<std::sync::atomic::AtomicBool>,
        stalled: Arc<std::sync::atomic::AtomicBool>,
        /// Notified each time the relay sees a `SessionClose` from the client.
        pub session_closed: Arc<tokio::sync::Notify>,
    }

    struct Shared {
        origin_node: String,
        origin_noise_private: [u8; 32],
        seen: Arc<parking_lot::Mutex<Seen>>,
        rendezvous: Arc<parking_lot::Mutex<HashMap<String, Vec<u8>>>>,
        pairing: parking_lot::Mutex<PairingHandler>,
        ik_tx: mpsc::UnboundedSender<(String, NoiseSession)>,
        ik_streams: IkStreams,
        blackhole: Arc<std::sync::atomic::AtomicBool>,
        stalled: Arc<std::sync::atomic::AtomicBool>,
        session_closed: Arc<tokio::sync::Notify>,
    }

    impl FakeCoord {
        pub(crate) async fn start(origin_noise_private: [u8; 32], pairing: PairingHandler) -> Self {
            let leaf = tls::generate_leaf(&["localhost".to_owned()]).unwrap();
            Self::start_with_leaf(origin_noise_private, pairing, leaf).await
        }

        /// Serves `leaf`; `tls` pins exactly that leaf, whatever issued it.
        pub(crate) async fn start_with_leaf(
            origin_noise_private: [u8; 32],
            pairing: PairingHandler,
            leaf: LeafIdentity,
        ) -> Self {
            let acceptor =
                TlsAcceptor::from(tls::server_config(&leaf, &[b"h2", b"http/1.1"]).unwrap());
            let tls = tls::pinned_client_config(
                Arc::new(super::PairingPolicy(Some(leaf.spki_sha256))),
                &[],
            )
            .unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!(
                "https://localhost:{}",
                listener.local_addr().unwrap().port()
            );
            let mut origin_node_pub = [0u8; 32];
            rand::rng().fill_bytes(&mut origin_node_pub);
            let (ik_tx, ik_rx) = mpsc::unbounded_channel();
            let seen = Arc::new(parking_lot::Mutex::new(Seen::default()));
            let rendezvous = Arc::new(parking_lot::Mutex::new(HashMap::new()));
            let ik_streams = IkStreams::default();
            let blackhole = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let session_closed = Arc::new(tokio::sync::Notify::new());
            let shared = Arc::new(Shared {
                origin_node: node_id_from_pub(&origin_node_pub),
                origin_noise_private,
                seen: seen.clone(),
                rendezvous: rendezvous.clone(),
                pairing: parking_lot::Mutex::new(pairing),
                ik_tx,
                ik_streams: ik_streams.clone(),
                blackhole: blackhole.clone(),
                stalled: stalled.clone(),
                session_closed: session_closed.clone(),
            });
            tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    let (acceptor, shared) = (acceptor.clone(), shared.clone());
                    tokio::spawn(async move {
                        if let Ok(stream) = acceptor.accept(tcp).await {
                            serve(stream, shared).await;
                        }
                    });
                }
            });
            Self {
                url,
                tls,
                origin_node_pub,
                seen,
                rendezvous,
                ik: AsyncMutex::new(ik_rx),
                ik_streams,
                blackhole,
                stalled,
                session_closed,
            }
        }

        /// While on, tunnels stop reading their socket, so a client's writes back up like a wedged relay's.
        pub(crate) fn stall(&self, on: bool) {
            self.stalled.store(on, std::sync::atomic::Ordering::SeqCst);
        }

        /// While on, tunnels stay open but drop every frame both ways, like a relay path that went dark
        /// without closing the socket or sending `SessionClose`.
        pub(crate) fn blackhole(&self, on: bool) {
            self.blackhole
                .store(on, std::sync::atomic::Ordering::SeqCst);
        }

        /// From now on every origin IK stream is handed out here instead of being drained.
        pub(crate) fn serve_ik(&self) -> mpsc::UnboundedReceiver<NoiseStream<DuplexStream>> {
            let (tx, rx) = mpsc::unbounded_channel();
            *self.ik_streams.lock() = Some(tx);
            rx
        }

        pub(crate) fn put_rendezvous(&self, handle: &str, blob: Vec<u8>) {
            self.rendezvous.lock().insert(handle.to_owned(), blob);
        }

        /// The origin side of the next completed IK handshake.
        pub(crate) async fn next_ik(&self) -> (String, NoiseSession) {
            self.ik.lock().await.recv().await.unwrap()
        }
    }

    /// Replays bytes already read while sniffing the request line, then reads from `inner`.
    struct Prefixed<S> {
        prefix: Vec<u8>,
        pos: usize,
        inner: S,
    }

    impl<S: AsyncRead + Unpin> AsyncRead for Prefixed<S> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if self.pos < self.prefix.len() {
                let n = buf.remaining().min(self.prefix.len() - self.pos);
                let start = self.pos;
                buf.put_slice(&self.prefix[start..start + n]);
                self.pos += n;
                return Poll::Ready(Ok(()));
            }
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl<S: AsyncWrite + Unpin> AsyncWrite for Prefixed<S> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    async fn serve<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
        mut stream: S,
        shared: Arc<Shared>,
    ) {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if stream.read(&mut byte).await.unwrap_or(0) == 0 {
                return;
            }
            head.push(byte[0]);
        }
        let line = String::from_utf8_lossy(&head)
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned();
        let path = line.split(' ').nth(1).unwrap_or_default().to_owned();
        if let Some(handle) = path.strip_prefix("/v1/rendezvous/") {
            let taken = shared.rendezvous.lock().remove(handle);
            let (status, body) = match taken {
                Some(blob) => (
                    "200 OK",
                    json!({"handle": handle, "ciphertext_b64": URL_SAFE_NO_PAD.encode(blob), "expires_at_ms": 1}).to_string(),
                ),
                None => ("404 Not Found", json!({"error": "not_found"}).to_string()),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncache-control: no-store\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
            return;
        }
        let prefixed = Prefixed {
            prefix: head,
            pos: 0,
            inner: stream,
        };
        if path == "/v1/tunnel"
            && let Ok(ws) = tokio_tungstenite::accept_async(prefixed).await
        {
            tunnel(ws, shared).await;
        }
    }

    fn text(value: Value) -> Message {
        Message::text(value.to_string())
    }

    enum Session<W> {
        Pairing,
        Ik(W),
        Discarded,
    }

    async fn tunnel<S: AsyncRead + AsyncWrite + Unpin>(
        mut ws: tokio_tungstenite::WebSocketStream<S>,
        shared: Arc<Shared>,
    ) {
        ws.send(text(json!({"type": "challenge", "nonce_b64": NONCE_B64})))
            .await
            .unwrap();
        let Some(Ok(Message::Text(hello))) = ws.next().await else {
            return;
        };
        let hello: Value = serde_json::from_str(hello.as_str()).unwrap();
        assert_eq!(hello["type"], "hello");
        let field = |name: &str| {
            URL_SAFE_NO_PAD
                .decode(hello[name].as_str().unwrap())
                .unwrap()
        };
        let node_pub: [u8; 32] = field("node_pub_b64").try_into().unwrap();
        let sig: [u8; 64] = field("sig_b64").try_into().unwrap();
        let env = hello["environment_id"].as_str().unwrap();
        VerifyingKey::from_bytes(&node_pub)
            .unwrap()
            .verify_strict(
                format!("akort-tunnel-v1\n{NONCE_B64}\n{env}").as_bytes(),
                &Signature::from_bytes(&sig),
            )
            .expect("hello is signed by the node key");
        let node = node_id_from_pub(&node_pub);
        shared.seen.lock().hellos.push(node.clone());
        ws.send(text(json!({"type": "welcome", "node_id": node, "queued": 0, "relay_instance_id": "relay-1"})))
            .await
            .unwrap();

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<(String, Vec<u8>)>();
        let mut sessions: HashMap<String, Session<WriteHalf<DuplexStream>>> = HashMap::new();
        let mut seq = 0u64;
        // Like the real relay: at most `RELAY_WINDOW_BYTES` unacked toward the joiner; acks free it.
        let mut queued: std::collections::VecDeque<(String, Vec<u8>)> = Default::default();
        let mut inflight: std::collections::VecDeque<(u64, usize)> = Default::default();
        loop {
            let dark = shared.blackhole.load(std::sync::atomic::Ordering::SeqCst);
            while let Some((_, bytes)) = queued.front()
                && !dark
            {
                let used: usize = inflight.iter().map(|(_, len)| len).sum();
                if used > 0 && used + bytes.len() > RELAY_WINDOW_BYTES {
                    break;
                }
                let (sid, bytes) = queued.pop_front().unwrap();
                seq += 1;
                inflight.push_back((seq, bytes.len()));
                let frame = json!({
                    "type": "data", "seq": seq, "source_id": shared.origin_node, "dest_id": node,
                    "session_id": sid, "byte_len": bytes.len(), "timestamp_ms": 1,
                    "ciphertext_b64": URL_SAFE_NO_PAD.encode(&bytes),
                });
                if ws.send(text(frame)).await.is_err() {
                    return;
                }
            }
            let stalled = shared.stalled.load(std::sync::atomic::Ordering::SeqCst);
            tokio::select! {
                frame = ws.next(), if !stalled => {
                    let Some(Ok(Message::Text(frame))) = frame else { break };
                    if shared.blackhole.load(std::sync::atomic::Ordering::SeqCst) {
                        continue;
                    }
                    let frame: Value = serde_json::from_str(frame.as_str()).unwrap();
                    if frame["type"] == "ack" {
                        let acked = frame["seq"].as_u64().unwrap();
                        inflight.retain(|(seq, _)| *seq > acked);
                        continue;
                    }
                    if frame["type"] == "signal" && frame["kind"] == "session_close" {
                        let sid = frame["session_id"].as_str().unwrap().to_owned();
                        shared.seen.lock().closes.push(sid);
                        shared.session_closed.notify_one();
                        continue;
                    }
                    if frame["type"] != "data" || frame["dest_id"] != shared.origin_node.as_str() {
                        continue;
                    }
                    assert_eq!(frame["source_id"], node.as_str());
                    let sid = frame["session_id"].as_str().unwrap().to_owned();
                    let bytes = URL_SAFE_NO_PAD.decode(frame["ciphertext_b64"].as_str().unwrap()).unwrap();
                    assert_eq!(frame["byte_len"].as_u64(), Some(bytes.len() as u64));
                    let session = sessions.entry(sid.clone()).or_insert_with(|| {
                        let mode = mode2::classify_first_frame(&bytes);
                        shared.seen.lock().sessions.push((sid.clone(), node.clone(), mode));
                        match mode {
                            FirstFrame::Pairing => Session::Pairing,
                            FirstFrame::Ik => Session::Ik(spawn_origin_ik(&shared, &sid, &out_tx)),
                            FirstFrame::Discard => Session::Discarded,
                        }
                    });
                    match session {
                        Session::Pairing => {
                            shared.seen.lock().pairing_frames += 1;
                            let ctx = PairingCtx {
                                session_id: sid.clone(),
                                joiner_node: node.clone(),
                                origin_node: shared.origin_node.clone(),
                            };
                            let reply = (shared.pairing.lock())(&ctx, &bytes);
                            let _ = out_tx.send((sid, reply));
                        }
                        Session::Ik(pipe) => {
                            let _ = pipe.write_all(&bytes).await;
                        }
                        Session::Discarded => {}
                    }
                }
                Some(out) = out_rx.recv() => queued.push_back(out),
            }
        }
    }

    /// The origin's IK responder for one session; its output goes back to the joiner as data frames.
    fn spawn_origin_ik(
        shared: &Arc<Shared>,
        session_id: &str,
        out_tx: &mpsc::UnboundedSender<(String, Vec<u8>)>,
    ) -> WriteHalf<DuplexStream> {
        let (relay_side, origin_io) = tokio::io::duplex(1 << 16);
        let (mut from_origin, to_origin) = tokio::io::split(relay_side);
        let (sid, out_tx, ik_tx) = (session_id.to_owned(), out_tx.clone(), shared.ik_tx.clone());
        let streams = shared.ik_streams.lock().clone();
        let keys = StaticKeypair::from_private(Zeroizing::new(shared.origin_noise_private));
        tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            while let Ok(n) = from_origin.read(&mut buf).await {
                if n == 0 || out_tx.send((sid.clone(), buf[..n].to_vec())).is_err() {
                    break;
                }
            }
        });
        let sid = session_id.to_owned();
        tokio::spawn(async move {
            if let Ok((mut stream, session)) = noise::respond(origin_io, &keys).await {
                let _ = ik_tx.send((sid, session));
                if let Some(streams) = streams {
                    let _ = streams.send(stream);
                    return;
                }
                let mut sink = [0u8; 64];
                while matches!(stream.read(&mut sink).await, Ok(n) if n > 0) {}
            }
        });
        to_origin
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use akort_mesh::canon::{ForwardedCommandFields, SpkiRotationFields};
    use akort_mesh::tls::LeafIdentity;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_rustls::TlsAcceptor;

    use super::*;

    const ENV: &str = "env-origin";

    fn origin_key() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32])
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    fn leaf() -> LeafIdentity {
        tls::generate_leaf(&["localhost".to_owned()]).unwrap()
    }

    fn record(
        seq: u64,
        current: &[u8; 32],
        not_after: u64,
        next: Option<(&[u8; 32], u64)>,
    ) -> (Vec<u8>, Vec<u8>) {
        let msg = canon::spki_rotation(&SpkiRotationFields {
            env_id: ENV,
            rotation_seq: seq,
            current_spki: current,
            current_not_after_ms: not_after,
            next_spki: next.map(|(n, _)| n.as_slice()),
            next_not_before_ms: next.map_or(0, |(_, t)| t),
            issued_at_ms: now_ms() + seq,
        });
        (
            msg.as_bytes().to_vec(),
            canon::sign(&origin_key(), &msg).to_vec(),
        )
    }

    fn pins(rec: (Vec<u8>, Vec<u8>)) -> MeshPins {
        MeshPins {
            env_id: ENV.to_owned(),
            origin_ed25519_pub: origin_key().verifying_key().to_bytes(),
            rotation_record: rec.0,
            rotation_signature: rec.1,
        }
    }

    /// Loopback pinned-TLS listener reporting each accepted connection's exporter.
    async fn tls_server(leaf: &LeafIdentity) -> (String, mpsc::UnboundedReceiver<[u8; 32]>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let authority = format!("localhost:{}", listener.local_addr().unwrap().port());
        let acceptor = TlsAcceptor::from(tls::server_config(leaf, &[tls::ALPN_H2]).unwrap());
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((tcp, _)) = listener.accept().await {
                if let Ok(stream) = acceptor.accept(tcp).await {
                    let _ = tx.send(tls::tls_exporter(stream.get_ref().1).unwrap());
                    held.push(stream);
                }
            }
        });
        (authority, rx)
    }

    #[tokio::test]
    async fn pinned_tls_connects_and_exporter_matches_server() {
        let a = leaf();
        let (authority, mut exporters) = tls_server(&a).await;
        let policy = pins(record(1, &a.spki_sha256, now_ms() + 60_000, None))
            .rotation_policy()
            .unwrap();
        let (_stream, binding) = tls_connect(&authority, policy, system_clock())
            .await
            .unwrap();
        assert_eq!(
            binding,
            ChannelBinding::TlsExporter(exporters.recv().await.unwrap())
        );
        assert_eq!(binding.destination_hash(), None);
    }

    #[tokio::test]
    async fn grpc_tls_channel_records_binding_and_wrong_spki_fails_closed() {
        let (a, stranger) = (leaf(), leaf());
        let p = pins(record(1, &a.spki_sha256, now_ms() + 60_000, None));
        let (authority, mut exporters) = tls_server(&a).await;
        let (_channel, link) = connect_grpc_tls(&authority, &p).await.unwrap();
        assert_eq!(
            link.binding(),
            Some(ChannelBinding::TlsExporter(exporters.recv().await.unwrap()))
        );
        assert_eq!(link.rotation().unwrap().rotation_seq(), Some(1));

        let wrong = tls_server_dropping(&stranger).await;
        assert!(matches!(
            connect_grpc_tls(&wrong, &p).await,
            Err(MeshError::SpkiPinMismatch)
        ));
        assert!(matches!(
            tls_connect(&wrong, p.rotation_policy().unwrap(), system_clock()).await,
            Err(MeshError::SpkiPinMismatch)
        ));
    }

    #[tokio::test]
    async fn rollover_announce_switch_finalize_over_real_handshakes() {
        let (a, b) = (leaf(), leaf());
        let ((at_a, _), (at_b, _)) = (tls_server(&a).await, tls_server(&b).await);
        let now = now_ms();
        let policy = pins(record(
            1,
            &a.spki_sha256,
            now + 60_000,
            Some((&b.spki_sha256, now - 1_000)),
        ))
        .rotation_policy()
        .unwrap();
        tls_connect(&at_a, policy.clone(), system_clock())
            .await
            .unwrap();
        tls_connect(&at_b, policy.clone(), system_clock())
            .await
            .unwrap();

        let (bytes, sig) = record(2, &b.spki_sha256, now + 60_000, None);
        assert_eq!(policy.install(&bytes, &sig).unwrap(), 2);
        tls_connect(&at_b, policy.clone(), system_clock())
            .await
            .unwrap();
        assert!(matches!(
            tls_connect(&at_a, policy, system_clock()).await,
            Err(MeshError::SpkiPinMismatch)
        ));
    }

    #[tokio::test]
    async fn client_that_missed_finalize_rejects_a_at_its_exact_deadline() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let (a, b) = (leaf(), leaf());
        let ((at_a, _), (at_b, _)) = (tls_server(&a).await, tls_server(&b).await);
        let deadline = 2_000_000_000_000u64;
        let policy = pins(record(
            1,
            &a.spki_sha256,
            deadline,
            Some((&b.spki_sha256, deadline - 60_000)),
        ))
        .rotation_policy()
        .unwrap();
        let time = Arc::new(AtomicU64::new(deadline - 1));
        let reading = time.clone();
        let clock: ClockMs = Arc::new(move || reading.load(Ordering::SeqCst));

        tls_connect(&at_a, policy.clone(), clock.clone())
            .await
            .expect("A is covered 1 ms before its deadline");
        time.store(deadline, Ordering::SeqCst);
        for authority in [&at_a, &at_b] {
            assert!(matches!(
                tls_connect(authority, policy.clone(), clock.clone()).await,
                Err(MeshError::SpkiPinMismatch)
            ));
        }
    }

    #[test]
    fn device_keys_round_trip_and_reject_malformed_bytes() {
        let keys = DeviceKeys::generate().unwrap();
        let restored = DeviceKeys::from_bytes(&keys.to_bytes()[..]).unwrap();
        assert_eq!(restored, keys);
        assert_eq!(restored.noise().private, keys.noise().private);
        assert_ne!(keys, DeviceKeys::generate().unwrap());
        let mut bad = *keys.to_bytes();
        bad[0] = 9;
        assert!(DeviceKeys::from_bytes(&bad).is_err());
        assert!(DeviceKeys::from_bytes(&bad[..64]).is_err());
        assert!(!format!("{keys:?}").contains(&format!("{:?}", keys.signing.as_bytes())));
    }

    fn fwd_fields(expires_at_ms: u64) -> ForwardedCommandFields<'static> {
        ForwardedCommandFields {
            device_id: "dev-1",
            principal_id: "owner",
            target_env_id: "env-dest",
            method: "/akort.v1.CommandService/StartThread",
            payload: b"payload",
            client_request_id: "req-1",
            owner_epoch: 3,
            dispatch_fence: 4,
            operation_scope: "write",
            expires_at_ms,
        }
    }

    #[test]
    fn forwarded_command_signature_verifies_and_expiry_window_is_enforced() {
        let keys = DeviceKeys::generate().unwrap();
        let now = 1_000_000;
        let env =
            sign_forwarded_fields(&keys, &fwd_fields(now + MAX_SIGNED_TTL_MS), None, now).unwrap();
        let expires_at_ms = canon::timestamp_ms(env.expires_at.as_ref().unwrap()).unwrap();
        let message = canon::forwarded_command(&ForwardedCommandFields {
            device_id: &env.device_id,
            principal_id: &env.principal_id,
            target_env_id: &env.target_env_id,
            method: &env.method,
            payload: &env.command_payload,
            client_request_id: &env.client_request_id,
            owner_epoch: env.owner_epoch,
            dispatch_fence: env.dispatch_fence,
            operation_scope: &env.operation_scope,
            expires_at_ms,
        });
        canon::verify(&keys.ed25519_public(), &message, &env.device_ed25519_sig).unwrap();
        assert_eq!(env.canonical_command_sha256, canon::sha256(b"payload"));
        let other = DeviceKeys::generate().unwrap();
        assert!(canon::verify(&other.ed25519_public(), &message, &env.device_ed25519_sig).is_err());

        for bad in [now, now - 1, now + MAX_SIGNED_TTL_MS + 1] {
            assert!(matches!(
                sign_forwarded_fields(&keys, &fwd_fields(bad), None, now),
                Err(MeshError::ExpiryWindow)
            ));
        }
    }

    #[test]
    fn signers_reject_methods_that_are_not_full_grpc_paths() {
        let keys = DeviceKeys::generate().unwrap();
        let now = 1_000_000;
        let scope = crate::subscribe_scope_digest(&v1::SubscribeRequest {
            collection: "threads".into(),
            ..Default::default()
        });
        let digest = [5u8; 32];
        for bad in [
            "StartThread",
            "ForwardedCommandEnvelope",
            "/akort.v1.CommandService",
            "/akort.v1.CommandService/",
            "/akort.v1./StartThread",
            "/akort.v1.Command Service/StartThread",
            "/akort.v1.CommandService/StartThread/x",
            "/other.v1.CommandService/StartThread",
            "",
        ] {
            let mut fields = fwd_fields(now + 1_000);
            fields.method = bad;
            assert!(
                matches!(
                    sign_forwarded_fields(&keys, &fields, None, now),
                    Err(MeshError::MethodPath(_))
                ),
                "{bad}"
            );
            let proof = canon::DeviceReadProofFields {
                device_id: "dev-1",
                principal_id: "owner",
                destination_env_id: "env-dest",
                method: bad,
                request_sha256: &digest,
                subscription_id: None,
                interest_scope_digest: &scope,
                channel_binding_hash: &digest,
                read_nonce: &[1u8; 16],
                issued_at_ms: now,
                expires_at_ms: now + 1_000,
            };
            assert!(
                matches!(
                    sign_read_proof(&keys, &proof, now),
                    Err(MeshError::MethodPath(_))
                ),
                "{bad}"
            );
        }
        let ok = canon::DeviceReadProofFields {
            method: canon::SYNC_EVENTS_METHOD,
            device_id: "dev-1",
            principal_id: "owner",
            destination_env_id: "env-dest",
            request_sha256: &digest,
            subscription_id: None,
            interest_scope_digest: &scope,
            channel_binding_hash: &digest,
            read_nonce: &[1u8; 16],
            issued_at_ms: now,
            expires_at_ms: now + 1_000,
        };
        sign_read_proof(&keys, &ok, now).unwrap();
        let mut fields = fwd_fields(now + 1_000);
        fields.method = "/akort.v1.EnvironmentService/AnswerRequest";
        sign_forwarded_fields(&keys, &fields, None, now).unwrap();
    }

    #[test]
    fn read_proof_signature_verifies_and_expiry_window_is_enforced() {
        let keys = DeviceKeys::generate().unwrap();
        let now = 2_000_000;
        let request = [5u8; 32];
        let scope = crate::subscribe_scope_digest(&v1::SubscribeRequest {
            collection: "threads".into(),
            ..Default::default()
        });
        let binding = ChannelBinding::TlsExporter([9u8; 32]).gateway_hash();
        let fields = |expires_at_ms| canon::DeviceReadProofFields {
            device_id: "dev-1",
            principal_id: "owner",
            destination_env_id: "env-dest",
            method: canon::SYNC_EVENTS_METHOD,
            request_sha256: &request,
            subscription_id: Some("sub-1"),
            interest_scope_digest: &scope,
            channel_binding_hash: &binding,
            read_nonce: &[1u8; 16],
            issued_at_ms: now,
            expires_at_ms,
        };
        let proof = sign_read_proof(&keys, &fields(now + 60_000), now).unwrap();
        let message = canon::device_read_proof(&canon::DeviceReadProofFields {
            device_id: &proof.device_id,
            principal_id: &proof.principal_id,
            destination_env_id: &proof.destination_env_id,
            method: &proof.method,
            request_sha256: &proof.request_sha256.as_slice().try_into().unwrap(),
            subscription_id: proof.subscription_id.as_deref(),
            interest_scope_digest: &proof.interest_scope_digest.as_slice().try_into().unwrap(),
            channel_binding_hash: &proof.channel_binding_hash.as_slice().try_into().unwrap(),
            read_nonce: &proof.read_nonce,
            issued_at_ms: canon::timestamp_ms(proof.issued_at.as_ref().unwrap()).unwrap(),
            expires_at_ms: canon::timestamp_ms(proof.expires_at.as_ref().unwrap()).unwrap(),
        });
        canon::verify(&keys.ed25519_public(), &message, &proof.device_ed25519_sig).unwrap();
        for bad in [now, now + MAX_SIGNED_TTL_MS + 1] {
            assert!(matches!(
                sign_read_proof(&keys, &fields(bad), now),
                Err(MeshError::ExpiryWindow)
            ));
        }
    }

    #[tokio::test]
    async fn mode2_dialer_runs_ik_and_binds_the_handshake_hash() {
        let device = DeviceKeys::generate().unwrap();
        let origin = StaticKeypair::generate().unwrap();
        let (client_io, origin_io) = tokio::io::duplex(1 << 16);
        let (dialed, responded) = tokio::join!(
            dial_noise(client_io, &device, &origin.public),
            noise::respond(origin_io, &origin)
        );
        let (mut client, binding) = dialed.unwrap();
        let (mut server, session) = responded.unwrap();
        assert_eq!(binding, ChannelBinding::Noise(session.handshake_hash.0));
        assert_eq!(session.remote_static, device.noise_public());
        assert_eq!(
            binding.destination_hash(),
            Some(canon::h_cd(DestinationBinding::NoiseHandshake(
                &session.handshake_hash.0
            )))
        );

        client.write_all(b"PRI * HTTP/2.0").await.unwrap();
        client.flush().await.unwrap();
        let mut got = [0u8; 14];
        server.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"PRI * HTTP/2.0");

        let impostor = StaticKeypair::generate().unwrap();
        let (client_io, origin_io) = tokio::io::duplex(1 << 16);
        let (dialed, responded) = tokio::join!(
            dial_noise(client_io, &device, &origin.public),
            noise::respond(origin_io, &impostor)
        );
        assert!(dialed.is_err() || responded.is_err());
    }

    #[tokio::test]
    async fn pairing_channel_pins_a_qr_spki_or_observes_the_typed_leaf() {
        let (a, stranger) = (leaf(), leaf());
        let (at_a, mut exporters) = tls_server(&a).await;
        let (_channel, link) = connect_pairing(&at_a, Some(a.spki_sha256)).await.unwrap();
        let seen = link.connection().unwrap();
        assert_eq!(seen.spki_sha256, Some(a.spki_sha256));
        assert_eq!(
            seen.binding,
            ChannelBinding::TlsExporter(exporters.recv().await.unwrap())
        );
        assert!(link.rotation().is_none() && link.origin().is_none());

        assert!(matches!(
            connect_pairing(&at_a, Some(stranger.spki_sha256)).await,
            Err(MeshError::SpkiPinMismatch)
        ));

        let (_channel, observed) = connect_pairing(&at_a, None).await.unwrap();
        assert_eq!(observed.observed_spki(), Some(a.spki_sha256));
        let (at_stranger, _) = tls_server(&stranger).await;
        let (_channel, observed) = connect_pairing(&at_stranger, None).await.unwrap();
        assert_eq!(observed.observed_spki(), Some(stranger.spki_sha256));
    }

    #[tokio::test]
    async fn paired_channel_records_its_leaf_and_origin_pin() {
        let a = leaf();
        let p = pins(record(1, &a.spki_sha256, now_ms() + 60_000, None));
        let (authority, _) = tls_server(&a).await;
        let (_channel, link) = connect_grpc_tls(&authority, &p).await.unwrap();
        assert_eq!(link.observed_spki(), Some(a.spki_sha256));
        let origin = link.origin().unwrap();
        assert_eq!(origin.env_id, ENV);
        assert_eq!(origin.ed25519_pub, p.origin_ed25519_pub);
    }

    #[tokio::test]
    async fn coord_reconnect_runs_fresh_ik_on_a_new_session_and_node_key() {
        let origin = StaticKeypair::generate().unwrap();
        let fake =
            fake_coord::FakeCoord::start(*origin.private, Box::new(|_, _| unreachable!())).await;
        let device = Arc::new(DeviceKeys::generate().unwrap());
        let peer = CoordPeer {
            environment_id: ENV.into(),
            origin_node_pub: fake.origin_node_pub,
            origin_noise_pub: origin.public,
            device: crate::DeviceSigner::new(device.clone(), "phone", "owner", ENV),
        };
        let tunnel_url = mode2::tunnel_url(&fake.url).unwrap();
        let mut dials = Vec::new();
        let link = MeshLink::default();
        assert_eq!(link.handshake_hash(), None, "no connection yet");
        for _ in 0..2 {
            let (_stream, binding) = coord_dial(&tunnel_url, &peer, Some(fake.tls.clone()))
                .await
                .unwrap();
            // What the channel's connector does after every (re)dial.
            link.set(binding, None);
            let (session_id, session) = fake.next_ik().await;
            assert_eq!(binding, ChannelBinding::Noise(session.handshake_hash.0));
            assert_eq!(
                link.handshake_hash(),
                Some(session.handshake_hash.0),
                "the link names the newest session"
            );
            assert_eq!(session.remote_static, device.noise_public());
            dials.push((session_id, binding));
        }
        assert_ne!(dials[0].0, dials[1].0);
        assert_ne!(dials[0].1, dials[1].1);
        let tls_link = MeshLink::default();
        tls_link.set(ChannelBinding::TlsExporter([7; 32]), None);
        assert_eq!(tls_link.handshake_hash(), None, "TLS links have no IK hash");
        let seen = fake.seen.lock();
        assert_eq!(seen.hellos.len(), 2);
        assert_ne!(seen.hellos[0], seen.hellos[1]);
        assert!(
            !seen
                .hellos
                .contains(&node_id_from_pub(&device.ed25519_public()))
        );
        assert!(
            seen.sessions
                .iter()
                .all(|(_, _, mode)| *mode == mode2::FirstFrame::Ik)
        );
    }

    async fn tls_server_dropping(leaf: &LeafIdentity) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let authority = format!("localhost:{}", listener.local_addr().unwrap().port());
        let acceptor = TlsAcceptor::from(tls::server_config(leaf, &[tls::ALPN_H2]).unwrap());
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let _ = acceptor.accept(tcp).await;
            }
        });
        authority
    }

    #[tokio::test]
    async fn link_pins_track_newest_rotation_and_reconnect_rejection_is_spki_mismatch() {
        assert_eq!(
            ClientError::from(MeshError::SpkiPinMismatch),
            ClientError::SpkiPinMismatch
        );
        let (a, b) = (leaf(), leaf());
        let now = now_ms();
        let p = pins(record(1, &a.spki_sha256, now + 60_000, None));
        let authority = tls_server_dropping(&a).await;
        let (channel, link) = connect_grpc_tls(&authority, &p).await.unwrap();
        assert_eq!(link.pins(), Some(p.clone()));

        let finalize = record(2, &b.spki_sha256, now + 60_000, None);
        link.install_rotation(&finalize.0, &finalize.1).unwrap();
        link.install_rotation(&p.rotation_record, &p.rotation_signature)
            .unwrap();
        assert!(link.install_rotation(&finalize.0, &[0; 64]).is_err());
        let stored = link.pins().unwrap();
        assert_eq!(stored.rotation_record, finalize.0);
        assert_eq!(stored.rotation_policy().unwrap().rotation_seq(), Some(2));

        let mut errors = Vec::new();
        for _ in 0..3 {
            let status =
                v1::environment_service_client::EnvironmentServiceClient::new(channel.clone())
                    .get_host_pins(v1::GetHostPinsRequest::default())
                    .await
                    .unwrap_err();
            errors.push(status_error(status));
        }
        assert!(errors.contains(&ClientError::SpkiPinMismatch), "{errors:?}");
    }

    /// A leaf for `localhost` issued by a fresh private CA, and a client config trusting only that CA.
    fn private_ca() -> (LeafIdentity, Arc<rustls::ClientConfig>) {
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let leaf = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
            .unwrap()
            .signed_by(&leaf_key, &rcgen::Issuer::new(ca_params, &ca_key))
            .unwrap();
        let cert_der = leaf.der().to_vec();
        let identity = LeafIdentity {
            spki_sha256: tls::spki_sha256(&cert_der).unwrap(),
            cert_der,
            key_der: Zeroizing::new(leaf_key.serialize_der()),
        };
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();
        let config = rustls::ClientConfig::builder_with_provider(tls::crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        (identity, Arc::new(config))
    }

    #[tokio::test]
    async fn private_ca_relay_works_only_with_the_callers_tls_config() {
        let (leaf, ca_tls) = private_ca();
        let origin = StaticKeypair::generate().unwrap();
        let fake = fake_coord::FakeCoord::start_with_leaf(
            *origin.private,
            Box::new(|_, _| unreachable!()),
            leaf,
        )
        .await;
        let handle = canon::rendezvous_handle("ABCDEFGH");
        fake.put_rendezvous(&handle, b"wrapped".to_vec());
        let url = mode2::rendezvous_url(&fake.url, &handle).unwrap();
        assert!(matches!(
            fetch_rendezvous(&url, None).await,
            Err(MeshError::Io(_))
        ));
        assert_eq!(
            fetch_rendezvous(&url, Some(ca_tls.clone())).await.unwrap(),
            b"wrapped"
        );

        let peer = CoordPeer {
            environment_id: ENV.into(),
            origin_node_pub: fake.origin_node_pub,
            origin_noise_pub: origin.public,
            device: crate::DeviceSigner::new(
                Arc::new(DeviceKeys::generate().unwrap()),
                "phone",
                "owner",
                ENV,
            ),
        };
        let tunnel_url = mode2::tunnel_url(&fake.url).unwrap();
        assert!(connect_coord(&tunnel_url, &peer).await.is_err());
        assert!(fake.seen.lock().hellos.is_empty());
        let mut h2_only = (*ca_tls).clone();
        h2_only.alpn_protocols = vec![b"h2".to_vec()];
        let (_channel, link) = connect_coord_with_tls(&tunnel_url, &peer, Arc::new(h2_only))
            .await
            .expect("an h2-offering config still dials the HTTP/1.1 relay");
        let (_, session) = fake.next_ik().await;
        assert_eq!(
            link.binding(),
            Some(ChannelBinding::Noise(session.handshake_hash.0))
        );
        assert_eq!(link.handshake_hash(), Some(session.handshake_hash.0));

        // G5: the same trust reaches the normal client through `BackendMode::Coord`.
        let mode = |tls| crate::BackendMode::Coord {
            tunnel_url: tunnel_url.clone(),
            peer: Some(peer.clone()),
            tls,
        };
        assert!(crate::connect_with_auth(mode(None), None).await.is_err());
        let connected = crate::connect_with_auth(mode(Some(crate::RelayTls(ca_tls))), None)
            .await
            .expect("a Coord backend with the private CA dials the relay");
        assert!(connected.shadow.is_none());
        let (_, session) = fake.next_ik().await;
        assert_eq!(
            connected.mesh_handshake_hash(),
            Some(session.handshake_hash.0)
        );
    }

    fn bound_pause(device_id: &str, owner_epoch: u64) -> crate::Command {
        crate::Command::PauseTree(v1::PauseTreeRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: "req-1".into(),
                device_id: device_id.into(),
                target: Some(v1::Target {
                    environment_id: "env-dest".into(),
                    mission_id: Some("mission-1".into()),
                    owner_epoch,
                    ..Default::default()
                }),
                ..Default::default()
            }),
        })
    }

    /// Mirrors the destination's `forward::decode`: digest, decode under the signed method, meta bound to the envelope.
    #[test]
    fn typed_forward_satisfies_the_destination_decode_and_meta_checks() {
        let keys = Arc::new(DeviceKeys::generate().unwrap());
        let signer = crate::DeviceSigner::new(keys.clone(), "dev-1", "owner", "env-home");
        let command = bound_pause("dev-1", 3);
        let now = 1_000_000;
        let options = ForwardOptions {
            operation_scope: "write",
            dispatch_fence: 2,
            expires_at_ms: now + 60_000,
        };
        let env = sign_forwarded_command(&signer, &command, options, now).unwrap();

        assert_eq!(
            env.canonical_command_sha256,
            canon::sha256(&env.command_payload)
        );
        assert_eq!(env.method, command.grpc_path());
        let decoded = crate::Command::decode(command.method(), &env.command_payload).unwrap();
        assert_eq!(decoded, command);
        let meta = decoded.meta().unwrap();
        let target = meta.target.as_ref().unwrap();
        assert_eq!(meta.client_request_id, env.client_request_id);
        assert_eq!(meta.device_id, env.device_id);
        assert_eq!(target.environment_id, env.target_env_id);
        assert_eq!(target.owner_epoch, env.owner_epoch);
        assert_eq!(env.meta.as_ref().unwrap().target.as_ref(), Some(target));
        assert_eq!((env.owner_epoch, env.dispatch_fence), (3, 2));
        let message = canon::forwarded_command(&canon::ForwardedCommandFields {
            device_id: &env.device_id,
            principal_id: &env.principal_id,
            target_env_id: &env.target_env_id,
            method: &env.method,
            payload: &env.command_payload,
            client_request_id: &env.client_request_id,
            owner_epoch: env.owner_epoch,
            dispatch_fence: env.dispatch_fence,
            operation_scope: &env.operation_scope,
            expires_at_ms: canon::timestamp_ms(env.expires_at.as_ref().unwrap()).unwrap(),
        });
        canon::verify(&keys.ed25519_public(), &message, &env.device_ed25519_sig).unwrap();

        for refused in [
            bound_pause("another-device", 3),
            crate::Command::PauseTree(v1::PauseTreeRequest::default()),
            crate::Command::SetAccountStatus(v1::SetAccountStatusRequest::default()),
        ] {
            assert!(matches!(
                sign_forwarded_command(&signer, &refused, options, now),
                Err(MeshError::Forward(_))
            ));
        }
    }

    /// A host that completes TLS but never answers `GetHostPins` cannot stall a pinned dial: recovery is bounded.
    #[tokio::test]
    async fn recovery_against_a_silent_host_is_bounded_and_fails_closed() {
        let (a, stranger) = (leaf(), leaf());
        let p = pins(record(1, &a.spki_sha256, now_ms() + 60_000, None));
        let (authority, _) = tls_server(&a).await;
        let (_channel, link) = connect_grpc_tls(&authority, &p).await.unwrap();
        let (silent, _) = tls_server(&stranger).await;
        let dialed = pinned_dial(
            &silent,
            link.rotation().unwrap().clone(),
            &link,
            system_clock(),
            Duration::from_millis(200),
        )
        .await;
        assert!(matches!(dialed, Err(MeshError::SpkiPinMismatch)));
        assert_eq!(link.rotation().unwrap().rotation_seq(), Some(1));
    }

    /// A minimal h2 host that answers `GetHostPins` with `served` (gRPC framing and trailers) on every connection.
    async fn grpc_pins_server(leaf: &LeafIdentity, served: v1::HostPins) -> String {
        use http_body_util::StreamBody;
        use hyper::body::Frame;
        use prost::Message;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let authority = format!("localhost:{}", listener.local_addr().unwrap().port());
        let acceptor = TlsAcceptor::from(tls::server_config(leaf, &[tls::ALPN_H2]).unwrap());
        let body = v1::GetHostPinsResponse { pins: Some(served) }.encode_to_vec();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let (acceptor, body) = (acceptor.clone(), body.clone());
                tokio::spawn(async move {
                    let Ok(stream) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let service = hyper::service::service_fn(move |_request| {
                        let mut framed = vec![0u8];
                        framed.extend_from_slice(&(body.len() as u32).to_be_bytes());
                        framed.extend_from_slice(&body);
                        let mut trailers = hyper::HeaderMap::new();
                        trailers.insert("grpc-status", "0".parse().unwrap());
                        let frames = futures_util::stream::iter([
                            Ok::<_, std::convert::Infallible>(Frame::data(Bytes::from(framed))),
                            Ok(Frame::trailers(trailers)),
                        ]);
                        let response = hyper::Response::builder()
                            .header("content-type", "application/grpc")
                            .body(StreamBody::new(frames))
                            .unwrap();
                        async move { Ok::<_, std::convert::Infallible>(response) }
                    });
                    let _ = hyper::server::conn::http2::Builder::new(
                        hyper_util::rt::TokioExecutor::new(),
                    )
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
                });
            }
        });
        authority
    }

    fn signed_host_pins(
        key: &SigningKey,
        seq: u64,
        current: &[u8; 32],
        not_after: u64,
    ) -> v1::HostPins {
        let issued = now_ms() + seq;
        let rotation = SpkiRotationFields {
            env_id: ENV,
            rotation_seq: seq,
            current_spki: current,
            current_not_after_ms: not_after,
            next_spki: None,
            next_not_before_ms: 0,
            issued_at_ms: issued,
        };
        let rotation_sig = canon::sign(key, &canon::spki_rotation(&rotation));
        let origin_pub = origin_key().verifying_key().to_bytes();
        let (noise, sealing) = ([8u8; 32], [9u8; 32]);
        let message = canon::host_pins(&canon::HostPinsFields {
            env_id: ENV,
            ed25519_pub: &origin_pub,
            noise_x25519_pub: &noise,
            sealing_x25519_pub: &sealing,
            origin_direct_spki: current,
            spki_rotation: rotation,
            spki_rotation_sig: &rotation_sig,
            issued_at_ms: issued,
        });
        v1::HostPins {
            env_id: ENV.into(),
            ed25519_pub: origin_pub.to_vec(),
            noise_x25519_pub: noise.to_vec(),
            sealing_x25519_pub: sealing.to_vec(),
            origin_direct_spki: current.to_vec(),
            spki_rotation: Some(v1::SpkiRotationRecord {
                env_id: ENV.into(),
                rotation_seq: seq,
                current_spki: current.to_vec(),
                current_not_after_ms: not_after,
                next_spki: None,
                next_not_before_ms: 0,
                issued_at_ms: issued,
                origin_ed25519_sig: rotation_sig.to_vec(),
            }),
            issued_at_ms: issued,
            origin_ed25519_sig: canon::sign(key, &message).to_vec(),
        }
    }

    /// P2b, S1 authenticated recovery: a host that rotated to B while this client still pins A is accepted
    /// only via a record the pinned origin signed, newer than the stored one, and covering B.
    #[tokio::test]
    async fn authenticated_recovery_installs_only_a_newer_signed_record_covering_the_presented_key()
    {
        let (a, b) = (leaf(), leaf());
        let now = now_ms();
        let stored = pins(record(1, &a.spki_sha256, now + 60_000, None));
        let good = grpc_pins_server(
            &b,
            signed_host_pins(&origin_key(), 2, &b.spki_sha256, now + 60_000),
        )
        .await;
        let (_channel, link) = connect_grpc_tls(&good, &stored)
            .await
            .expect("a covering newer record recovers the pin");
        assert_eq!(
            link.pins()
                .unwrap()
                .rotation_policy()
                .unwrap()
                .rotation_seq(),
            Some(2)
        );
        assert_eq!(link.observed_spki(), Some(b.spki_sha256));

        let stranger = SigningKey::from_bytes(&[9u8; 32]);
        for (name, served) in [
            (
                "forged",
                signed_host_pins(&stranger, 2, &b.spki_sha256, now + 60_000),
            ),
            (
                "not newer",
                signed_host_pins(&origin_key(), 1, &b.spki_sha256, now + 60_000),
            ),
            (
                "covers another key",
                signed_host_pins(&origin_key(), 2, &leaf().spki_sha256, now + 60_000),
            ),
        ] {
            let host = grpc_pins_server(&b, served).await;
            assert!(
                matches!(
                    connect_grpc_tls(&host, &stored).await,
                    Err(MeshError::SpkiPinMismatch)
                ),
                "{name}"
            );
        }
    }

    /// P2a: a proof is signed only while the link still holds the connection its stream rides on.
    #[tokio::test]
    async fn a_real_reconnect_stops_proofs_for_the_old_stream() {
        use tokio_stream::StreamExt;
        use tokio_stream::wrappers::ReceiverStream;

        let a = leaf();
        let p = pins(record(1, &a.spki_sha256, now_ms() + 60_000, None));
        let authority = tls_server_dropping(&a).await;
        let (channel, link) = connect_grpc_tls(&authority, &p).await.unwrap();
        let (first, _) = link.current().unwrap();
        for _ in 0..8 {
            if link.current().unwrap().0 != first {
                break;
            }
            let _ = v1::environment_service_client::EnvironmentServiceClient::new(channel.clone())
                .get_host_pins(v1::GetHostPinsRequest::default())
                .await;
        }
        let (second, _) = link.current().unwrap();
        assert_ne!(second, first, "tonic reconnected and the link moved on");

        let signer = crate::DeviceSigner::new(
            Arc::new(DeviceKeys::generate().unwrap()),
            "phone",
            "owner",
            ENV,
        );
        let subscribe = || v1::ClientFrame {
            frame: Some(v1::client_frame::Frame::Subscribe(v1::SubscribeRequest {
                interest_id: "home".into(),
                collection: "threads".into(),
                ..Default::default()
            })),
        };
        let unused: crate::grpc::ChallengeIssuer =
            Arc::new(|_| Box::pin(async { Err(ClientError::Transport("unused".into())) }));
        for (generation, proved) in [(first, false), (second, true)] {
            let (tx, rx) = mpsc::channel(1);
            let (mut out, mut errors) = crate::grpc::prove_outbound(
                signer.clone(),
                Some(link.clone()),
                Some(generation),
                unused.clone(),
                ReceiverStream::new(rx),
            );
            tx.send(subscribe()).await.unwrap();
            drop(tx);
            if proved {
                assert!(out.next().await.is_some());
            } else {
                assert!(
                    out.next().await.is_none(),
                    "nothing is proved on the old stream"
                );
                assert!(matches!(
                    errors.next().await,
                    Some(Err(ClientError::Transport(_)))
                ));
            }
        }
    }

    /// S4 Noise side: frames are acked only through the last record that authenticated. A corrupted
    /// record is never acked, and it poisons the session.
    #[tokio::test]
    async fn corrupted_noise_record_is_never_acked_and_ends_the_session() {
        let (pipe_end, relay) = tokio::io::duplex(1 << 16);
        let pipe = TunnelPipe {
            inner: pipe_end,
            consumed: Arc::default(),
            processed: Arc::default(),
            progress: Arc::default(),
        };
        let processed = pipe.processed.clone();
        let (origin_io, bridge) = tokio::io::duplex(1 << 16);
        let origin = StaticKeypair::generate().unwrap();
        let origin_pub = origin.public;
        let responder = tokio::spawn(async move { noise::respond(origin_io, &origin).await });
        let client = tokio::spawn(async move {
            let device = DeviceKeys::generate().unwrap();
            dial_noise(pipe, &device, &origin_pub).await.unwrap().0
        });
        let (mut relay_rx, mut relay_tx) = tokio::io::split(relay);
        let (mut bridge_rx, mut bridge_tx) = tokio::io::split(bridge);
        tokio::spawn(async move { tokio::io::copy(&mut relay_rx, &mut bridge_tx).await });

        let (mut framer, mut ledger, mut seq) = (RecordFramer::default(), AckLedger::default(), 0);
        let mut forward =
            async |bytes: Vec<u8>, framer: &mut RecordFramer, ledger: &mut AckLedger| {
                seq += 1;
                framer.push(&bytes);
                ledger.delivered(seq, bytes.len() as u64);
                relay_tx.write_all(&bytes).await.unwrap();
                seq
            };
        let record = async |rx: &mut tokio::io::ReadHalf<DuplexStream>| {
            let mut header = [0u8; 2];
            rx.read_exact(&mut header).await.unwrap();
            let mut body = vec![0u8; usize::from(u16::from_be_bytes(header))];
            rx.read_exact(&mut body).await.unwrap();
            [header.to_vec(), body].concat()
        };

        let msg2 = record(&mut bridge_rx).await;
        let msg2_seq = forward(msg2, &mut framer, &mut ledger).await;
        let mut client = client.await.unwrap();
        let mut origin = responder.await.unwrap().unwrap().0;
        let (got_ok, ok_read) = tokio::sync::oneshot::channel();
        let reader = tokio::spawn(async move {
            let mut first = [0u8; 2];
            client.read_exact(&mut first).await.unwrap();
            got_ok.send(()).unwrap();
            let second = client.read(&mut [0u8; 16]).await;
            (first, second, client.read(&mut [0u8; 1]).await.is_err())
        });

        origin.write_all(b"ok").await.unwrap();
        origin.flush().await.unwrap();
        let ok = record(&mut bridge_rx).await;
        let ok_seq = forward(ok, &mut framer, &mut ledger).await;
        // Deliver the forged record only after "ok" was read, so the next read re-enters the pipe.
        ok_read.await.unwrap();
        origin.write_all(b"forged").await.unwrap();
        origin.flush().await.unwrap();
        let mut bad = record(&mut bridge_rx).await;
        *bad.last_mut().unwrap() ^= 1;
        let bad_seq = forward(bad, &mut framer, &mut ledger).await;

        let (first, second, poisoned) = reader.await.unwrap();
        assert_eq!(&first, b"ok");
        assert!(second.is_err(), "the corrupted record fails AEAD");
        assert!(poisoned, "and the session stays dead");
        let authenticated =
            framer.authenticated(processed.load(std::sync::atomic::Ordering::SeqCst));
        assert!(msg2_seq < ok_seq && ok_seq < bad_seq);
        assert_eq!(
            ledger.ready(authenticated),
            Some(ok_seq),
            "acks stop at the last good record"
        );
        ledger.acked(ok_seq);
        tokio::task::yield_now().await;
        let after = processed.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            ledger.ready(framer.authenticated(after)),
            None,
            "the poisoned session never reads past the forged record, so it is never acked"
        );
    }

    /// The origin end of a Mode 2 IK session as a tonic server transport.
    struct OriginIo(NoiseStream<DuplexStream>);

    impl tonic::transport::server::Connected for OriginIo {
        type ConnectInfo = ();
        fn connect_info(&self) -> Self::ConnectInfo {}
    }

    impl AsyncRead for OriginIo {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for OriginIo {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            std::pin::Pin::new(&mut self.0).poll_write(cx, buf)
        }
        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::pin::Pin::new(&mut self.0).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
        }
    }

    /// Streams `deltas` frames, every third one ~96 KiB so the h2 windows must be returned over the pipe.
    struct Deltas(usize);

    #[tonic::async_trait]
    impl v1::event_stream_service_server::EventStreamService for Deltas {
        type SyncEventsStream =
            tokio_stream::wrappers::ReceiverStream<Result<v1::ServerFrame, tonic::Status>>;

        async fn sync_events(
            &self,
            _request: tonic::Request<tonic::Streaming<v1::ClientFrame>>,
        ) -> Result<tonic::Response<Self::SyncEventsStream>, tonic::Status> {
            let (tx, rx) = mpsc::channel(4);
            let count = self.0;
            tokio::spawn(async move {
                for cursor in 1..=count as u64 {
                    let interest_id = if cursor % 3 == 0 {
                        "x".repeat(96 * 1024)
                    } else {
                        format!("interest-{cursor}")
                    };
                    let frame = v1::ServerFrame {
                        frame: Some(v1::server_frame::Frame::Delta(v1::DeltaFrame {
                            cursor,
                            interest_id,
                            ..Default::default()
                        })),
                    };
                    if tx.send(Ok(frame)).await.is_err() {
                        return;
                    }
                }
                // Keep the stream open like a live subscription.
                std::future::pending::<()>().await;
            });
            Ok(tonic::Response::new(
                tokio_stream::wrappers::ReceiverStream::new(rx),
            ))
        }
    }

    /// Regression for the Mode 2 `SyncEvents` stall: a server stream over the Coord channel delivers every
    /// delta, including ones larger than the h2 flow-control windows, through the authenticated-ack pump.
    #[tokio::test]
    async fn mode2_server_stream_delivers_every_delta() {
        const DELTAS: usize = 9;
        let (_fake, channel, _link) = deltas_over_coord(DELTAS).await;
        let (_outbound, rx) = mpsc::channel::<v1::ClientFrame>(1);
        let mut inbound = v1::event_stream_service_client::EventStreamServiceClient::new(channel)
            .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
            .await
            .expect("stream opens")
            .into_inner();
        for cursor in 1..=DELTAS as u64 {
            let frame = tokio::time::timeout(Duration::from_secs(10), inbound.message())
                .await
                .unwrap_or_else(|_| panic!("stalled before delta {cursor}"))
                .unwrap()
                .unwrap();
            let Some(v1::server_frame::Frame::Delta(delta)) = frame.frame else {
                panic!("expected a delta");
            };
            assert_eq!(delta.cursor, cursor);
        }
    }

    /// `shutdown` ends the live Mode 2 session over the real channel: the stream fails, the relay sees the
    /// session close, and a further RPC fails without the connector redialing.
    #[tokio::test]
    async fn shutdown_ends_the_mode2_session_and_refuses_a_redial() {
        use crate::AkortClient;
        let (fake, channel, link) = deltas_over_coord(1).await;
        let transport =
            crate::GrpcTransport::from_channel(channel.clone(), "coord+test".into(), None, link);
        let mut client =
            v1::event_stream_service_client::EventStreamServiceClient::new(channel.clone());
        let (_outbound, rx) = mpsc::channel::<v1::ClientFrame>(1);
        let mut inbound = client
            .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
            .await
            .expect("stream opens")
            .into_inner();
        inbound.message().await.unwrap().expect("one delta");
        let session_id = fake.seen.lock().sessions[0].0.clone();

        transport.shutdown();
        let ended = tokio::time::timeout(Duration::from_secs(10), inbound.message())
            .await
            .expect("the stream ends instead of hanging");
        assert!(!matches!(ended, Ok(Some(_))), "{ended:?}");
        tokio::time::timeout(Duration::from_secs(10), fake.session_closed.notified())
            .await
            .expect("the relay saw the client end the session");

        let (_outbound, rx) = mpsc::channel::<v1::ClientFrame>(1);
        let call = tokio::time::timeout(
            Duration::from_secs(10),
            client.sync_events(tokio_stream::wrappers::ReceiverStream::new(rx)),
        )
        .await
        .expect("a call on a shut-down channel fails fast");
        assert!(call.is_err());
        let seen = fake.seen.lock();
        assert_eq!(seen.hellos.len(), 1, "nothing redialed the relay");
        assert_eq!(seen.sessions.len(), 1, "and no second session started");
        assert_eq!(seen.closes, [session_id]);
    }

    /// A wedged relay stops reading its socket; the pump's writes back up. Returns the pump task, the local
    /// end of its pipe, and its close signal, once a write to the pipe no longer completes.
    async fn pump_into_a_wedged_relay(
        bound: Duration,
    ) -> (tokio::task::JoinHandle<()>, DuplexStream, CloseSignal) {
        let fake = fake_coord::FakeCoord::start(
            *StaticKeypair::generate().unwrap().private,
            Box::new(|_, _| unreachable!()),
        )
        .await;
        let tunnel = TunnelClient::connect(TunnelConfig {
            url: mode2::tunnel_url(&fake.url).unwrap(),
            environment_id: ENV.into(),
            node_signing_key: fresh_node_key(),
            tls: Some(relay_tls(&fake.tls)),
        })
        .await
        .unwrap();
        fake.stall(true);
        let (mut local, relay_side) = tokio::io::duplex(TUNNEL_PIPE_BYTES);
        let closed = CloseSignal::default();
        let pump = tokio::spawn(pump_tunnel(
            tunnel,
            relay_side,
            PumpSession {
                session_id: "session".into(),
                dest_node: "dest".into(),
                processed: Arc::default(),
                progress: Arc::default(),
                closed: closed.clone(),
                bound,
            },
        ));
        let chunk = vec![7u8; TUNNEL_CHUNK_BYTES];
        while tokio::time::timeout(Duration::from_millis(300), local.write_all(&chunk))
            .await
            .is_ok()
        {}
        // Keep the relay alive for the test's duration.
        tokio::spawn(async move {
            let _fake = fake;
            std::future::pending::<()>().await;
        });
        (pump, local, closed)
    }

    /// A write the relay never accepts must not trap the pump outside its shutdown path.
    #[tokio::test]
    async fn shutdown_ends_a_pump_stuck_writing_to_a_wedged_relay_within_the_bound() {
        let bound = Duration::from_millis(300);
        let (pump, _local, closed) = pump_into_a_wedged_relay(bound).await;
        let started = std::time::Instant::now();
        closed.close();
        tokio::time::timeout(bound * 2 + Duration::from_secs(1), pump)
            .await
            .expect("the pump ends within the final-flush bound")
            .unwrap();
        // Without cancellation the stuck write would first run out its own bound, then the flush its bound
        // (about 2x). Close cancels the write at once, so only the single final-flush bound remains.
        assert!(
            started.elapsed() < bound * 3 / 2,
            "close cancelled the stuck write: {:?}",
            started.elapsed()
        );
    }

    /// Even with no local shutdown, a relay that never takes a write ends the session after one bound.
    #[tokio::test]
    async fn a_pump_gives_up_on_a_relay_that_never_takes_a_write() {
        let bound = Duration::from_millis(300);
        let (pump, _local, _closed) = pump_into_a_wedged_relay(bound).await;
        tokio::time::timeout(bound * 4 + Duration::from_secs(1), pump)
            .await
            .expect("a stalled step and the final flush are each bounded")
            .unwrap();
    }

    /// A Mode 2 channel to a fake origin that streams `deltas` deltas and then stays open.
    async fn deltas_over_coord(deltas: usize) -> (fake_coord::FakeCoord, Channel, MeshLink) {
        deltas_over_coord_with(deltas, Keepalive::MESH).await
    }

    async fn deltas_over_coord_with(
        deltas: usize,
        keepalive: Keepalive,
    ) -> (fake_coord::FakeCoord, Channel, MeshLink) {
        let origin = StaticKeypair::generate().unwrap();
        let fake =
            fake_coord::FakeCoord::start(*origin.private, Box::new(|_, _| unreachable!())).await;
        let streams = fake.serve_ik();
        tokio::spawn(async move {
            let incoming = tokio_stream::StreamExt::map(
                tokio_stream::wrappers::UnboundedReceiverStream::new(streams),
                |stream| Ok::<_, io::Error>(OriginIo(stream)),
            );
            tonic::transport::Server::builder()
                .add_service(
                    v1::event_stream_service_server::EventStreamServiceServer::new(Deltas(deltas)),
                )
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });
        let peer = CoordPeer {
            environment_id: ENV.into(),
            origin_node_pub: fake.origin_node_pub,
            origin_noise_pub: origin.public,
            device: crate::DeviceSigner::new(
                Arc::new(DeviceKeys::generate().unwrap()),
                "phone",
                "owner",
                ENV,
            ),
        };
        let tunnel_url = mode2::tunnel_url(&fake.url).unwrap();
        let (channel, link) =
            coord_channel_with(&tunnel_url, &peer, Some(relay_tls(&fake.tls)), keepalive)
                .await
                .unwrap();
        (fake, channel, link)
    }

    /// A relay path that goes dark without closing: the keepalive fails the in-flight stream within its
    /// bound, and the next call on the same channel redials with a fresh IK session.
    #[tokio::test]
    async fn a_silently_dead_mode2_path_fails_calls_within_the_keepalive_and_redials() {
        let keepalive = Keepalive {
            interval: Duration::from_millis(200),
            timeout: Duration::from_millis(500),
        };
        let (fake, channel, link) = deltas_over_coord_with(1, keepalive).await;
        let (_, first) = fake.next_ik().await;
        assert_eq!(link.handshake_hash(), Some(first.handshake_hash.0));
        let mut client = v1::event_stream_service_client::EventStreamServiceClient::new(channel);
        let (_outbound, rx) = mpsc::channel::<v1::ClientFrame>(1);
        let mut inbound = client
            .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
            .await
            .expect("stream opens")
            .into_inner();
        inbound.message().await.unwrap().expect("one delta");

        fake.blackhole(true);
        let started = std::time::Instant::now();
        let dead = tokio::time::timeout(Duration::from_secs(10), inbound.message())
            .await
            .expect("the keepalive ends the stream instead of leaving it hanging");
        assert!(!matches!(dead, Ok(Some(_))), "{dead:?}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );

        fake.blackhole(false);
        let (_outbound, rx) = mpsc::channel::<v1::ClientFrame>(1);
        let mut again = tokio::time::timeout(
            Duration::from_secs(10),
            client.sync_events(tokio_stream::wrappers::ReceiverStream::new(rx)),
        )
        .await
        .expect("the next call redials")
        .expect("and succeeds on the same channel")
        .into_inner();
        again
            .message()
            .await
            .unwrap()
            .expect("a delta on the new session");
        let (_, second) = fake.next_ik().await;
        assert_ne!(first.handshake_hash.0, second.handshake_hash.0);
        assert_eq!(link.handshake_hash(), Some(second.handshake_hash.0));
    }

    #[test]
    fn record_framer_finds_boundaries_across_arbitrary_chunks() {
        let mut framer = RecordFramer::default();
        let stream = [&[0u8, 3, 1, 2, 3][..], &[0, 1, 9], &[0, 0], &[0, 2, 7, 7]].concat();
        for chunk in stream.chunks(2) {
            framer.push(chunk);
        }
        assert_eq!(framer.authenticated(4), 0, "the first record is incomplete");
        assert_eq!(framer.authenticated(5), 5);
        assert_eq!(framer.authenticated(9), 8);
        assert_eq!(
            framer.authenticated(10),
            10,
            "an empty record is a boundary too"
        );
        assert_eq!(framer.authenticated(13), 10);
        assert_eq!(framer.authenticated(14), 14);
    }

    /// P2c: a tunnel frame is acked only once every session byte up to it is consumed; discards wait behind it.
    #[test]
    fn tunnel_acks_wait_for_the_noise_session_to_consume_each_frame() {
        let mut ledger = AckLedger::default();
        ledger.delivered(1, 96);
        ledger.delivered(2, 0);
        ledger.delivered(3, 40);
        assert_eq!(ledger.ready(0), None);
        assert_eq!(ledger.ready(95), None, "frame 1 is not fully consumed");
        assert_eq!(
            ledger.ready(96),
            Some(2),
            "frame 1 and the discarded frame 2"
        );
        assert_eq!(
            ledger.ready(120),
            Some(2),
            "an ack that was cancelled before it reached the relay is still owed"
        );
        ledger.acked(2);
        assert_eq!(ledger.ready(120), None, "a sent ack is settled");
        assert_eq!(ledger.ready(136), Some(3));
        ledger.acked(3);
        ledger.delivered(4, 0);
        assert_eq!(
            ledger.ready(136),
            Some(4),
            "a discard behind nothing acks at once"
        );
        ledger.acked(4);
        assert_eq!(ledger.ready(136), None);
    }
}
