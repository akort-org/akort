//! S1 mesh listener (T4): one listener, ALPN `akort-mesh/1` → Noise IK → h2, live-pin checks, `ConnCtx`.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use akort_mesh::noise::{self, NoiseSession};
use akort_mesh::tls;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tokio_stream::wrappers::ReceiverStream;

use super::host_keys::HostKeys;
use super::{ChannelBinding, ConnCtx, Locality, MeshRuntime, Transport, connection_actor};
use crate::daemon::AkortDaemon;
use crate::error::DaemonError;

pub const ALPN_MESH: &[u8] = tls::ALPN_MESH;
pub const ALPN_H2: &[u8] = tls::ALPN_H2;
/// Bounds TLS plus IK per connection; the Noise handshake has no timeout of its own.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PENDING_HANDSHAKES: usize = 256;
/// h2 keepalive for one mesh channel; a silent peer is torn down within `interval + timeout`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeshKeepalive {
    pub interval: Duration,
    pub timeout: Duration,
}

impl MeshKeepalive {
    /// The shared mesh liveness pair, used on every dialed and accepted daemon channel.
    pub const PRODUCTION: Self = Self {
        interval: akort_mesh::liveness::H2_KEEPALIVE_INTERVAL,
        timeout: akort_mesh::liveness::H2_KEEPALIVE_TIMEOUT,
    };

    pub const fn silent_peer_bound(self) -> Duration {
        self.interval.saturating_add(self.timeout)
    }
}

/// The tonic server every mesh listener serves on.
pub fn mesh_server() -> tonic::transport::Server {
    mesh_server_with(MeshKeepalive::PRODUCTION)
}

pub fn mesh_server_with(keepalive: MeshKeepalive) -> tonic::transport::Server {
    tonic::transport::Server::builder()
        .http2_keepalive_interval(Some(keepalive.interval))
        .http2_keepalive_timeout(Some(keepalive.timeout))
}

/// The endpoint every dialed mesh channel connects through.
pub fn mesh_endpoint() -> tonic::transport::Endpoint {
    mesh_endpoint_with(MeshKeepalive::PRODUCTION)
}

pub fn mesh_endpoint_with(keepalive: MeshKeepalive) -> tonic::transport::Endpoint {
    // The URI only names the h2 authority; the bytes flow over the pinned session.
    tonic::transport::Endpoint::from_static("http://akort-mesh.invalid")
        .http2_keep_alive_interval(keepalive.interval)
        .keep_alive_timeout(keepalive.timeout)
        .keep_alive_while_idle(true)
}

#[derive(Debug, Clone)]
pub struct ListenerConfig {
    pub addr: SocketAddr,
    pub tls: bool,
}

/// Rejects plaintext on a non-loopback address (`InsecureListener`) before binding.
pub fn check_listener(config: &ListenerConfig) -> Result<(), DaemonError> {
    if config.tls || config.addr.ip().to_canonical().is_loopback() {
        Ok(())
    } else {
        Err(DaemonError::InsecureListener(config.addr))
    }
}

/// Accepts connections until shutdown, building one `ConnCtx` per connection.
pub async fn serve(daemon: Arc<AkortDaemon>, config: ListenerConfig) -> Result<(), DaemonError> {
    serve_with_shutdown(daemon, config, std::future::pending()).await
}

pub async fn serve_with_shutdown(
    daemon: Arc<AkortDaemon>,
    config: ListenerConfig,
    shutdown: impl Future<Output = ()> + Send,
) -> Result<(), DaemonError> {
    check_listener(&config)?;
    let listener = TcpListener::bind(config.addr).await?;
    if config.tls {
        serve_tls_listener_with_shutdown(daemon, listener, shutdown).await
    } else {
        crate::server::serve_with_shutdown(listener, daemon, shutdown).await
    }
}

/// Serves pinned TLS on a bound listener: ALPN `h2` gets an exporter binding, `akort-mesh/1` runs IK first.
pub async fn serve_tls_listener_with_shutdown(
    daemon: Arc<AkortDaemon>,
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send,
) -> Result<(), DaemonError> {
    let mut live = LiveAcceptor::default();
    live.current(daemon.mesh())?;
    let (tx, rx) = mpsc::channel::<Result<MeshIo, io::Error>>(64);
    let accept = tokio::spawn(accept_loop(listener, live, daemon.mesh().clone(), tx));
    let served = crate::router_with(mesh_server(), daemon)
        .serve_with_incoming_shutdown(ReceiverStream::new(rx), shutdown)
        .await;
    accept.abort();
    served?;
    Ok(())
}

pub fn acceptor(keys: &HostKeys) -> Result<TlsAcceptor, DaemonError> {
    let config = tls::server_config(&keys.tls_leaf, &[ALPN_H2, ALPN_MESH])
        .map_err(|error| DaemonError::Invalid(format!("tls server config: {error}")))?;
    Ok(TlsAcceptor::from(config))
}

/// Follows `host_keys()`: a leaf Switch rebuilds the acceptor for new handshakes only; live sessions keep theirs.
#[derive(Default)]
struct LiveAcceptor {
    cached: Option<([u8; 32], TlsAcceptor)>,
}

impl LiveAcceptor {
    fn current(
        &mut self,
        runtime: &MeshRuntime,
    ) -> Result<(Arc<HostKeys>, TlsAcceptor), DaemonError> {
        let keys = runtime
            .host_keys()
            .ok_or_else(|| DaemonError::Invalid("TLS listener needs installed host keys".into()))?;
        let spki = keys.tls_leaf.spki_sha256;
        let acceptor = match &self.cached {
            Some((cached, acceptor)) if *cached == spki => acceptor.clone(),
            _ => {
                let acceptor = acceptor(&keys)?;
                self.cached = Some((spki, acceptor.clone()));
                acceptor
            }
        };
        Ok((keys, acceptor))
    }
}

async fn accept_loop(
    listener: TcpListener,
    mut live: LiveAcceptor,
    runtime: MeshRuntime,
    tx: mpsc::Sender<Result<MeshIo, io::Error>>,
) {
    let mut pending = JoinSet::new();
    loop {
        tokio::select! {
            () = tx.closed() => return,
            Some(done) = pending.join_next(), if !pending.is_empty() => {
                if let Ok(Some(io)) = done && tx.send(Ok(io)).await.is_err() {
                    return;
                }
            }
            accepted = listener.accept(), if pending.len() < MAX_PENDING_HANDSHAKES => match accepted {
                Ok((tcp, remote)) => {
                    let (keys, acceptor) = match live.current(&runtime) {
                        Ok(current) => current,
                        Err(error) => {
                            tracing::warn!(%error, "mesh listener has no usable leaf");
                            continue;
                        }
                    };
                    let runtime = runtime.clone();
                    pending.spawn(async move {
                        match accept_connection(tcp, &acceptor, &keys, &runtime).await {
                            Ok(io) => Some(io),
                            Err(error) => {
                                tracing::info!(%remote, %error, "mesh connection refused");
                                None
                            }
                        }
                    });
                }
                Err(error) => tracing::warn!(%error, "mesh listener accept failed"),
            },
        }
    }
}

/// TLS, ALPN demux and (for `akort-mesh/1`) IK plus live-pin admission, all under [`HANDSHAKE_TIMEOUT`].
pub async fn accept_connection(
    tcp: TcpStream,
    acceptor: &TlsAcceptor,
    keys: &HostKeys,
    runtime: &MeshRuntime,
) -> Result<MeshIo, DaemonError> {
    let remote_addr = tcp.peer_addr().ok();
    let handshake = async {
        let tls = acceptor.accept(tcp).await?;
        let conn = tls.get_ref().1;
        match conn.alpn_protocol() {
            Some(ALPN_H2) => {
                let exporter = tls::tls_exporter(conn)
                    .map_err(|error| DaemonError::MeshHandshake(error.to_string()))?;
                let ctx = ConnCtx {
                    locality: Locality::Remote,
                    transport: Transport::Tls,
                    binding: ChannelBinding::TlsExporter(exporter),
                    mesh_peer: None,
                    device_static: None,
                };
                Ok(MeshIo::new(tls, ctx))
            }
            Some(ALPN_MESH) => {
                let mut admitted = None;
                let (stream, session) = noise::respond_checked(tls, &keys.noise, |remote| {
                    admitted = Some(precheck_ik(runtime, remote, Transport::MeshNoise)?);
                    Ok(())
                })
                .await
                .map_err(|error| match error {
                    noise::RespondError::Refused(refused) => refused,
                    noise::RespondError::Noise(error) => {
                        DaemonError::MeshHandshake(error.to_string())
                    }
                })?;
                let admission = admitted.ok_or_else(unpinned)?;
                Ok(MeshIo::admitted(
                    stream,
                    runtime,
                    bind_ik(runtime, admission, &session),
                ))
            }
            _ => Err(DaemonError::MeshHandshake(
                "client offered no supported ALPN".into(),
            )),
        }
    };
    let io: MeshIo = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake)
        .await
        .map_err(|_| DaemonError::MeshHandshake("handshake timed out".into()))??;
    Ok(io.with_remote_addr(remote_addr))
}

/// A verified IK session: its `ConnCtx` and the authz epoch subscribed before the liveness check.
#[derive(Debug)]
pub struct IkAdmission {
    pub ctx: ConnCtx,
    authz: watch::Receiver<u64>,
}

/// The final IK admission, run after msg1 and right before msg2: the authz epoch is subscribed
/// before the liveness check, so a revocation landing after it still kills the session.
pub fn precheck_ik(
    runtime: &MeshRuntime,
    remote: &[u8; 32],
    transport: Transport,
) -> Result<IkAdmission, DaemonError> {
    admit(
        runtime,
        ik_ctx(runtime, remote, transport, ChannelBinding::Noise([0; 32]))?,
    )
}

/// Completes a [`precheck_ik`] admission with the finished handshake's binding.
pub fn bind_ik(
    runtime: &MeshRuntime,
    mut admission: IkAdmission,
    session: &NoiseSession,
) -> IkAdmission {
    admission.ctx.binding = ChannelBinding::Noise(session.handshake_hash.0);
    runtime.peer_router().peer_connected(&admission.ctx);
    admission
}

/// The remote static must resolve to a live pin (`MeshNoise`), or to exactly one live pin or device (`CoordNoise`).
pub fn admit_ik(
    runtime: &MeshRuntime,
    session: &NoiseSession,
    transport: Transport,
) -> Result<IkAdmission, DaemonError> {
    precheck_ik(runtime, &session.remote_static, transport)
        .map(|admission| bind_ik(runtime, admission, session))
}

fn ik_ctx(
    runtime: &MeshRuntime,
    remote: &[u8; 32],
    transport: Transport,
    binding: ChannelBinding,
) -> Result<ConnCtx, DaemonError> {
    let (mesh_peer, device_static) = match transport {
        Transport::MeshNoise => (
            Some(runtime.peer_by_static(remote).ok_or_else(unpinned)?),
            None,
        ),
        // A static claimed by both a pin and any device grant (even revoked) is refused, never merged.
        Transport::CoordNoise => match (
            runtime.peer_by_static(remote),
            runtime.device_by_static(remote).is_some(),
        ) {
            (Some(peer), false) => (Some(peer), None),
            (None, true) => (None, Some(*remote)),
            _ => return Err(unpinned()),
        },
        other => {
            return Err(DaemonError::MeshHandshake(format!(
                "{other:?} is not a Noise transport"
            )));
        }
    };
    Ok(ConnCtx {
        locality: Locality::Remote,
        transport,
        binding,
        mesh_peer,
        device_static,
    })
}

/// Subscribes to the identity's authz epoch, then requires it to be live; accept and dial paths share this.
pub fn admit(runtime: &MeshRuntime, ctx: ConnCtx) -> Result<IkAdmission, DaemonError> {
    let device_id = match (&ctx.mesh_peer, ctx.device_static) {
        (Some(peer), None) => peer.device_id(),
        (None, Some(device_static)) => runtime
            .device_by_static(&device_static)
            .ok_or_else(unpinned)?
            .device_id
            .clone(),
        _ => return Err(unpinned()),
    };
    let authz = runtime.subscribe_authz(&device_id);
    if !is_live(runtime, &ctx) {
        return Err(unpinned());
    }
    Ok(IkAdmission { ctx, authz })
}

fn unpinned() -> DaemonError {
    DaemonError::MeshHandshake("remote static is not pinned".into())
}

fn is_live(runtime: &MeshRuntime, ctx: &ConnCtx) -> bool {
    matches!(connection_actor(runtime, ctx), Some(Ok(_)))
}

trait Duplex: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Duplex for T {}

type Revoked = Pin<Box<dyn Future<Output = ()> + Send>>;

/// One accepted or dialed connection carrying its `ConnCtx`; tonic inserts it as a request extension.
pub struct MeshIo {
    inner: Box<dyn Duplex>,
    ctx: ConnCtx,
    remote_addr: Option<SocketAddr>,
    revoked: Option<Revoked>,
    dead: bool,
}

impl MeshIo {
    pub fn new<S>(inner: S, ctx: ConnCtx) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self {
            inner: Box::new(inner),
            ctx,
            remote_addr: None,
            revoked: None,
            dead: false,
        }
    }

    /// An admitted session whose I/O fails, waking any parked reader, once its identity stops being live.
    pub fn admitted<S>(inner: S, runtime: &MeshRuntime, admission: IkAdmission) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let runtime = runtime.clone();
        let IkAdmission { ctx, mut authz } = admission;
        let mut io = Self::new(inner, ctx.clone());
        io.revoked = Some(Box::pin(async move {
            loop {
                if authz.changed().await.is_err() {
                    return std::future::pending().await;
                }
                if !is_live(&runtime, &ctx) {
                    return;
                }
            }
        }));
        io
    }

    pub fn ctx(&self) -> &ConnCtx {
        &self.ctx
    }

    /// The accepted socket's peer; tonic cannot see it through this wrapper, so it rides in [`MeshConnectInfo`].
    pub fn with_remote_addr(mut self, remote_addr: Option<SocketAddr>) -> Self {
        self.remote_addr = remote_addr;
        self
    }

    fn check_revoked(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        if !self.dead
            && let Some(revoked) = self.revoked.as_mut()
            && revoked.as_mut().poll(cx).is_ready()
        {
            self.dead = true;
            self.revoked = None;
        }
        if self.dead {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "mesh static revoked",
            ));
        }
        Ok(())
    }
}

impl AsyncRead for MeshIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.check_revoked(cx)?;
        Pin::new(&mut *self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for MeshIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.check_revoked(cx)?;
        Pin::new(&mut *self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.check_revoked(cx)?;
        Pin::new(&mut *self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_shutdown(cx)
    }
}

/// What tonic attaches to every request on a TLS or Noise connection: its `ConnCtx` and real peer.
#[derive(Debug, Clone)]
pub struct MeshConnectInfo {
    pub ctx: ConnCtx,
    pub remote_addr: Option<SocketAddr>,
}

impl tonic::transport::server::Connected for MeshIo {
    type ConnectInfo = MeshConnectInfo;

    fn connect_info(&self) -> MeshConnectInfo {
        MeshConnectInfo {
            ctx: self.ctx.clone(),
            remote_addr: self.remote_addr,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use akort_mesh::noise::StaticKeypair;
    use akort_mesh::tls::SpkiPolicy;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::TlsConnector;

    use super::*;
    use crate::mesh::{MeshEffect, PeerPin, clock};

    #[derive(Debug)]
    pub(crate) struct FixedSpki(pub [u8; 32]);

    impl SpkiPolicy for FixedSpki {
        fn accepts(&self, spki_sha256: &[u8; 32], _now_ms: u64) -> bool {
            *spki_sha256 == self.0
        }
    }

    pub(crate) fn pin(runtime: &MeshRuntime, env_id: &str, noise_static: [u8; 32]) {
        runtime.apply_all(std::iter::once(MeshEffect::Pin(PeerPin {
            env_id: env_id.into(),
            ed25519_pub: [1; 32],
            noise_x25519_pub: noise_static,
            sealing_x25519_pub: [3; 32],
            revoked: false,
        })));
    }

    struct Host {
        keys: Arc<HostKeys>,
        runtime: MeshRuntime,
        listener: TcpListener,
        addr: SocketAddr,
    }

    async fn host() -> Host {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        Host {
            keys: Arc::new(HostKeys::generate().expect("keys")),
            runtime: MeshRuntime::new(Arc::new(clock::FakeBootClock::new(0))),
            listener,
            addr,
        }
    }

    impl Host {
        async fn accept_one(&self) -> Result<MeshIo, DaemonError> {
            let (tcp, _) = self.listener.accept().await.expect("accept");
            accept_connection(
                tcp,
                &acceptor(&self.keys).expect("acceptor"),
                &self.keys,
                &self.runtime,
            )
            .await
        }
    }

    async fn client_tls(
        host: &Host,
        alpn: &[&[u8]],
    ) -> io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
        let policy = Arc::new(FixedSpki(host.keys.tls_leaf.spki_sha256));
        let config = tls::pinned_client_config(policy, alpn).expect("client config");
        let tcp = TcpStream::connect(host.addr).await?;
        let name = rustls::pki_types::ServerName::try_from("akortd").expect("name");
        TlsConnector::from(config).connect(name, tcp).await
    }

    #[test]
    fn plaintext_is_refused_off_loopback_and_tls_is_allowed_anywhere() {
        let config = |addr: &str, tls: bool| ListenerConfig {
            addr: addr.parse().expect("addr"),
            tls,
        };
        assert!(check_listener(&config("127.0.0.1:0", false)).is_ok());
        assert!(check_listener(&config("[::1]:0", false)).is_ok());
        for addr in [
            "0.0.0.0:443",
            "192.168.1.5:443",
            "[::]:443",
            "[::ffff:10.0.0.1]:443",
        ] {
            assert!(matches!(
                check_listener(&config(addr, false)),
                Err(DaemonError::InsecureListener(_))
            ));
            assert!(check_listener(&config(addr, true)).is_ok());
        }
    }

    #[tokio::test]
    async fn h2_alpn_binds_the_tls_exporter() {
        let host = host().await;
        let (server, client) = tokio::join!(host.accept_one(), client_tls(&host, &[ALPN_H2]));
        let (server, client) = (server.expect("server"), client.expect("client"));
        let exporter = tls::tls_exporter(client.get_ref().1).expect("exporter");
        assert_eq!(server.ctx().transport, Transport::Tls);
        assert_eq!(server.ctx().locality, Locality::Remote);
        assert_eq!(server.ctx().binding, ChannelBinding::TlsExporter(exporter));
        assert_eq!(server.ctx().mesh_peer, None);
        let info = tonic::transport::server::Connected::connect_info(&server);
        assert_eq!(
            info.remote_addr,
            Some(client.get_ref().0.local_addr().expect("client addr")),
            "a TLS connection carries its real peer address"
        );
    }

    /// Over a real TLS h2 connection the owner token is judged remote: no `InProcess` fallback.
    #[tokio::test]
    async fn an_owner_token_over_tls_h2_is_refused_like_a_remote_owner() {
        use bytes::Bytes;
        use http_body_util::{BodyExt, Full};
        use hyper_util::rt::{TokioExecutor, TokioIo};
        use prost::Message;

        let dir = std::env::temp_dir().join(format!(
            "akort-tls-owner-{}",
            &uuid::Uuid::now_v7().simple().to_string()[..12]
        ));
        let daemon = AkortDaemon::open(crate::DaemonConfig::new(&dir)).expect("open");
        let keys = daemon.mesh().host_keys().expect("host keys");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(serve_tls_listener_with_shutdown(
            daemon.clone(),
            listener,
            std::future::pending(),
        ));
        let policy = Arc::new(FixedSpki(keys.tls_leaf.spki_sha256));
        let config = tls::pinned_client_config(policy, &[ALPN_H2]).expect("client config");
        let name = rustls::pki_types::ServerName::try_from("akortd").expect("name");
        let tcp = TcpStream::connect(addr).await.expect("tcp");
        let stream = TlsConnector::from(config)
            .connect(name, tcp)
            .await
            .expect("tls");
        let (mut sender, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
                .await
                .expect("h2");
        tokio::spawn(conn);

        let message = crate::v1::ListMissionsRequest::default().encode_to_vec();
        let mut frame = vec![0u8];
        frame.extend_from_slice(&(message.len() as u32).to_be_bytes());
        frame.extend_from_slice(&message);
        let request = http::Request::post("http://akortd/akort.v1.MissionService/ListMissions")
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .header(
                crate::server::CREDENTIAL_HEADER,
                daemon.owner_session_token(),
            )
            .body(Full::new(Bytes::from(frame)))
            .expect("request");
        let response = sender.send_request(request).await.expect("response");
        let header_status = response.headers().get("grpc-status").cloned();
        let trailers = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .trailers()
            .cloned();
        let status = header_status
            .or_else(|| trailers.and_then(|t| t.get("grpc-status").cloned()))
            .expect("grpc-status");
        let code = tonic::Code::from_bytes(status.as_bytes());
        assert_eq!(
            code,
            tonic::Code::Unauthenticated,
            "a delegated read must not accept the owner token over TLS"
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_or_unknown_alpn_is_refused() {
        let host = host().await;
        for alpn in [&[][..], &[&b"http/1.1"[..]][..]] {
            let (server, _client) = tokio::join!(host.accept_one(), client_tls(&host, alpn));
            assert!(server.is_err(), "{alpn:?}");
        }
    }

    #[tokio::test]
    async fn mesh_alpn_admits_only_a_live_pinned_static_with_noise_binding() {
        let host = host().await;
        let peer = StaticKeypair::generate().expect("peer");
        let dial = || async {
            let tls = client_tls(&host, &[ALPN_MESH]).await.expect("tls");
            noise::initiate(tls, &peer, &host.keys.noise.public).await
        };
        let (server, _client) = tokio::join!(host.accept_one(), dial());
        assert!(
            matches!(server, Err(DaemonError::MeshHandshake(_))),
            "unpinned"
        );

        pin(&host.runtime, "env-b", peer.public);
        let (server, client) = tokio::join!(host.accept_one(), dial());
        let (server, (_, session)) = (server.expect("admitted"), client.expect("client"));
        let ctx = server.ctx();
        assert_eq!(ctx.transport, Transport::MeshNoise);
        assert_eq!(ctx.binding, ChannelBinding::Noise(session.handshake_hash.0));
        assert_eq!(
            ctx.mesh_peer.as_ref().map(|p| p.env_id.as_str()),
            Some("env-b")
        );
        assert_eq!(ctx.device_static, None);
        assert!(is_live(&host.runtime, ctx));
    }

    #[tokio::test]
    async fn revoking_the_pin_aborts_an_open_session() {
        let host = host().await;
        let peer = StaticKeypair::generate().expect("peer");
        pin(&host.runtime, "env-b", peer.public);
        let dial = async {
            let tls = client_tls(&host, &[ALPN_MESH]).await.expect("tls");
            noise::initiate(tls, &peer, &host.keys.noise.public).await
        };
        let (server, client) = tokio::join!(host.accept_one(), dial);
        let (mut server, (mut client, _)) = (server.expect("server"), client.expect("client"));
        client.write_all(b"ping").await.expect("write");
        client.flush().await.expect("flush");
        let mut buf = [0u8; 4];
        server.read_exact(&mut buf).await.expect("read");
        assert_eq!(&buf, b"ping");

        let read = tokio::spawn(async move {
            let mut buf = [0u8; 1];
            server.read(&mut buf).await
        });
        host.runtime
            .apply_all(std::iter::once(MeshEffect::PeerRevoked("env-b".into())));
        let error = tokio::time::timeout(Duration::from_secs(5), read)
            .await
            .expect("revoke wakes the reader")
            .expect("join")
            .expect_err("revoked");
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
    }

    #[tokio::test]
    async fn coord_noise_admits_live_devices_only() {
        let runtime = MeshRuntime::new(Arc::new(clock::FakeBootClock::new(0)));
        let session = NoiseSession {
            remote_static: [2; 32],
            handshake_hash: noise::HandshakeHash([7; 32]),
        };
        assert!(admit_ik(&runtime, &session, Transport::CoordNoise).is_err());
        assert!(admit_ik(&runtime, &session, Transport::Tls).is_err());
        let grant = crate::mesh::DeviceGrant {
            device_id: "phone".into(),
            principal_id: "owner".into(),
            ed25519_pub: [1; 32],
            x25519_pub: [2; 32],
            scopes: crate::mesh::ScopeSet::of(&[crate::mesh::Scope::Read]),
            revoked: false,
        };
        runtime.apply_all(std::iter::once(MeshEffect::Grant(grant)));
        let admitted = admit_ik(&runtime, &session, Transport::CoordNoise).expect("device");
        assert_eq!(admitted.ctx.device_static, Some([2; 32]));
        assert_eq!(admitted.ctx.binding, ChannelBinding::Noise([7; 32]));
        assert!(
            admit_ik(&runtime, &session, Transport::MeshNoise).is_err(),
            "a device static is not a peer pin"
        );
        runtime.apply_all(std::iter::once(MeshEffect::DeviceRevoked("phone".into())));
        assert!(admit_ik(&runtime, &session, Transport::CoordNoise).is_err());
    }

    fn coord_session(remote_static: [u8; 32]) -> NoiseSession {
        NoiseSession {
            remote_static,
            handshake_hash: noise::HandshakeHash([7; 32]),
        }
    }

    #[tokio::test]
    async fn coord_noise_admits_a_pinned_peer_as_a_peer() {
        let runtime = MeshRuntime::new(Arc::new(clock::FakeBootClock::new(0)));
        pin(&runtime, "env-b", [5; 32]);
        let admitted = admit_ik(&runtime, &coord_session([5; 32]), Transport::CoordNoise)
            .expect("pinned peer");
        let peer = admitted.ctx.mesh_peer.as_ref().expect("peer authority");
        assert_eq!(peer.env_id, "env-b");
        assert_eq!(admitted.ctx.device_static, None, "a peer is never a device");
        assert_eq!(admitted.ctx.binding, ChannelBinding::Noise([7; 32]));
        let actor = crate::mesh::connection_actor(&runtime, &admitted.ctx)
            .expect("noise transport")
            .expect("live peer");
        assert_eq!(actor.device, peer.device_id());
    }

    #[tokio::test]
    async fn coord_noise_refuses_a_revoked_peer() {
        let runtime = MeshRuntime::new(Arc::new(clock::FakeBootClock::new(0)));
        pin(&runtime, "env-b", [5; 32]);
        runtime.apply_all(std::iter::once(MeshEffect::PeerRevoked("env-b".into())));
        assert!(admit_ik(&runtime, &coord_session([5; 32]), Transport::CoordNoise).is_err());
    }

    #[tokio::test]
    async fn coord_noise_device_static_never_gains_peer_authority() {
        let runtime = MeshRuntime::new(Arc::new(clock::FakeBootClock::new(0)));
        runtime.apply_all(std::iter::once(MeshEffect::Grant(
            crate::mesh::DeviceGrant {
                device_id: "phone".into(),
                principal_id: "owner".into(),
                ed25519_pub: [1; 32],
                x25519_pub: [2; 32],
                scopes: crate::mesh::ScopeSet::of(&[crate::mesh::Scope::Read]),
                revoked: false,
            },
        )));
        let admitted =
            admit_ik(&runtime, &coord_session([2; 32]), Transport::CoordNoise).expect("device");
        assert!(admitted.ctx.mesh_peer.is_none(), "a device is never a peer");
        // The same static also pinned as a peer is ambiguous: refused, not promoted.
        pin(&runtime, "env-evil", [2; 32]);
        assert!(admit_ik(&runtime, &coord_session([2; 32]), Transport::CoordNoise).is_err());
    }

    #[tokio::test]
    async fn coord_noise_refuses_an_unknown_static() {
        let runtime = MeshRuntime::new(Arc::new(clock::FakeBootClock::new(0)));
        pin(&runtime, "env-b", [5; 32]);
        assert!(admit_ik(&runtime, &coord_session([6; 32]), Transport::CoordNoise).is_err());
    }

    #[test]
    fn production_keepalive_tears_a_silent_peer_down_within_30s() {
        assert!(MeshKeepalive::PRODUCTION.silent_peer_bound() <= Duration::from_secs(30));
    }

    const FAST: MeshKeepalive = MeshKeepalive {
        interval: Duration::from_millis(50),
        timeout: Duration::from_millis(100),
    };

    /// Bytes flow both ways until `freeze` fires; then both ends stay open and silent.
    fn freezable() -> (
        tokio::io::DuplexStream,
        tokio::io::DuplexStream,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (near, mut near_far) = tokio::io::duplex(1 << 16);
        let (far, mut far_near) = tokio::io::duplex(1 << 16);
        let (freeze, frozen) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::io::copy_bidirectional(&mut near_far, &mut far_near) => {}
                _ = frozen => {}
            }
            let _held = (near_far, far_near);
            std::future::pending::<()>().await;
        });
        (near, far, freeze)
    }

    struct DropNotify<S>(S, Option<tokio::sync::oneshot::Sender<()>>);

    impl<S> Drop for DropNotify<S> {
        fn drop(&mut self) {
            if let Some(dropped) = self.1.take() {
                let _ = dropped.send(());
            }
        }
    }

    impl<S: AsyncRead + Unpin> AsyncRead for DropNotify<S> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl<S: AsyncWrite + Unpin> AsyncWrite for DropNotify<S> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_shutdown(cx)
        }
    }

    #[tokio::test]
    async fn the_accepted_side_drops_a_silent_peer_within_its_keepalive_bound() {
        use tokio_stream::StreamExt as _;
        let (near, far, freeze) = freezable();
        let (dropped_tx, dropped) = tokio::sync::oneshot::channel();
        let ctx = ConnCtx::from_peer_transport(crate::daemon::PeerTransport::UnixSocket);
        let io = MeshIo::new(DropNotify(far, Some(dropped_tx)), ctx);
        let incoming = tokio_stream::iter([Ok::<_, io::Error>(io)]).chain(tokio_stream::pending());
        tokio::spawn(
            mesh_server_with(FAST)
                .add_routes(tonic::service::Routes::default())
                .serve_with_incoming(incoming),
        );
        let (mut sender, conn) = hyper::client::conn::http2::handshake(
            hyper_util::rt::TokioExecutor::new(),
            hyper_util::rt::TokioIo::new(near),
        )
        .await
        .unwrap();
        tokio::spawn(conn);
        let request = http::Request::post("http://akort-mesh.invalid/akort.v1.None/None")
            .header("content-type", "application/grpc")
            .body(http_body_util::Empty::<bytes::Bytes>::new())
            .unwrap();
        sender.send_request(request).await.unwrap();

        freeze.send(()).unwrap();
        let started = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(5), dropped)
            .await
            .expect("a silent client is dropped")
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn the_dialed_side_fails_a_call_to_a_silent_peer_within_its_keepalive_bound() {
        use tower::{Service, ServiceExt};
        let (near, far, freeze) = freezable();
        let (called_tx, mut called) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let never = hyper::service::service_fn(move |_request| {
                let _ = called_tx.send(());
                std::future::pending::<
                    Result<
                        http::Response<http_body_util::Empty<bytes::Bytes>>,
                        std::convert::Infallible,
                    >,
                >()
            });
            let _ = hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
                .serve_connection(hyper_util::rt::TokioIo::new(far), never)
                .await;
        });
        let slot = Arc::new(parking_lot::Mutex::new(Some(near)));
        let mut channel = mesh_endpoint_with(FAST)
            .connect_with_connector(tower::service_fn(move |_| {
                let io = slot.lock().take();
                async move {
                    io.map(hyper_util::rt::TokioIo::new)
                        .ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected))
                }
            }))
            .await
            .unwrap();
        let request = http::Request::post("http://akort-mesh.invalid/akort.v1.None/None")
            .body(tonic::body::Body::empty())
            .unwrap();
        let call =
            tokio::spawn(async move { channel.ready().await?.call(request).await.map(|_| ()) });
        called.recv().await.expect("the call reached the peer");

        freeze.send(()).unwrap();
        let started = std::time::Instant::now();
        let failed = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("a call to a silent peer fails")
            .unwrap();
        assert!(failed.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn a_revocation_landing_after_the_pre_msg2_admission_still_kills_the_session() {
        let runtime = MeshRuntime::new(Arc::new(clock::FakeBootClock::new(0)));
        let grant = crate::mesh::DeviceGrant {
            device_id: "phone".into(),
            principal_id: "owner".into(),
            ed25519_pub: [1; 32],
            x25519_pub: [2; 32],
            scopes: crate::mesh::ScopeSet::of(&[crate::mesh::Scope::Read]),
            revoked: false,
        };
        runtime.apply_all(std::iter::once(MeshEffect::Grant(grant)));
        let admission =
            precheck_ik(&runtime, &[2; 32], Transport::CoordNoise).expect("live right before msg2");
        runtime.apply_all(std::iter::once(MeshEffect::DeviceRevoked("phone".into())));
        let admission = bind_ik(&runtime, admission, &coord_session([2; 32]));
        let (near, _far) = tokio::io::duplex(64);
        let mut session_io = MeshIo::admitted(near, &runtime, admission);
        let mut buf = [0u8; 1];
        let read = session_io.read(&mut buf).await;
        assert_eq!(read.unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
    }
}
