#![cfg(feature = "mesh-test-hooks")]
//! T11 gate `mesh_auth_and_e2ee`: real in-process akortd instances over pinned TLS and Noise IK.
//!
//! Time is fake throughout: the daemon clock (`ManualClock`) and the mesh clock (`FakeBootClock`)
//! move together, and every test TLS client verifies SPKIs against the same fake clock.

mod common;

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::error::DaemonError;
use akort_daemon_kernel::identity::{Actor, PeerTransport};
use akort_daemon_kernel::mesh::clock::FakeBootClock;
use akort_daemon_kernel::mesh::failpoint::Point;
use akort_daemon_kernel::mesh::{
    self, ChannelBinding, ConnCtx, DeviceGrant, Locality, PeerPin, Scope, ScopeSet, Transport,
};
use akort_daemon_mesh::host_keys::{self, HostKeys, LeafPhase, TLS_SERVER_NAME};
use akort_daemon_mesh::pairing::{self, CHANNEL_BINDING_REQUIRED, OfferState};
use akort_daemon_mesh::read_auth::{self, GatewayRead, GatewayReadRequest, ReadRequest};
use akort_daemon_mesh::{credentials, peer_router, transport};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::mesh_rpc;
use akort_daemon_runtime::server::{AkortService, CREDENTIAL_HEADER, DEVICE_HEADER};
use akort_mesh::canon::{self, JoinerKind};
use akort_mesh::noise::{self, StaticKeypair};
use akort_mesh::pake::{self, PakeError, PakeKeys, Role, Spake2};
use akort_mesh::tls::{self, ClockMs, LeafIdentity, RotationPolicy, SpkiPolicy};
use akort_proto::v1;
use akort_rpc::v1::environment_service_client::EnvironmentServiceClient;
use akort_rpc::v1::event_stream_service_client::EventStreamServiceClient;
use akort_rpc::v1::mission_service_client::MissionServiceClient;
use akort_rpc::v1::peer_mesh_service_client::PeerMeshServiceClient;
use common::TestDir;
use ed25519_dalek::SigningKey;
use hyper_util::rt::TokioIo;
use prost::Message;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_stream::StreamExt;
use tonic::transport::Channel;
use tonic::{Code, Request, Status};

/// Generous upper bound on an event that is already in flight; never a pacing delay.
const BOUND: Duration = Duration::from_secs(20);
const HOUR_MS: u64 = 3_600_000;
const ENV_A: &str = "env-a";
const ENV_B: &str = "env-b";
const ENV_C: &str = "env-c";

async fn within<F: std::future::Future>(what: &str, future: F) -> F::Output {
    tokio::time::timeout(BOUND, future)
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen"))
}

fn wall_now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

// ---------------------------------------------------------------------------------------------
// Nodes: a real daemon in its own state dir, served on a real pinned-TLS listener.
// ---------------------------------------------------------------------------------------------

struct Node {
    env: String,
    dir: TestDir,
    wall: Arc<ManualClock>,
    boot: Arc<FakeBootClock>,
    daemon: Arc<AkortDaemon>,
    addr: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
}

impl Node {
    async fn open(env: &str, start_ms: i64) -> Self {
        let dir = TestDir::new(&format!("t11-{env}"));
        let wall = Arc::new(ManualClock::new(
            chrono::DateTime::from_timestamp_millis(start_ms).expect("start"),
        ));
        let boot = Arc::new(FakeBootClock::new(start_ms));
        let daemon = open_daemon(&dir, env, &wall, &boot);
        let (addr, stop) = serve(&daemon).await;
        Self {
            env: env.to_owned(),
            dir,
            wall,
            boot,
            daemon,
            addr,
            stop: Some(stop),
        }
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.daemon.mesh().clock().now_ms()).expect("now")
    }

    fn advance(&self, ms: u64) {
        self.wall.advance(chrono::Duration::milliseconds(ms as i64));
        self.boot.advance(Duration::from_millis(ms));
    }

    fn keys(&self) -> Arc<HostKeys> {
        self.daemon.mesh().host_keys().expect("host keys")
    }

    fn spki(&self) -> [u8; 32] {
        self.keys().tls_leaf.spki_sha256
    }

    fn identity_pub(&self) -> [u8; 32] {
        self.keys().ed25519.verifying_key().to_bytes()
    }

    /// Stops serving, drops the daemon and reopens the same state dir on a new listener.
    async fn restart(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.daemon.shutdown();
        self.daemon = open_daemon(&self.dir, &self.env, &self.wall, &self.boot);
        let (addr, stop) = serve(&self.daemon).await;
        self.addr = addr;
        self.stop = Some(stop);
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.daemon.shutdown();
    }
}

fn open_daemon(
    dir: &TestDir,
    env: &str,
    wall: &Arc<ManualClock>,
    boot: &Arc<FakeBootClock>,
) -> Arc<AkortDaemon> {
    akort_daemon_runtime::daemon::test_support::template::open(
        DaemonConfig::new(dir.path())
            .with_environment(env, env)
            .with_clock(wall.clone())
            .with_mesh_clock(boot.clone()),
    )
    .expect("open akortd")
}

async fn serve(daemon: &Arc<AkortDaemon>) -> (SocketAddr, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (stop, stopped) = oneshot::channel::<()>();
    tokio::spawn(mesh_rpc::serve::serve_tls_listener_with_shutdown(
        daemon.clone(),
        listener,
        async move {
            let _ = stopped.await;
        },
    ));
    (addr, stop)
}

fn peer_pin(of: &Node) -> PeerPin {
    let keys = of.keys();
    PeerPin {
        env_id: of.env.clone(),
        ed25519_pub: keys.ed25519.verifying_key().to_bytes(),
        noise_x25519_pub: keys.noise.public,
        sealing_x25519_pub: keys.sealing_pub(),
        revoked: false,
    }
}

/// `from` pins `to`'s identity and, when `routed`, a preferred LAN route pinned to `spki`.
async fn link_with(from: &Node, to: &Node, route: Option<(String, [u8; 32])>) {
    let pin = peer_pin(to);
    from.daemon
        .host(move |tx| {
            mesh::pin_peer(tx, &pin, 0)?;
            if let Some((address, spki)) = route {
                let id = format!("route-{}-lan", pin.env_id);
                let route = v1::ConnectionRoute {
                    r#ref: Some(tx.make_ref("routes", &id, 1)),
                    environment_id: pin.env_id.clone(),
                    kind: Some(v1::ConnectionRouteKind::Lan as i32),
                    address,
                    preferred: true,
                    tls_spki_sha256: Some(hex::encode(spki)),
                    ..Default::default()
                };
                tx.put(route);
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("link");
}

/// `dialer` dials `dialed` over its served listener; `dialed` pins `dialer` so IK admits it.
async fn link(dialer: &Node, dialed: &Node) {
    link_with(dialed, dialer, None).await;
    link_with(
        dialer,
        dialed,
        Some((dialed.addr.to_string(), dialed.spki())),
    )
    .await;
}

async fn revoke_pin(node: &Node, env_id: &str) {
    let env_id = env_id.to_owned();
    node.daemon
        .host(move |tx| mesh::revoke_peer_pin(tx, &env_id))
        .await
        .expect("host")
        .expect("revoke pin");
}

async fn revoke_device(node: &Node, device_id: &str) {
    let device_id = device_id.to_owned();
    node.daemon
        .host(move |tx| mesh::revoke_device_key(tx, &device_id))
        .await
        .expect("host")
        .expect("revoke device");
}

// ---------------------------------------------------------------------------------------------
// TLS clients: pinned, TLS 1.3 only, verifying SPKIs against a controllable fake clock.
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
struct AnySpki;

impl SpkiPolicy for AnySpki {
    fn accepts(&self, _spki: &[u8; 32], _now_ms: u64) -> bool {
        true
    }
}

#[derive(Debug)]
struct Pinned([u8; 32]);

impl SpkiPolicy for Pinned {
    fn accepts(&self, spki: &[u8; 32], _now_ms: u64) -> bool {
        *spki == self.0
    }
}

/// The verifier's notion of "now": set explicitly, never read from the system.
#[derive(Clone)]
struct ClientClock(Arc<AtomicU64>);

impl ClientClock {
    fn at(ms: u64) -> Self {
        Self(Arc::new(AtomicU64::new(ms)))
    }

    fn set(&self, ms: u64) {
        self.0.store(ms, Ordering::SeqCst);
    }

    fn clock_ms(&self) -> ClockMs {
        let now = self.0.clone();
        Arc::new(move || now.load(Ordering::SeqCst))
    }
}

fn client_config(
    policy: Arc<dyn SpkiPolicy>,
    clock: &ClientClock,
    alpn: &[&[u8]],
) -> Arc<rustls::ClientConfig> {
    let provider = tls::crypto_provider();
    let verifier = tls::PinnedVerifier::with_clock(policy, &provider, clock.clock_ms());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("tls13")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    config.enable_early_data = false;
    config.resumption = rustls::client::Resumption::disabled();
    Arc::new(config)
}

type ClientTls = tokio_rustls::client::TlsStream<TcpStream>;

async fn connect_with(
    addr: SocketAddr,
    config: Arc<rustls::ClientConfig>,
) -> io::Result<ClientTls> {
    let tcp = TcpStream::connect(addr).await?;
    let name = rustls::pki_types::ServerName::try_from(TLS_SERVER_NAME).expect("server name");
    TlsConnector::from(config).connect(name, tcp).await
}

fn served_spki(stream: &ClientTls) -> [u8; 32] {
    let cert = stream.get_ref().1.peer_certificates().expect("peer cert")[0].clone();
    tls::spki_sha256(&cert).expect("spki")
}

/// An h2 channel over exactly one stream; it never redials.
async fn channel_over<S>(io: S) -> Channel
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let slot = Arc::new(parking_lot::Mutex::new(Some(io)));
    tonic::transport::Endpoint::from_static("http://akort-gate.invalid")
        .connect_with_connector(tower::service_fn(move |_: http::Uri| {
            let io = slot.lock().take();
            async move {
                io.map(TokioIo::new)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "one stream only"))
            }
        }))
        .await
        .expect("h2 over the pinned stream")
}

/// One direct `h2` connection: the SPKI it observed, its RFC 9266 exporter, and the channel.
struct Conn {
    spki: [u8; 32],
    exporter: [u8; 32],
    channel: Channel,
}

impl Conn {
    async fn open(addr: SocketAddr, policy: Arc<dyn SpkiPolicy>) -> Self {
        let clock = ClientClock::at(0);
        let stream = connect_with(addr, client_config(policy, &clock, &[tls::ALPN_H2]))
            .await
            .expect("pinned tls");
        let spki = served_spki(&stream);
        let exporter = tls::tls_exporter(stream.get_ref().1).expect("exporter");
        Self {
            spki,
            exporter,
            channel: channel_over(stream).await,
        }
    }

    async fn to(node: &Node) -> Self {
        Self::open(node.addr, Arc::new(Pinned(node.spki()))).await
    }

    fn env(&self) -> EnvironmentServiceClient<Channel> {
        EnvironmentServiceClient::new(self.channel.clone())
    }

    fn mesh(&self) -> PeerMeshServiceClient<Channel> {
        PeerMeshServiceClient::new(self.channel.clone())
    }

    fn missions(&self) -> MissionServiceClient<Channel> {
        MissionServiceClient::new(self.channel.clone())
    }

    fn events(&self) -> EventStreamServiceClient<Channel> {
        EventStreamServiceClient::new(self.channel.clone())
    }

    fn h_cg(&self) -> [u8; 32] {
        canon::h_cg(canon::GatewayBinding::TlsExporter(&self.exporter))
    }
}

fn as_device<T>(body: T, device: &Device) -> Request<T> {
    let mut request = Request::new(body);
    let headers = request.metadata_mut();
    headers.insert(DEVICE_HEADER, device.id.parse().expect("device header"));
    headers.insert(
        CREDENTIAL_HEADER,
        device
            .bearer
            .as_deref()
            .expect("device bearer")
            .parse()
            .expect("credential header"),
    );
    request
}

// ---------------------------------------------------------------------------------------------
// Pairing (S2) driven from the joiner side over a real connection.
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Secret<'a> {
    Qr(&'a [u8]),
    Typed(&'a str),
}

struct Pending {
    keys: Result<PakeKeys, PakeError>,
    finish: v1::PairFinishRequest,
}

/// A paired device: its keys as the joiner generated them, and what the origin returned.
#[derive(Clone)]
struct Device {
    id: String,
    key: SigningKey,
    noise: [u8; 32],
    bearer: Option<String>,
}

fn device_keys(id: &str, seed: u8) -> Device {
    Device {
        id: id.into(),
        key: SigningKey::from_bytes(&[seed; 32]),
        noise: [seed.wrapping_add(100); 32],
        bearer: None,
    }
}

fn device_join(device: &Device) -> v1::PairingJoin {
    v1::PairingJoin {
        joiner_kind: Some(v1::PairingJoinerKind::Device as i32),
        device: Some(v1::DeviceIdentity {
            device_id: device.id.clone(),
            label: "Phone".into(),
            platform_key: "ios".into(),
            ..Default::default()
        }),
        ed25519_pub: device.key.verifying_key().to_bytes().to_vec(),
        noise_x25519_pub: device.noise.to_vec(),
        ..Default::default()
    }
}

async fn offer(node: &Node, scopes: &[&str]) -> v1::CreatePairingOfferResponse {
    try_offer(node, scopes).await.expect("create offer")
}

async fn try_offer(node: &Node, scopes: &[&str]) -> Result<v1::CreatePairingOfferResponse, Status> {
    pairing::create_offer(
        &node.daemon,
        &Actor::owner(),
        &ConnCtx::from_peer_transport(PeerTransport::UnixSocket),
        v1::CreatePairingOfferRequest {
            joiner_kind: Some(v1::PairingJoinerKind::Device as i32),
            requested_scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            ..Default::default()
        },
    )
    .await
}

/// `PairStart` over `conn`; the AAD is rebuilt from what this joiner observed on its own connection.
async fn pair_start(
    conn: &Conn,
    offer_id: &str,
    code: Secret<'_>,
    join: &v1::PairingJoin,
) -> Result<Pending, Status> {
    use v1::pair_start_request::Offer as Sel;
    let (secret, salt, selector) = match code {
        Secret::Qr(secret) => (
            secret.to_vec(),
            pake::pake_salt_qr(offer_id),
            Sel::OfferId(offer_id.to_owned()),
        ),
        Secret::Typed(typed) => {
            let parsed = pake::parse_typed_code(typed).expect("typed code");
            (
                parsed.secret.to_vec(),
                pake::pake_salt_typed(&parsed.locator),
                Sel::Locator(typed[..pake::LOCATOR_CHARS].to_ascii_lowercase()),
            )
        }
    };
    let w = pake::password_scalar(&secret, &salt).expect("w");
    let (spake, p_a) = Spake2::start(Role::Joiner, &w).expect("pA");
    let started = conn
        .env()
        .pair_start(v1::PairStartRequest {
            offer: Some(selector),
            p_a,
        })
        .await?
        .into_inner();
    let context = started.context.expect("context");
    let aad = pairing::pair_aad(&context, &conn.spki, &conn.exporter).expect("aad");
    let keys = spake
        .finish(
            &pake::identity_a(JoinerKind::Device),
            &pake::identity_b(&context.origin_env_id),
            &started.p_b,
            &aad,
        )
        .and_then(|keys| keys.verify_peer_confirmation(&started.c_b).map(|()| keys));
    let finish = match &keys {
        Ok(keys) => v1::PairFinishRequest {
            offer_id: context.offer_id.clone(),
            attempt_id: started.attempt_id,
            c_a: keys.confirm_mine.to_vec(),
            join_ciphertext: keys
                .take_sealer()
                .and_then(|sealer| sealer.seal(&join.encode_to_vec()))
                .expect("seal")
                .into_bytes(),
        },
        Err(_) => v1::PairFinishRequest {
            offer_id: context.offer_id.clone(),
            attempt_id: started.attempt_id,
            c_a: vec![0; 32],
            join_ciphertext: vec![0; 48],
        },
    };
    Ok(Pending { keys, finish })
}

fn open_result(keys: &PakeKeys, response: &v1::PairFinishResponse) -> v1::PairingResult {
    let plain = keys
        .open_from_peer(&response.result_ciphertext)
        .expect("open result");
    v1::PairingResult::decode(plain.as_slice()).expect("result")
}

/// Pairs `device` with `node` by QR over a fresh pinned connection, granting `scopes`.
async fn pair(node: &Node, mut device: Device, scopes: &[&str]) -> Device {
    let conn = Conn::to(node).await;
    let created = offer(node, scopes).await;
    let qr = created.qr.expect("qr");
    let pending = pair_start(
        &conn,
        &qr.offer_id,
        Secret::Qr(&qr.secret),
        &device_join(&device),
    )
    .await
    .expect("start");
    let keys = pending.keys.expect("cB verifies");
    let response = conn
        .env()
        .pair_finish(pending.finish)
        .await
        .expect("finish")
        .into_inner();
    device.bearer = open_result(&keys, &response).bearer;
    device
}

fn device_rows(node: &Node) -> usize {
    node.daemon.read(|s| s.internal.device_credentials.len())
}

// ---------------------------------------------------------------------------------------------
// Pairing
// ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pairing_by_qr_and_typed_code_over_tls_keeps_the_public_key_apart_from_the_bearer() {
    let b = Node::open(ENV_B, wall_now_ms()).await;
    let created = offer(&b, &[]).await;
    let qr = created.qr.clone().expect("qr");
    let qr_spki: [u8; 32] = qr.tls_spki_sha256.clone().try_into().expect("qr spki");
    assert_eq!(qr_spki, b.spki(), "the QR pins the served leaf");

    let conn = Conn::open(b.addr, Arc::new(Pinned(qr_spki))).await;
    let phone = device_keys("phone-qr", 1);
    let pending = pair_start(
        &conn,
        &qr.offer_id,
        Secret::Qr(&qr.secret),
        &device_join(&phone),
    )
    .await
    .expect("start");
    let keys = pending.keys.expect("cB verifies");
    let response = conn
        .env()
        .pair_finish(pending.finish)
        .await
        .expect("finish");
    let result = open_result(&keys, &response.into_inner());
    let bearer = result
        .bearer
        .clone()
        .expect("a direct TLS device gets a bearer");
    let cert = result.cert.expect("cert");
    canon::verify_device_cert(
        canon::device_cert(&canon::DeviceCertFields {
            device_id: &cert.device_id,
            principal_id: &cert.principal_id,
            issuer_env_id: &cert.issuer_env_id,
            ed25519_pub: &cert.ed25519_pub.clone().try_into().expect("32"),
            x25519_pub: &cert.x25519_pub.clone().try_into().expect("32"),
            scopes: cert.scopes.iter().map(String::as_str).collect(),
            issued_at_ms: cert.issued_at_ms,
        })
        .as_bytes(),
        &cert.issuer_ed25519_sig,
        &b.identity_pub(),
    )
    .expect("cert signed by the origin identity");
    let pins = result.host_pins.expect("pins");
    canon::verify_host_pins(
        pairing::host_pins_message(&pins)
            .expect("pins message")
            .as_bytes(),
        &pins.origin_ed25519_sig,
        &b.identity_pub(),
    )
    .expect("signed host pins");

    let grant = b.daemon.mesh().device_grant("phone-qr").expect("grant");
    assert_eq!(grant.ed25519_pub, phone.key.verifying_key().to_bytes());
    b.daemon
        .authenticate(None, Some("phone-qr"), Some(&bearer), false)
        .expect("the random bearer authenticates");
    let public_key = hex::encode(phone.key.verifying_key().to_bytes());
    assert_eq!(
        b.daemon
            .authenticate(None, Some("phone-qr"), Some(&public_key), false)
            .unwrap_err()
            .code(),
        Code::Unauthenticated,
        "the public key is never the credential"
    );
    let phone = Device {
        bearer: Some(bearer),
        ..phone
    };
    let lookup = conn
        .missions()
        .get_receipt(as_device(
            v1::ReceiptQuery {
                environment_id: ENV_B.into(),
                device_id: "phone-qr".into(),
                client_request_id: common::rid(),
            },
            &phone,
        ))
        .await
        .expect("the bearer works on a real RPC")
        .into_inner();
    assert!(matches!(
        lookup.lookup,
        Some(v1::receipt_lookup::Lookup::Absent(_))
    ));
    assert_eq!(
        b.daemon.mesh().pairing().offer_state(&qr.offer_id),
        Some(OfferState::Consumed)
    );

    let by_code = offer(&b, &[]).await;
    let locator = by_code.offer.as_ref().expect("offer").locator.clone();
    assert_eq!(by_code.typed_code[..pake::LOCATOR_CHARS], locator);
    let typed_conn = Conn::to(&b).await;
    let tablet = device_keys("phone-typed", 9);
    let pending = pair_start(
        &typed_conn,
        "",
        Secret::Typed(&by_code.typed_code),
        &device_join(&tablet),
    )
    .await
    .expect("the lower-cased locator resolves the offer");
    let keys = pending.keys.expect("typed cB");
    let response = typed_conn
        .env()
        .pair_finish(pending.finish)
        .await
        .expect("typed finish")
        .into_inner();
    assert!(open_result(&keys, &response).bearer.is_some());
    assert_eq!(device_rows(&b), 2);
}

#[tokio::test]
async fn a_wrong_code_burns_the_offer_and_trips_the_global_lockout() {
    let b = Node::open(ENV_B, wall_now_ms()).await;
    let conn = Conn::to(&b).await;
    for attempt in 0..pairing::LOCKOUT_BURNS {
        let offer_id = offer(&b, &[]).await.qr.expect("qr").offer_id;
        let pending = pair_start(
            &conn,
            &offer_id,
            Secret::Qr(&[0xAA; 32]),
            &device_join(&device_keys("x", 1)),
        )
        .await
        .expect("start succeeds; the origin cannot tell yet");
        assert_eq!(pending.keys.err(), Some(PakeError::ConfirmationMismatch));
        let refused = conn.env().pair_finish(pending.finish).await.unwrap_err();
        assert_eq!(
            refused.code(),
            Code::PermissionDenied,
            "attempt {attempt}: {refused}"
        );
        assert_eq!(
            b.daemon.mesh().pairing().offer_state(&offer_id),
            Some(OfferState::Burned),
            "attempt {attempt} burns its offer"
        );
    }
    assert!(b.daemon.mesh().pairing().is_locked_out(b.now_ms_wall()));
    assert_eq!(
        try_offer(&b, &[]).await.unwrap_err().code(),
        Code::Unavailable
    );
    assert_eq!(device_rows(&b), 0);
    b.advance(pairing::LOCKOUT_MS);
    offer(&b, &[]).await;
}

#[tokio::test]
async fn abandoned_wrong_code_starts_trip_the_lockout() {
    let b = Node::open(ENV_B, wall_now_ms()).await;
    let conn = Conn::to(&b).await;
    for attempt in 0..pairing::LOCKOUT_BURNS {
        let offer_id = offer(&b, &[]).await.qr.expect("qr").offer_id;
        let pending = pair_start(
            &conn,
            &offer_id,
            Secret::Qr(&[0x55; 32]),
            &device_join(&device_keys("x", 1)),
        )
        .await
        .expect("start");
        assert!(
            pending.keys.is_err(),
            "attempt {attempt}: cB fails and the joiner gives up"
        );
    }
    assert!(
        !b.daemon.mesh().pairing().is_locked_out(b.now_ms_wall()),
        "an in-flight start is not yet a guess"
    );
    b.advance(u64::from(pairing::DEFAULT_TTL_SECS) * 1000);
    assert!(
        b.daemon.mesh().pairing().is_locked_out(b.now_ms_wall()),
        "abandoned starts count at their deadline without any PairFinish"
    );
}

impl Node {
    /// Pairing runs on the daemon clock.
    fn now_ms_wall(&self) -> u64 {
        u64::try_from(self.daemon.now().timestamp_millis()).expect("now")
    }
}

#[tokio::test]
async fn pairing_over_uds_loopback_in_process_or_plaintext_is_refused_with_channel_binding_required()
 {
    use akort_rpc::v1::environment_service_server::EnvironmentService;
    let b = Node::open(ENV_B, wall_now_ms()).await;
    let offer_id = offer(&b, &[]).await.qr.expect("qr").offer_id;
    let start = || v1::PairStartRequest {
        offer: Some(v1::pair_start_request::Offer::OfferId(offer_id.clone())),
        p_a: vec![4; pake::SHARE_LEN],
    };
    let refused = |status: Status, what: &str| {
        assert_eq!(status.code(), Code::FailedPrecondition, "{what}: {status}");
        assert!(
            status.message().starts_with(CHANNEL_BINDING_REQUIRED),
            "{what}: {status}"
        );
    };

    let service = AkortService::new(b.daemon.clone());
    for transport in [
        PeerTransport::UnixSocket,
        PeerTransport::LoopbackTcp,
        PeerTransport::InProcess,
    ] {
        let ctx = ConnCtx::from_peer_transport(transport);
        let mut request = Request::new(start());
        request.extensions_mut().insert(ctx.clone());
        refused(
            service.pair_start(request).await.unwrap_err(),
            &format!("{transport:?} start"),
        );
        let mut request = Request::new(v1::PairFinishRequest::default());
        request.extensions_mut().insert(ctx);
        refused(
            service.pair_finish(request).await.unwrap_err(),
            &format!("{transport:?} finish"),
        );
    }

    // A real loopback plaintext listener.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let plain = listener.local_addr().expect("addr");
    let (stop, stopped) = oneshot::channel::<()>();
    tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
        listener,
        b.daemon.clone(),
        async move {
            let _ = stopped.await;
        },
    ));
    let channel = channel_over(TcpStream::connect(plain).await.expect("tcp")).await;
    refused(
        EnvironmentServiceClient::new(channel)
            .pair_start(start())
            .await
            .unwrap_err(),
        "loopback plaintext",
    );
    let _ = stop.send(());
    assert_eq!(
        b.daemon.mesh().pairing().offer_state(&offer_id),
        Some(OfferState::Fresh),
        "no refused path claimed the offer"
    );
}

/// Counts every TLS 1.3 ticket the server hands out; none means a client can never send 0-RTT.
#[derive(Debug, Default)]
struct TicketLog {
    cache: std::sync::OnceLock<rustls::client::ClientSessionMemoryCache>,
    tickets: AtomicU64,
}

impl TicketLog {
    fn cache(&self) -> &rustls::client::ClientSessionMemoryCache {
        self.cache
            .get_or_init(|| rustls::client::ClientSessionMemoryCache::new(16))
    }
}

impl rustls::client::ClientSessionStore for TicketLog {
    fn set_kx_hint(&self, name: rustls::pki_types::ServerName<'static>, group: rustls::NamedGroup) {
        self.cache().set_kx_hint(name, group);
    }

    fn kx_hint(&self, name: &rustls::pki_types::ServerName<'_>) -> Option<rustls::NamedGroup> {
        self.cache().kx_hint(name)
    }

    fn set_tls12_session(
        &self,
        name: rustls::pki_types::ServerName<'static>,
        value: rustls::client::Tls12ClientSessionValue,
    ) {
        self.cache().set_tls12_session(name, value);
    }

    fn tls12_session(
        &self,
        name: &rustls::pki_types::ServerName<'_>,
    ) -> Option<rustls::client::Tls12ClientSessionValue> {
        self.cache().tls12_session(name)
    }

    fn remove_tls12_session(&self, name: &rustls::pki_types::ServerName<'static>) {
        self.cache().remove_tls12_session(name);
    }

    fn insert_tls13_ticket(
        &self,
        name: rustls::pki_types::ServerName<'static>,
        value: rustls::client::Tls13ClientSessionValue,
    ) {
        self.tickets.fetch_add(1, Ordering::SeqCst);
        self.cache().insert_tls13_ticket(name, value);
    }

    fn take_tls13_ticket(
        &self,
        name: &rustls::pki_types::ServerName<'static>,
    ) -> Option<rustls::client::Tls13ClientSessionValue> {
        self.cache().take_tls13_ticket(name)
    }
}

#[tokio::test]
async fn early_data_and_a_handshake_payload_are_rejected_over_the_wire() {
    let (a, b) = linked_pair().await;
    let epoch = b.daemon.mesh().authz_epoch("peer:env-a");

    // 0-RTT: a client that keeps tickets and wants early data, after a full request round trip.
    let clock = ClientClock::at(0);
    let provider = tls::crypto_provider();
    let verifier =
        tls::PinnedVerifier::with_clock(Arc::new(Pinned(b.spki())), &provider, clock.clock_ms());
    let log = Arc::new(TicketLog::default());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("tls13")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![tls::ALPN_H2.to_vec()];
    config.enable_early_data = true;
    config.resumption = rustls::client::Resumption::store(log.clone());
    let config = Arc::new(config);
    let first = connect_with(b.addr, config.clone()).await.expect("tls");
    EnvironmentServiceClient::new(channel_over(first).await)
        .get_host_pins(v1::GetHostPinsRequest {})
        .await
        .expect("a full request, so any ticket has been read");
    assert_eq!(
        log.tickets.load(Ordering::SeqCst),
        0,
        "the listener issues no tickets"
    );
    let name = rustls::pki_types::ServerName::try_from(TLS_SERVER_NAME).expect("name");
    let mut attempt = rustls::ClientConnection::new(config.clone(), name).expect("client");
    assert!(
        attempt.early_data().is_none(),
        "with no ticket there is no 0-RTT to send"
    );
    let second = TlsConnector::from(config)
        .connect(
            rustls::pki_types::ServerName::try_from(TLS_SERVER_NAME).expect("name"),
            TcpStream::connect(b.addr).await.expect("tcp"),
        )
        .await
        .expect("tls");
    assert_eq!(
        second.get_ref().1.handshake_kind(),
        Some(rustls::HandshakeKind::Full)
    );
    assert!(!second.get_ref().1.is_early_data_accepted());

    // IK msg1 carrying a payload, from a static B pins, over B's real listener.
    let mut tls = connect_with(
        b.addr,
        client_config(Arc::new(Pinned(b.spki())), &clock, &[tls::ALPN_MESH]),
    )
    .await
    .expect("mesh tls");
    let keys = a.keys();
    let mut hostile = snow::Builder::new(noise::NOISE_PARAMS.parse().expect("params"))
        .local_private_key(&keys.noise.private[..])
        .expect("local")
        .remote_public_key(&b.keys().noise.public)
        .expect("remote")
        .build_initiator()
        .expect("initiator");
    let mut msg1 = [0u8; 512];
    let n = hostile
        .write_message(b"0-rtt command", &mut msg1)
        .expect("msg1 with payload");
    let mut frame = u16::try_from(n).expect("len").to_be_bytes().to_vec();
    frame.extend_from_slice(&msg1[..n]);
    tls.write_all(&frame).await.expect("send msg1");
    tls.flush().await.expect("flush");
    let mut reply = Vec::new();
    let _ = within(
        "the listener dropping the session",
        tls.read_to_end(&mut reply),
    )
    .await;
    assert!(reply.is_empty(), "no msg2: {} bytes came back", reply.len());
    assert_eq!(host_receipts(&b), 0, "no side effect");
    assert_eq!(b.daemon.mesh().authz_epoch("peer:env-a"), epoch);
}
/// A TLS terminator with its own leaf in front of `upstream`: what a typed-code MITM looks like.
async fn mitm_proxy(upstream: SocketAddr) -> (SocketAddr, [u8; 32]) {
    let leaf: LeafIdentity = tls::generate_leaf(&[TLS_SERVER_NAME.to_owned()]).expect("leaf");
    let spki = leaf.spki_sha256;
    let acceptor = TlsAcceptor::from(tls::server_config(&leaf, &[tls::ALPN_H2]).expect("server"));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut victim) = acceptor.accept(tcp).await else {
                    return;
                };
                let clock = ClientClock::at(0);
                let Ok(mut origin) = connect_with(
                    upstream,
                    client_config(Arc::new(AnySpki), &clock, &[tls::ALPN_H2]),
                )
                .await
                else {
                    return;
                };
                let _ = tokio::io::copy_bidirectional(&mut victim, &mut origin).await;
            });
        }
    });
    (addr, spki)
}

#[tokio::test]
async fn a_typed_code_pairing_through_a_mitm_tls_proxy_fails_cb() {
    let b = Node::open(ENV_B, wall_now_ms()).await;
    let (proxy, proxy_spki) = mitm_proxy(b.addr).await;
    let created = offer(&b, &[]).await;
    let victim = Conn::open(proxy, Arc::new(Pinned(proxy_spki))).await;
    let pending = pair_start(
        &victim,
        "",
        Secret::Typed(&created.typed_code),
        &device_join(&device_keys("victim", 1)),
    )
    .await
    .expect("the relayed start is answered");
    assert_eq!(pending.keys.err(), Some(PakeError::ConfirmationMismatch));
    assert!(victim.env().pair_finish(pending.finish).await.is_err());
    assert_eq!(device_rows(&b), 0);
    assert!(b.daemon.mesh().device_grant("victim").is_none());
}

#[tokio::test]
async fn pair_finish_from_another_connection_or_after_expiry_is_refused() {
    let b = Node::open(ENV_B, wall_now_ms()).await;
    let (home, other) = (Conn::to(&b).await, Conn::to(&b).await);
    let qr = offer(&b, &[]).await.qr.expect("qr");
    let pending = pair_start(
        &home,
        &qr.offer_id,
        Secret::Qr(&qr.secret),
        &device_join(&device_keys("p", 1)),
    )
    .await
    .expect("start");
    let foreign = other
        .env()
        .pair_finish(pending.finish.clone())
        .await
        .unwrap_err();
    assert_eq!(foreign.code(), Code::NotFound, "{foreign}");
    assert_eq!(
        b.daemon.mesh().pairing().offer_state(&qr.offer_id),
        Some(OfferState::Started),
        "a foreign finish claims nothing"
    );
    home.env()
        .pair_finish(pending.finish.clone())
        .await
        .expect("the starting connection finishes");
    assert_eq!(
        home.env()
            .pair_finish(pending.finish)
            .await
            .unwrap_err()
            .code(),
        Code::NotFound
    );

    let late = offer(&b, &[]).await.qr.expect("qr");
    let pending = pair_start(
        &home,
        &late.offer_id,
        Secret::Qr(&late.secret),
        &device_join(&device_keys("q", 2)),
    )
    .await
    .expect("start");
    b.advance(u64::from(pairing::DEFAULT_TTL_SECS) * 1000);
    assert_eq!(
        home.env()
            .pair_finish(pending.finish)
            .await
            .unwrap_err()
            .code(),
        Code::NotFound
    );
    assert_eq!(device_rows(&b), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_pair_finish_issues_one_bearer() {
    let b = Node::open(ENV_B, wall_now_ms()).await;
    let (home, other) = (Conn::to(&b).await, Conn::to(&b).await);
    let qr = offer(&b, &[]).await.qr.expect("qr");
    let pending = pair_start(
        &home,
        &qr.offer_id,
        Secret::Qr(&qr.secret),
        &device_join(&device_keys("solo", 1)),
    )
    .await
    .expect("start");
    let gate = Arc::new(tokio::sync::Barrier::new(16));
    let finishes: Vec<_> = (0..16)
        .map(|i| {
            let mut client = if i % 2 == 0 { home.env() } else { other.env() };
            let (gate, request) = (gate.clone(), pending.finish.clone());
            tokio::spawn(async move {
                gate.wait().await;
                client.pair_finish(request).await
            })
        })
        .collect();
    let mut bearers = 0;
    for finish in finishes {
        match finish.await.expect("join") {
            Ok(_) => bearers += 1,
            Err(status) => assert_eq!(status.code(), Code::NotFound, "{status}"),
        }
    }
    assert_eq!(bearers, 1, "exactly one finish wins");
    assert_eq!(device_rows(&b), 1, "exactly one bearer verifier");
}

// ---------------------------------------------------------------------------------------------
// SPKI rollover (S1)
// ---------------------------------------------------------------------------------------------

/// `GetHostPins` over a TLS connection authenticated only by the signature on what it returns.
async fn fetch_rotation(node: &Node) -> v1::SpkiRotationRecord {
    let conn = Conn::open(node.addr, Arc::new(AnySpki)).await;
    let pins = conn
        .env()
        .get_host_pins(v1::GetHostPinsRequest {})
        .await
        .expect("host pins")
        .into_inner()
        .pins
        .expect("pins");
    canon::verify_host_pins(
        pairing::host_pins_message(&pins)
            .expect("message")
            .as_bytes(),
        &pins.origin_ed25519_sig,
        &node.identity_pub(),
    )
    .expect("pins signed by the pinned identity");
    pins.spki_rotation.expect("rotation record")
}

fn install(policy: &RotationPolicy, record: &v1::SpkiRotationRecord) -> Result<u64, tls::TlsError> {
    policy.install(
        pairing::rotation_message(record).as_bytes(),
        &record.origin_ed25519_sig,
    )
}

/// Connects with `policy` at the client's fake `now`; returns the SPKI served, or the refusal.
async fn served_under(
    addr: SocketAddr,
    policy: &Arc<RotationPolicy>,
    now: &ClientClock,
) -> io::Result<[u8; 32]> {
    let config = client_config(policy.clone(), now, &[tls::ALPN_H2]);
    connect_with(addr, config)
        .await
        .map(|stream| served_spki(&stream))
}

/// A rogue listener presenting `leaf`, e.g. one built from a stolen key.
async fn rogue(leaf: &LeafIdentity) -> SocketAddr {
    let acceptor =
        TlsAcceptor::from(tls::server_config(leaf, &[tls::ALPN_H2, tls::ALPN_MESH]).expect("cfg"));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let _ = acceptor.accept(tcp).await;
            });
        }
    });
    addr
}

fn clone_leaf(leaf: &LeafIdentity) -> LeafIdentity {
    LeafIdentity {
        cert_der: leaf.cert_der.clone(),
        key_der: leaf.key_der.clone(),
        spki_sha256: leaf.spki_sha256,
    }
}

#[tokio::test]
async fn spki_announce_switch_finalize_and_a_client_that_missed_finalize_recovers() {
    let t0 = wall_now_ms();
    let b = Node::open(ENV_B, t0).await;
    let t0 = t0 as u64;
    let (nnb, fin) = (t0 + HOUR_MS, t0 + 4 * HOUR_MS);
    let a = b.spki();
    let leaf_a = clone_leaf(&b.keys().tls_leaf);
    let genesis = fetch_rotation(&b).await;
    let client = ClientClock::at(t0);

    let stale = Arc::new(RotationPolicy::new(ENV_B, b.identity_pub()));
    install(&stale, &genesis).expect("genesis");
    assert_eq!(
        served_under(b.addr, &stale, &client)
            .await
            .expect("pre-rotation"),
        a
    );

    // Announce.
    let LeafPhase::Announced {
        next_spki: next, ..
    } = host_keys::rotate_leaf(&b.daemon, nnb, fin)
        .await
        .expect("announce")
    else {
        panic!("announced");
    };
    // GetHostPins caches its signed pins for 60s and a rotation step does not invalidate them.
    b.advance(61_000);
    let announce = fetch_rotation(&b).await;
    assert_eq!(announce.rotation_seq, genesis.rotation_seq + 1);
    assert_eq!(announce.current_spki, a.to_vec());
    assert_eq!(announce.next_spki.as_deref(), Some(next.as_slice()));
    assert_eq!(announce.current_not_after_ms, fin);
    let holding_announce = Arc::new(RotationPolicy::new(ENV_B, b.identity_pub()));
    install(&holding_announce, &announce).expect("announce record");
    assert_eq!(
        served_under(b.addr, &holding_announce, &client)
            .await
            .expect("still A"),
        a
    );

    // A client that missed Finalize rejects A once its clock passes current_not_after.
    client.set(fin);
    assert!(
        served_under(b.addr, &holding_announce, &client)
            .await
            .is_err(),
        "A is refused at current_not_after"
    );
    client.set(nnb);

    // Switch: B is served, no new record, and the Announce record alone still reaches B.
    b.advance(HOUR_MS - 61_000);
    assert!(matches!(
        host_keys::advance_leaf_rotation(&b.daemon)
            .await
            .expect("switch"),
        LeafPhase::Switched { .. }
    ));
    assert_eq!(b.spki(), next);
    assert_eq!(
        fetch_rotation(&b).await,
        announce,
        "Switch writes no record"
    );
    assert_eq!(
        served_under(b.addr, &holding_announce, &client)
            .await
            .expect("B via next"),
        next
    );
    assert!(
        served_under(b.addr, &stale, &client).await.is_err(),
        "a pre-announce pin rejects B"
    );

    // Finalize at the deadline.
    b.advance(3 * HOUR_MS);
    assert_eq!(
        host_keys::advance_leaf_rotation(&b.daemon)
            .await
            .expect("finalize"),
        LeafPhase::Stable
    );
    let finalized = fetch_rotation(&b).await;
    assert_eq!(finalized.rotation_seq, genesis.rotation_seq + 2);
    assert_eq!(finalized.current_spki, next.to_vec());
    assert_eq!(finalized.next_spki, None);

    client.set(fin);
    assert!(
        served_under(b.addr, &holding_announce, &client)
            .await
            .is_err(),
        "missed Finalize: B is no longer covered by the Announce record"
    );
    install(&holding_announce, &finalized).expect("recover through the signed seq+2 record");
    assert_eq!(
        served_under(b.addr, &holding_announce, &client)
            .await
            .expect("recovered"),
        next
    );

    // The retired leaf A, even with its private key, is refused under the newer record.
    let stolen = rogue(&leaf_a).await;
    assert!(
        served_under(stolen, &holding_announce, &client)
            .await
            .is_err(),
        "the stolen A key cannot impersonate after Finalize"
    );
}

#[tokio::test]
async fn a_record_forged_with_a_stolen_key_or_naming_an_unannounced_spki_fails_closed() {
    let t0 = wall_now_ms();
    let b = Node::open(ENV_B, t0).await;
    let genesis = fetch_rotation(&b).await;
    let policy = Arc::new(RotationPolicy::new(ENV_B, b.identity_pub()));
    install(&policy, &genesis).expect("genesis");
    let client = ClientClock::at(t0 as u64);

    // An attacker holding only key material other than the identity key re-signs a newer record.
    let thief = SigningKey::from_bytes(&[0x42; 32]);
    let rogue_leaf = tls::generate_leaf(&[TLS_SERVER_NAME.to_owned()]).expect("leaf");
    let mut forged = genesis.clone();
    forged.rotation_seq += 5;
    forged.current_spki = rogue_leaf.spki_sha256.to_vec();
    forged.origin_ed25519_sig = canon::sign(&thief, &pairing::rotation_message(&forged)).to_vec();
    assert!(
        install(&policy, &forged).is_err(),
        "a forged record is rejected"
    );
    assert_eq!(policy.rotation_seq(), Some(genesis.rotation_seq));

    // A leaf no record ever announced fails closed, for a test client and for a peer daemon.
    let impostor = rogue(&rogue_leaf).await;
    assert!(served_under(impostor, &policy, &client).await.is_err());
    let a = Node::open(ENV_A, t0).await;
    link_with(&b, &a, None).await;
    link_with(&a, &b, Some((impostor.to_string(), b.spki()))).await;
    assert!(peer_router::peer_session(&a.daemon, ENV_B).await.is_err());
    let stored: (i64, Option<Vec<u8>>) = a
        .daemon
        .query_ledger(|sql| {
            Ok(sql.query_row(
                "SELECT rotation_seq, rotation_record FROM mesh_peer_pins WHERE env_id = 'env-b'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .await
        .expect("pin");
    assert_eq!(stored, (0, None), "a failed dial stores no record");
}

#[tokio::test]
async fn mode3_plaintext_is_refused() {
    let b = Node::open(ENV_B, wall_now_ms()).await;
    for addr in ["0.0.0.0:0", "192.0.2.10:443", "[::]:0"] {
        let addr: SocketAddr = addr.parse().expect("addr");
        assert!(matches!(
            transport::check_listener(&transport::ListenerConfig { addr, tls: false }),
            Err(DaemonError::InsecureListener(_))
        ));
        assert!(b.daemon.check_plaintext_listener(addr).is_err(), "{addr}");
    }
    let served = mesh_rpc::serve::serve(
        b.daemon.clone(),
        transport::ListenerConfig {
            addr: "0.0.0.0:0".parse().expect("addr"),
            tls: false,
        },
    )
    .await;
    assert!(matches!(served, Err(DaemonError::InsecureListener(_))));

    // A peer route that names plaintext is never dialed as a downgrade.
    let a = Node::open(ENV_A, wall_now_ms()).await;
    link_with(&b, &a, None).await;
    link_with(&a, &b, Some((format!("http://{}", b.addr), b.spki()))).await;
    assert!(peer_router::peer_session(&a.daemon, ENV_B).await.is_err());
}

// ---------------------------------------------------------------------------------------------
// Peers and forwarding (S5)
// ---------------------------------------------------------------------------------------------

/// `A` (gateway) dials `B` (destination) over pinned TLS + IK, and B pins A.
async fn linked_pair() -> (Node, Node) {
    let t0 = wall_now_ms();
    let (a, b) = (Node::open(ENV_A, t0).await, Node::open(ENV_B, t0).await);
    link(&a, &b).await;
    (a, b)
}

fn host_receipts(node: &Node) -> usize {
    node.daemon
        .read(|state| state.rows::<v1::HostReceipt>().len())
}

fn host_receipt(node: &Node, message_id: &str) -> Option<v1::HostReceipt> {
    node.daemon.read(|state| {
        state
            .rows::<v1::HostReceipt>()
            .values()
            .find(|row| row.message_id == message_id)
            .cloned()
    })
}

/// Effect-free: a real CancelAck now applies in the inbox tx and needs a seeded dispatch.
fn cancel_ack() -> v1::PeerPayload {
    v1::PeerPayload::default()
}

/// A `DeliverPeerMessage` built field by field, so tests can lie in exactly one place.
struct Envelope<'a> {
    signer: &'a SigningKey,
    origin: &'a str,
    destination: &'a str,
    message_id: &'a str,
    sent_at_ms: u64,
    payload: Vec<u8>,
}

impl Envelope<'_> {
    fn request(&self) -> v1::DeliverPeerMessageRequest {
        let message = canon::peer_envelope(&canon::PeerEnvelopeFields {
            origin_env_id: self.origin,
            destination_env_id: self.destination,
            message_id: self.message_id,
            sent_at_ms: self.sent_at_ms,
            payload: &self.payload,
        });
        let envelope = v1::PeerEnvelope {
            origin_env_id: self.origin.into(),
            destination_env_id: self.destination.into(),
            message_id: self.message_id.into(),
            sent_at: canon::timestamp_from_ms(self.sent_at_ms).ok(),
            payload: self.payload.clone(),
            origin_ed25519_sig: canon::sign(self.signer, &message).to_vec(),
        };
        v1::DeliverPeerMessageRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: peer_router::peer_client_request_id(&envelope),
                device_id: format!("{}{}", mesh::PEER_DEVICE_PREFIX, self.origin),
                target: Some(common::target(self.destination)),
                expected_revision: 0,
            }),
            origin_id: self.origin.into(),
            message_id: self.message_id.into(),
            payload_ref: Some(v1::Ref {
                kind: peer_router::PEER_PAYLOAD_KIND.into(),
                id: self.message_id.into(),
                revision: 1,
                environment_id: self.destination.into(),
            }),
            envelope: Some(envelope),
        }
    }
}

/// Sends over A's live pinned session to B.
async fn deliver_raw(
    a: &Node,
    request: v1::DeliverPeerMessageRequest,
) -> Result<v1::Receipt, Status> {
    let session = peer_router::peer_session(&a.daemon, ENV_B).await?;
    let receipt = EnvironmentServiceClient::new(session.channel)
        .deliver_peer_message(request)
        .await?
        .into_inner();
    match receipt.phase() {
        v1::ReceiptPhase::Completed => Ok(receipt),
        phase => Err(Status::failed_precondition(format!(
            "{phase:?}: {:?}",
            receipt.issue
        ))),
    }
}

#[tokio::test]
async fn deliver_peer_message_spoofing_and_bad_envelopes_leave_no_inbox_row() {
    let (a, b) = linked_pair().await;
    let keys = a.keys();
    let now = a.now_ms();
    let good = || Envelope {
        signer: &keys.ed25519,
        origin: ENV_A,
        destination: ENV_B,
        message_id: "cancel_ack:d1:1",
        sent_at_ms: now,
        payload: cancel_ack().encode_to_vec(),
    };
    let stranger = SigningKey::from_bytes(&[0x33; 32]);
    let mut cases: Vec<(&str, v1::DeliverPeerMessageRequest)> = vec![
        (
            "spoofed origin",
            Envelope {
                origin: ENV_C,
                ..good()
            }
            .request(),
        ),
        (
            "other destination",
            Envelope {
                destination: ENV_C,
                ..good()
            }
            .request(),
        ),
        (
            "foreign signer",
            Envelope {
                signer: &stranger,
                ..good()
            }
            .request(),
        ),
    ];
    let mut tampered = good().request();
    if let Some(envelope) = tampered.envelope.as_mut() {
        envelope.payload.push(0);
    }
    cases.push(("payload tampered after signing", tampered));
    let mut mismatched = good().request();
    mismatched.message_id = "cancel_ack:d1:other".into();
    cases.push(("outer message id disagrees", mismatched));
    let mut bare = good().request();
    bare.envelope = None;
    cases.push(("no envelope", bare));
    for (name, request) in cases {
        assert!(deliver_raw(&a, request).await.is_err(), "{name}");
        assert_eq!(host_receipts(&b), 0, "{name} left an inbox row");
    }
    let malformed = Envelope {
        message_id: "cancel_ack:d1:malformed",
        payload: vec![0xff; 9],
        ..good()
    }
    .request();
    assert!(
        deliver_raw(&a, malformed).await.is_err(),
        "malformed payload"
    );
    assert_eq!(
        host_receipt(&b, "cancel_ack:d1:malformed"),
        None,
        "a signed but undecodable PeerPayload left an inbox row"
    );
    deliver_raw(&a, good().request())
        .await
        .expect("the honest envelope applies");
    assert_eq!(host_receipts(&b), 1);
}

#[tokio::test]
async fn a_duplicate_peer_message_returns_the_original_ref_and_a_different_payload_conflicts() {
    let (a, b) = linked_pair().await;
    let id = "cancel_ack:d1:1";
    let first = peer_router::send_peer_message(&a.daemon, ENV_B, id, cancel_ack())
        .await
        .expect("deliver");
    let row = host_receipt(&b, id).expect("inbox row");
    assert_eq!(first.result, row.r#ref);
    let keys = a.keys();
    let same = Envelope {
        signer: &keys.ed25519,
        origin: ENV_A,
        destination: ENV_B,
        message_id: id,
        sent_at_ms: a.now_ms(),
        payload: cancel_ack().encode_to_vec(),
    }
    .request();
    for (name, retry) in [
        ("byte-identical", deliver_raw(&a, same.clone()).await),
        ("byte-identical again", deliver_raw(&a, same).await),
        (
            "re-signed",
            peer_router::send_peer_message(&a.daemon, ENV_B, id, cancel_ack()).await,
        ),
    ] {
        assert_eq!(
            retry.expect(name).result,
            row.r#ref,
            "{name}: the original HostReceipt ref"
        );
    }
    assert_eq!(host_receipts(&b), 1);

    let other = v1::PeerPayload {
        kind: Some(v1::peer_payload::Kind::DispatchHeartbeat(Default::default())),
    };
    let conflict = peer_router::send_peer_message(&a.daemon, ENV_B, id, other)
        .await
        .unwrap_err();
    assert!(
        conflict
            .message()
            .contains(v1::IssueCode::IdempotencyConflict.as_str_name()),
        "{conflict}"
    );
    assert_eq!(host_receipt(&b, id), Some(row));
}

/// B tracks account `acct` owned by A at epoch 1; the payload moves it to env-c at epoch 2.
async fn owner_changed(a: &Node, b: &Node) -> v1::PeerPayload {
    b.daemon
        .mesh()
        .install_credentials(Arc::new(credentials::LeaseStore::new(None)))
        .ok();
    b.daemon
        .host(|tx| {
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
    let signed = canon::purge_proof(&canon::PurgeProofFields {
        version: 1,
        transfer_id: "t1",
        account: "acct",
        old_owner_env: ENV_A,
        successor_env: ENV_C,
        old_epoch: 1,
        new_epoch: 2,
        purged_at_ms: 0,
        tombstone_digest: &digest,
    })
    .expect("canonical");
    v1::PeerPayload {
        kind: Some(v1::peer_payload::Kind::OwnerChanged(
            v1::CredentialOwnerChanged {
                account: "acct".into(),
                new_epoch: 2,
                new_owner_env: ENV_C.into(),
                proof: Some(v1::PurgeProof {
                    version: 1,
                    transfer_id: "t1".into(),
                    account: "acct".into(),
                    old_owner_env: ENV_A.into(),
                    successor_env: ENV_C.into(),
                    old_epoch: 1,
                    new_epoch: 2,
                    purged_at_ms: 0,
                    tombstone_digest: digest.to_vec(),
                    signature: canon::sign(&a.keys().ed25519, &signed).to_vec(),
                }),
            },
        )),
    }
}

async fn owner_epoch(node: &Node) -> i64 {
    node.daemon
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

fn receipt_phase(row: &v1::HostReceipt) -> v1::ReceiptPhase {
    row.receipt
        .as_ref()
        .map_or(v1::ReceiptPhase::Accepted, |receipt| receipt.phase())
}

#[tokio::test]
async fn a_crash_between_the_inbox_write_and_the_apply_moves_the_epoch_exactly_once() {
    let (a, b) = linked_pair().await;
    let change = owner_changed(&a, &b).await;
    let id = "owner_changed:acct:2";
    b.daemon
        .mesh()
        .failpoints()
        .crash(Point::PeerMessageAfterInbox);
    assert!(
        peer_router::send_peer_message(&a.daemon, ENV_B, id, change.clone())
            .await
            .is_err(),
        "no receipt before the apply"
    );
    let pending = host_receipt(&b, id).expect("the inbox row committed");
    assert_eq!(receipt_phase(&pending), v1::ReceiptPhase::Accepted);
    assert_eq!(owner_epoch(&b).await, 1, "the crash came before the apply");

    let healed = peer_router::send_peer_message(&a.daemon, ENV_B, id, change.clone())
        .await
        .expect("the retry applies");
    assert_eq!(healed.result, pending.r#ref);
    assert_eq!(owner_epoch(&b).await, 2);
    let again = peer_router::send_peer_message(&a.daemon, ENV_B, id, change)
        .await
        .expect("replay");
    assert_eq!(again.result, pending.r#ref);
    assert_eq!(
        (host_receipts(&b), owner_epoch(&b).await),
        (1, 2),
        "exactly once"
    );
}

/// A mission on `node`, created by the owner; its owner epoch is the one forwarded commands sign.
async fn mission(node: &Node) -> (String, u64) {
    let project = node
        .daemon
        .submit(
            &Actor::owner(),
            v1::UpsertProjectRequest {
                meta: common::meta(common::target(&node.env), 0),
                name: "atlas".into(),
                workspace_ref: Some(v1::Ref {
                    kind: "workspaces".into(),
                    id: "atlas".into(),
                    ..Default::default()
                }),
                settings: None,
            },
        )
        .await
        .expect("project");
    common::assert_accepted(&project);
    let project_id = project.result.expect("project ref").id;
    let created = node
        .daemon
        .submit(
            &Actor::owner(),
            v1::CreateMissionRequest {
                meta: common::meta(
                    v1::Target {
                        project_id: Some(project_id),
                        ..common::target(&node.env)
                    },
                    0,
                ),
                title: Some("gate mission".into()),
                runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
                interaction_mode: Some(v1::InteractionMode::Default as i32),
                worktree_policy: Some(v1::WorktreePolicy::IsolatedPerLane as i32),
                ..Default::default()
            },
        )
        .await
        .expect("mission");
    common::assert_accepted(&created);
    let id = created.result.expect("mission ref").id;
    let epoch = node
        .daemon
        .read(|s| s.internal.missions.get(&id).map(|m| m.owner_epoch))
        .expect("owner epoch");
    assert!(epoch >= 1);
    (id, epoch)
}

/// `device` archives `mission` on `target_env`, signed the way Track F's signer builds it:
/// `owner_epoch` is the mission's current epoch, and `dispatch_fence` is 0 on an undispatched lane.
fn archive_envelope(
    device: &Device,
    target_env: &str,
    mission: &(String, u64),
    request_id: &str,
    archived: bool,
    expires_at_ms: u64,
) -> v1::ForwardedCommandEnvelope {
    archive_envelope_at(
        device,
        target_env,
        mission,
        request_id,
        archived,
        expires_at_ms,
        0,
    )
}

/// [`archive_envelope`] with the mission revision the command expects, so it can be accepted.
fn archive_envelope_at(
    device: &Device,
    target_env: &str,
    mission: &(String, u64),
    request_id: &str,
    archived: bool,
    expires_at_ms: u64,
    expected_revision: u64,
) -> v1::ForwardedCommandEnvelope {
    let request = v1::ArchiveMissionRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: request_id.into(),
            target: Some(v1::Target {
                mission_id: Some(mission.0.clone()),
                owner_epoch: mission.1,
                ..common::target(target_env)
            }),
            device_id: device.id.clone(),
            expected_revision,
        }),
        archived,
    };
    let payload = request.encode_to_vec();
    let envelope = v1::ForwardedCommandEnvelope {
        meta: request.meta.clone(),
        device_id: device.id.clone(),
        principal_id: "owner".into(),
        target_env_id: target_env.into(),
        client_request_id: request_id.into(),
        owner_epoch: mission.1,
        operation_scope: Scope::Write.as_str().into(),
        canonical_command_sha256: canon::sha256(&payload).to_vec(),
        device_ed25519_sig: Vec::new(),
        command_payload: payload,
        method: mesh_rpc::forward::method_path(
            <v1::ArchiveMissionRequest as akort_daemon_runtime::daemon::Command>::METHOD,
        )
        .expect("forwardable")
        .into(),
        dispatch_fence: 0,
        expires_at: canon::timestamp_from_ms(expires_at_ms).ok(),
    };
    sign_envelope(envelope, &device.key)
}

fn sign_envelope(
    mut envelope: v1::ForwardedCommandEnvelope,
    key: &SigningKey,
) -> v1::ForwardedCommandEnvelope {
    let message = canon::forwarded_command(&canon::ForwardedCommandFields {
        device_id: &envelope.device_id,
        principal_id: &envelope.principal_id,
        target_env_id: &envelope.target_env_id,
        method: &envelope.method,
        payload: &envelope.command_payload,
        client_request_id: &envelope.client_request_id,
        owner_epoch: envelope.owner_epoch,
        dispatch_fence: envelope.dispatch_fence,
        operation_scope: &envelope.operation_scope,
        expires_at_ms: canon::timestamp_ms(envelope.expires_at.as_ref().expect("expiry"))
            .expect("ms"),
    });
    envelope.device_ed25519_sig = canon::sign(key, &message).to_vec();
    envelope
}

/// A gateway, a destination, and the same device keys paired with both over real TLS.
struct Mesh {
    a: Node,
    b: Node,
    phone: Device,
    /// The same phone keys, holding the bearer B issued for direct TLS.
    phone_b: Device,
    tablet: Device,
}

async fn device_mesh() -> Mesh {
    let (a, b) = linked_pair().await;
    let scopes = ["read", "write", "forward"];
    let phone = pair(&a, device_keys("phone", 3), &scopes).await;
    let phone_b = pair(&b, device_keys("phone", 3), &["read", "write"]).await;
    let tablet = pair(&a, device_keys("tablet", 13), &["read", "write"]).await;
    pair(&b, device_keys("tablet", 13), &["read", "write"]).await;
    Mesh {
        a,
        b,
        phone,
        phone_b,
        tablet,
    }
}

async fn forward_via(
    conn: &Conn,
    device: &Device,
    envelope: v1::ForwardedCommandEnvelope,
) -> Result<v1::Receipt, Status> {
    conn.mesh()
        .forward_signed_command(as_device(envelope, device))
        .await
        .map(tonic::Response::into_inner)
}

#[tokio::test]
async fn forwarded_commands_are_checked_at_the_gateway_and_re_proved_at_the_destination() {
    let m = device_mesh().await;
    let target = mission(&m.b).await;
    let gw = Conn::to(&m.a).await;
    let expires = m.a.now_ms() + 60_000;
    let rid = common::rid();
    let good = archive_envelope(&m.phone, ENV_B, &target, &rid, true, expires);

    let first = forward_via(&gw, &m.phone, good.clone())
        .await
        .expect("forwarded over IK");
    assert_eq!(first.client_request_id, rid);

    // Gateway ingress without `forward` is denied.
    let tablet_env = archive_envelope(&m.tablet, ENV_B, &target, &common::rid(), true, expires);
    let denied = forward_via(&gw, &m.tablet, tablet_env).await.unwrap_err();
    assert_eq!(denied.code(), Code::PermissionDenied, "{denied}");

    // Method or digest mismatch.
    let mut wrong_method = good.clone();
    wrong_method.method = mesh_rpc::forward::method_path(
        <v1::SendRequest as akort_daemon_runtime::daemon::Command>::METHOD,
    )
    .expect("forwardable")
    .into();
    let wrong_method = sign_envelope(wrong_method, &m.phone.key);
    let mut wrong_digest =
        archive_envelope(&m.phone, ENV_B, &target, &common::rid(), true, expires);
    wrong_digest.canonical_command_sha256 = canon::sha256(b"another payload").to_vec();
    let wrong_digest = sign_envelope(wrong_digest, &m.phone.key);
    for (name, bad) in [
        ("method mismatch", wrong_method),
        ("digest mismatch", wrong_digest),
    ] {
        let err = forward_via(&gw, &m.phone, bad).await.unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied, "{name}: {err}");
    }

    // A gateway-forged envelope (signed by A's own key, relayed over A's pinned session) fails at B.
    let forged = sign_envelope(
        archive_envelope(&m.phone, ENV_B, &target, &common::rid(), true, expires),
        &m.a.keys().ed25519,
    );
    let err = peer_router::relay_forward(&m.a.daemon, forged)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied, "{err}");

    // A replay returns the receipt until B revokes the device; then revocation wins before replay.
    assert_eq!(
        forward_via(&gw, &m.phone, good.clone())
            .await
            .expect("replay"),
        first
    );
    revoke_device(&m.b, "phone").await;
    let err = forward_via(&gw, &m.phone, good).await.unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied, "{err}");
    assert!(err.message().contains("revoked"), "{err}");
}

/// A running atlas agent with a fresh pin, as the MCP gateway tests set one up.
async fn ensure_agent(daemon: &AkortDaemon, agent_id: &str, role: &str) -> u64 {
    use akort_daemon_runtime::fixture::ids;
    let (agent_id, role) = (agent_id.to_owned(), role.to_owned());
    daemon
        .host(move |tx| {
            tx.remove::<v1::Pin>(&agent_id);
            let generation =
                akort_daemon_authz::agent_tokens::next_pin_generation(tx, &agent_id, 1)?;
            tx.put(v1::Pin {
                r#ref: Some(tx.make_ref("pins", &agent_id, generation)),
                agent_id: agent_id.clone(),
                generation,
                ..Default::default()
            });
            let record = v1::Agent {
                r#ref: Some(tx.make_ref("agents", &agent_id, 0)),
                thread_id: format!("thread-{agent_id}"),
                title: agent_id.clone(),
                role_key: role,
                state: Some(v1::AgentState::Running as i32),
                execution_environment_id: ids::ENV_LOCAL.into(),
                ..Default::default()
            };
            tx.internal().agents.insert(
                agent_id.clone(),
                akort_daemon_kernel::state::AgentMeta {
                    mission_id: ids::MISSION_LIVE.to_owned(),
                    turn_id: format!("turn-{agent_id}"),
                    ..Default::default()
                },
            );
            tx.put(record);
            Ok(generation)
        })
        .await
        .expect("host")
        .expect("agent")
}

fn uds_request<T>(body: T, device: &str, credential: &str) -> Request<T> {
    let mut request = Request::new(body);
    request
        .extensions_mut()
        .insert(ConnCtx::from_peer_transport(PeerTransport::UnixSocket));
    let headers = request.metadata_mut();
    headers.insert(DEVICE_HEADER, device.parse().expect("device"));
    headers.insert(CREDENTIAL_HEADER, credential.parse().expect("credential"));
    request
}

#[tokio::test]
async fn local_agent_and_legacy_device_authz_is_unchanged() {
    use akort_daemon_runtime::fixture::ids;
    use akort_rpc::v1::mission_service_server::MissionService;
    use akort_rpc::v1::peer_mesh_service_server::PeerMeshService;
    let dir = TestDir::new("t11-legacy");
    let daemon = common::open_seeded(&dir, common::clock());
    let service = AkortService::new(daemon.clone());
    let receipt = |device: &str| v1::ReceiptQuery {
        environment_id: ids::ENV_LOCAL.into(),
        device_id: device.into(),
        client_request_id: common::rid(),
    };

    // The legacy local device: owner session token on the owner socket, no mesh proof anywhere.
    let token = daemon.owner_session_token().to_owned();
    let lookup = service
        .get_receipt(uds_request(
            receipt("desktop-local"),
            "desktop-local",
            &token,
        ))
        .await
        .expect("a legacy device read needs no proof")
        .into_inner();
    assert!(matches!(
        lookup.lookup,
        Some(v1::receipt_lookup::Lookup::Absent(_))
    ));
    let revision = daemon
        .read(|s| {
            s.get::<v1::Mission>(ids::MISSION_LIVE)
                .and_then(|mission| mission.r#ref.as_ref())
                .map(|r| r.revision)
        })
        .expect("mission revision");
    let archived = service
        .archive_mission(uds_request(
            v1::ArchiveMissionRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: common::rid(),
                    target: Some(v1::Target {
                        mission_id: Some(ids::MISSION_LIVE.into()),
                        ..common::target(ids::ENV_LOCAL)
                    }),
                    device_id: "desktop-local".into(),
                    expected_revision: revision,
                }),
                archived: true,
            },
            "desktop-local",
            &token,
        ))
        .await
        .expect("a legacy device command needs no signed envelope")
        .into_inner();
    common::assert_accepted(&archived);
    let forward = service
        .forward_signed_command(uds_request(
            v1::ForwardedCommandEnvelope::default(),
            "desktop-local",
            &token,
        ))
        .await
        .unwrap_err();
    assert_eq!(forward.code(), Code::PermissionDenied, "{forward}");

    // A local agent: its bearer still authenticates and reads as before.
    let gateway = akort_daemon_mcp::mcp::McpGateway::new(
        daemon.clone(),
        akort_daemon_mcp::mcp::McpTokenAuthority::new().expect("authority"),
        akort_daemon_mcp::mcp::ExternalMcpPool::new(),
    );
    let agent_id = "agent-t11";
    let pin_generation = ensure_agent(&daemon, agent_id, "implementer").await;
    let owner_epoch = daemon
        .read(|s| {
            s.internal
                .missions
                .get(ids::MISSION_LIVE)
                .map(|m| m.owner_epoch)
        })
        .expect("mission");
    let bearer = gateway
        .authority()
        .mint_agent_token(
            &daemon,
            akort_daemon_mcp::mcp::MintTokenSpec {
                agent_id: agent_id.into(),
                role_key: "implementer".into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch,
                pin_generation,
            },
        )
        .await
        .expect("mint")
        .bearer()
        .to_owned();
    let agent_device = format!("agent:{agent_id}");
    let lookup = service
        .get_receipt(uds_request(receipt(&agent_device), &agent_device, &bearer))
        .await
        .expect("a local agent read needs no proof")
        .into_inner();
    assert!(matches!(
        lookup.lookup,
        Some(v1::receipt_lookup::Lookup::Absent(_))
    ));
    let forward = service
        .forward_signed_command(uds_request(
            v1::ForwardedCommandEnvelope::default(),
            &agent_device,
            &bearer,
        ))
        .await
        .unwrap_err();
    assert_eq!(forward.code(), Code::PermissionDenied, "{forward}");
}

// ---------------------------------------------------------------------------------------------
// Read binding (S5): gateway `h_cg`, destination `h_cd`, one-shot nonces
// ---------------------------------------------------------------------------------------------

fn receipt_query(device_id: &str, request_id: &str) -> Vec<u8> {
    v1::ReceiptQuery {
        environment_id: ENV_B.into(),
        device_id: device_id.into(),
        client_request_id: request_id.into(),
    }
    .encode_to_vec()
}

/// What a read proof covers besides identity and channel.
struct Covers<'a> {
    method: &'a str,
    request_sha256: [u8; 32],
    scope: [u8; 32],
    subscription_id: Option<&'a str>,
}

fn read_proof(
    device: &Device,
    now: u64,
    binding: [u8; 32],
    nonce: &[u8],
    covers: Covers<'_>,
) -> v1::DeviceReadProof {
    let Covers {
        method,
        request_sha256,
        scope,
        subscription_id,
    } = covers;
    let message = canon::device_read_proof(&canon::DeviceReadProofFields {
        device_id: &device.id,
        principal_id: "owner",
        destination_env_id: ENV_B,
        method,
        request_sha256: &request_sha256,
        subscription_id,
        interest_scope_digest: &scope,
        channel_binding_hash: &binding,
        read_nonce: nonce,
        issued_at_ms: now,
        expires_at_ms: now + 60_000,
    });
    v1::DeviceReadProof {
        device_id: device.id.clone(),
        principal_id: "owner".into(),
        destination_env_id: ENV_B.into(),
        subscription_id: subscription_id.map(str::to_owned),
        interest_scope_digest: scope.to_vec(),
        channel_binding_hash: binding.to_vec(),
        read_nonce: nonce.to_vec(),
        issued_at: canon::timestamp_from_ms(now).ok(),
        expires_at: canon::timestamp_from_ms(now + 60_000).ok(),
        device_ed25519_sig: canon::sign(&device.key, &message).to_vec(),
        method: method.into(),
        request_sha256: request_sha256.to_vec(),
    }
}

fn receipt_read_proof(
    device: &Device,
    now: u64,
    binding: [u8; 32],
    nonce: &[u8],
    payload: &[u8],
) -> v1::DeviceReadProof {
    let query = v1::ReceiptQuery::decode(payload).expect("query");
    read_proof(
        device,
        now,
        binding,
        nonce,
        Covers {
            method: peer_router::GET_RECEIPT_METHOD,
            request_sha256: canon::sha256(payload),
            scope: read_auth::receipt_scope_digest(&query),
            subscription_id: None,
        },
    )
}

/// A relayed challenge: `device` asks gateway `conn`'s host for a destination nonce.
async fn challenge_via(conn: &Conn, device: &Device) -> Result<Vec<u8>, Status> {
    let challenge = conn
        .env()
        .issue_read_challenge(as_device(
            v1::IssueReadChallengeRequest {
                device_id: device.id.clone(),
                destination_env_id: ENV_B.into(),
            },
            device,
        ))
        .await?
        .into_inner()
        .challenge
        .ok_or_else(|| Status::internal("no challenge"))?;
    assert_eq!(challenge.device_id, device.id);
    Ok(challenge.nonce)
}

/// A forwarded `GetReceipt` bound to `hop` (gateway `h_cg`) and to `challenge` (destination `h_cd`).
fn forwarded_read(
    device: &Device,
    hop: &Conn,
    now: u64,
    gateway_nonce: &[u8],
    challenge: &[u8],
    payload: Vec<u8>,
) -> v1::ForwardSignedReadRequest {
    let h_cd = canon::h_cd(canon::DestinationBinding::DestChallenge(challenge));
    v1::ForwardSignedReadRequest {
        read_proof: Some(receipt_read_proof(device, now, h_cd, challenge, &payload)),
        gateway_read_proof: Some(receipt_read_proof(
            device,
            now,
            hop.h_cg(),
            gateway_nonce,
            &payload,
        )),
        service_method: peer_router::GET_RECEIPT_METHOD.into(),
        request_payload: payload,
    }
}

async fn read_via(
    conn: &Conn,
    device: &Device,
    request: v1::ForwardSignedReadRequest,
) -> Result<v1::ReceiptLookup, Status> {
    let response = conn
        .mesh()
        .forward_signed_read(as_device(request, device))
        .await?
        .into_inner();
    assert!(
        response.cache_grant.is_some(),
        "the destination signs a cache grant"
    );
    Ok(v1::ReceiptLookup::decode(response.response_payload.as_slice()).expect("lookup"))
}

#[tokio::test]
async fn h_cg_binds_the_gateway_connection_and_h_cd_challenges_work_once() {
    let m = device_mesh().await;
    let (home, elsewhere) = (Conn::to(&m.a).await, Conn::to(&m.a).await);
    let challenge = challenge_via(&home, &m.phone)
        .await
        .expect("relayed challenge");
    let payload = receipt_query("phone", "r1");
    let now = m.a.now_ms();
    let request = forwarded_read(&m.phone, &home, now, &[1; 16], &challenge, payload.clone());

    let err = read_via(&elsewhere, &m.phone, request.clone())
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied, "{err}");
    assert_eq!(
        err.message(),
        "gateway read proof is bound to another connection"
    );

    let missing_gateway = v1::ForwardSignedReadRequest {
        gateway_read_proof: None,
        ..request.clone()
    };
    assert_eq!(
        read_via(&home, &m.phone, missing_gateway)
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );
    let miss_without_h_cd = v1::ForwardSignedReadRequest {
        read_proof: None,
        gateway_read_proof: Some(receipt_read_proof(
            &m.phone,
            now,
            home.h_cg(),
            &[2; 16],
            &payload,
        )),
        ..request.clone()
    };
    let err = read_via(&home, &m.phone, miss_without_h_cd)
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Unauthenticated, "{err}");
    assert_eq!(
        err.message(),
        "cache miss needs a destination-bound read_proof"
    );

    let lookup = read_via(&home, &m.phone, request)
        .await
        .expect("valid on its own connection");
    assert!(matches!(
        lookup.lookup,
        Some(v1::receipt_lookup::Lookup::Absent(_))
    ));

    let again = forwarded_read(&m.phone, &home, now, &[3; 16], &challenge, payload);
    let err = read_via(&home, &m.phone, again).await.unwrap_err();
    assert_eq!(err.message(), "read challenge is unknown, used or expired");
}

#[tokio::test]
async fn read_nonce_seen_rejects_reuse_across_connections_and_interests() {
    let m = device_mesh().await;
    let (first, second) = (Conn::to(&m.a).await, Conn::to(&m.a).await);
    let now = m.a.now_ms();
    let challenge = challenge_via(&first, &m.phone).await.expect("challenge");
    read_via(
        &first,
        &m.phone,
        forwarded_read(
            &m.phone,
            &first,
            now,
            &[7; 16],
            &challenge,
            receipt_query("phone", "r1"),
        ),
    )
    .await
    .expect("first use of the gateway nonce");

    let challenge = challenge_via(&second, &m.phone).await.expect("challenge");
    let other_interest = forwarded_read(
        &m.phone,
        &second,
        now,
        &[7; 16],
        &challenge,
        receipt_query("phone", "r2"),
    );
    let err = read_via(&second, &m.phone, other_interest)
        .await
        .unwrap_err();
    assert_eq!(
        err.message(),
        "read nonce already used",
        "another connection and interest"
    );

    // The same holds for a direct SyncEvents proof on B.
    let (direct_one, direct_two) = (Conn::to(&m.b).await, Conn::to(&m.b).await);
    let phone_b = &m.phone_b;
    let first_sub = direct_subscription(phone_b, &direct_one, m.b.now_ms(), &[8; 16], "i1", "");
    first_frame(&direct_one, phone_b, first_sub)
        .await
        .expect("admitted");
    let second_sub = direct_subscription(
        phone_b,
        &direct_two,
        m.b.now_ms(),
        &[8; 16],
        "i2",
        "missions",
    );
    let err = first_frame(&direct_two, phone_b, second_sub)
        .await
        .unwrap_err();
    assert_eq!(err.message(), "read nonce already used");
}

#[tokio::test]
async fn issue_read_challenge_direct_and_relayed() {
    let m = device_mesh().await;
    let gw = Conn::to(&m.a).await;
    challenge_via(&gw, &m.phone)
        .await
        .expect("relayed through the gateway");
    let err = challenge_via(
        &gw,
        &Device {
            id: "nobody".into(),
            ..m.phone.clone()
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err.code(), Code::PermissionDenied | Code::Unauthenticated),
        "{err}"
    );

    // Direct: the destination answers its live pinned relay itself.
    let session = peer_router::peer_session(&m.a.daemon, ENV_B)
        .await
        .expect("session");
    let direct = EnvironmentServiceClient::new(session.channel)
        .issue_read_challenge(v1::IssueReadChallengeRequest {
            device_id: "phone".into(),
            destination_env_id: ENV_B.into(),
        })
        .await
        .expect("direct challenge")
        .into_inner()
        .challenge
        .expect("challenge");
    assert_eq!(direct.device_id, "phone");
    let foreign = EnvironmentServiceClient::new(
        peer_router::peer_session(&m.a.daemon, ENV_B)
            .await
            .expect("session")
            .channel,
    )
    .issue_read_challenge(v1::IssueReadChallengeRequest {
        device_id: "phone".into(),
        destination_env_id: ENV_C.into(),
    })
    .await
    .unwrap_err();
    assert_ne!(foreign.code(), Code::Ok);
}

#[tokio::test]
async fn a_challenge_issued_through_gateway_g_cannot_be_redeemed_through_g2() {
    let m = device_mesh().await;
    let g2 = Node::open(ENV_C, wall_now_ms()).await;
    link(&g2, &m.b).await;
    let phone_g2 = pair(&g2, device_keys("phone", 3), &["read", "write", "forward"]).await;
    let (via_g, via_g2) = (Conn::to(&m.a).await, Conn::to(&g2).await);
    let challenge = challenge_via(&via_g, &m.phone)
        .await
        .expect("challenge via G");
    let now = m.a.now_ms();

    let elsewhere = forwarded_read(
        &phone_g2,
        &via_g2,
        now,
        &[1; 16],
        &challenge,
        receipt_query("phone", "r1"),
    );
    let err = read_via(&via_g2, &phone_g2, elsewhere).await.unwrap_err();
    assert_eq!(
        err.message(),
        "read challenge was issued to another channel"
    );

    let home = forwarded_read(
        &m.phone,
        &via_g,
        now,
        &[2; 16],
        &challenge,
        receipt_query("phone", "r1"),
    );
    read_via(&via_g, &m.phone, home)
        .await
        .expect("still redeemable through G");
}

async fn cached_grants(node: &Node) -> i64 {
    node.daemon
        .query_ledger(|sql| {
            Ok(
                sql.query_row("SELECT COUNT(*) FROM peer_snapshot_cache", [], |row| {
                    row.get(0)
                })?,
            )
        })
        .await
        .expect("cache rows")
}

#[tokio::test]
async fn a_cached_grant_is_re_verified_after_restart() {
    let mut m = device_mesh().await;
    let gw = Conn::to(&m.a).await;
    let challenge = challenge_via(&gw, &m.phone).await.expect("challenge");
    let payload = receipt_query("phone", "r1");
    read_via(
        &gw,
        &m.phone,
        forwarded_read(
            &m.phone,
            &gw,
            m.a.now_ms(),
            &[1; 16],
            &challenge,
            payload.clone(),
        ),
    )
    .await
    .expect("relayed read populates the cache");
    assert_eq!(
        cached_grants(&m.a).await,
        1,
        "the verified grant was stored"
    );

    m.a.restart().await;
    assert_eq!(
        cached_grants(&m.a).await,
        1,
        "the grant survives the restart"
    );
    let gw = Conn::to(&m.a).await;
    let query = v1::ReceiptQuery::decode(payload.as_slice()).expect("query");
    let sha = canon::sha256(&payload);
    let scope = read_auth::receipt_scope_digest(&query);
    let proof = receipt_read_proof(&m.phone, m.a.now_ms(), gw.h_cg(), &[2; 16], &payload);
    let ctx = ConnCtx {
        locality: Locality::Remote,
        transport: Transport::Tls,
        binding: ChannelBinding::TlsExporter(gw.exporter),
        mesh_peer: None,
        device_static: None,
    };
    let hit = read_auth::authorize_gateway_read(
        &m.a.daemon,
        &ctx,
        &Actor::device("owner", "phone"),
        GatewayReadRequest {
            gateway_read_proof: Some(&proof),
            read_proof: None,
            read: ReadRequest {
                method: peer_router::GET_RECEIPT_METHOD,
                request_sha256: &sha,
                scope: Scope::Read,
                scope_digest: &scope,
            },
            live_tail: false,
        },
    )
    .await
    .expect("cache hit after restart");

    let GatewayRead::Hit { grant, .. } = hit else {
        panic!("a cache hit after restart: {hit:?}");
    };
    assert_eq!(
        (grant.device_id.as_str(), grant.principal_id.as_str()),
        ("phone", "owner"),
        "the reloaded grant is re-verified against B's pin for this device"
    );

    // A cached grant whose signature no longer verifies is not a hit after a restart, and is dropped.
    m.a.daemon
        .host(|tx| {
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
    m.a.restart().await;
    let gw = Conn::to(&m.a).await;
    let ctx = ConnCtx {
        binding: ChannelBinding::TlsExporter(gw.exporter),
        ..ctx
    };
    let proof = receipt_read_proof(&m.phone, m.a.now_ms(), gw.h_cg(), &[4; 16], &payload);
    let miss = read_auth::authorize_gateway_read(
        &m.a.daemon,
        &ctx,
        &Actor::device("owner", "phone"),
        GatewayReadRequest {
            gateway_read_proof: Some(&proof),
            read_proof: None,
            read: ReadRequest {
                method: peer_router::GET_RECEIPT_METHOD,
                request_sha256: &sha,
                scope: Scope::Read,
                scope_digest: &scope,
            },
            live_tail: false,
        },
    )
    .await
    .expect_err("a tampered grant is never served");
    assert_eq!(
        miss.message(),
        "cache miss needs a destination-bound read_proof"
    );

    // Refill through the real path, then revoking the device evicts its rows.
    let challenge = challenge_via(&gw, &m.phone).await.expect("challenge");
    read_via(
        &gw,
        &m.phone,
        forwarded_read(
            &m.phone,
            &gw,
            m.a.now_ms(),
            &[5; 16],
            &challenge,
            payload.clone(),
        ),
    )
    .await
    .expect("relayed read refills the cache");
    assert_eq!(cached_grants(&m.a).await, 1);
    revoke_device(&m.a, "phone").await;
    assert_eq!(
        cached_grants(&m.a).await,
        0,
        "revoke evicts the cached grant"
    );
    let proof = receipt_read_proof(&m.phone, m.a.now_ms(), gw.h_cg(), &[3; 16], &payload);
    assert!(
        read_auth::authorize_gateway_read(
            &m.a.daemon,
            &ctx,
            &Actor::device("owner", "phone"),
            GatewayReadRequest {
                gateway_read_proof: Some(&proof),
                read_proof: None,
                read: ReadRequest {
                    method: peer_router::GET_RECEIPT_METHOD,
                    request_sha256: &sha,
                    scope: Scope::Read,
                    scope_digest: &scope,
                },
                live_tail: false,
            },
        )
        .await
        .is_err()
    );
}

// ---------------------------------------------------------------------------------------------
// SyncEvents
// ---------------------------------------------------------------------------------------------

fn subscription(env: &str, interest: &str, collection: &str) -> v1::SubscribeRequest {
    v1::SubscribeRequest {
        interest_id: interest.into(),
        generation: 1,
        collection: collection.into(),
        target: Some(common::target(env)),
        ..Default::default()
    }
}

fn subscribe_sha256(request: &v1::SubscribeRequest) -> [u8; 32] {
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
    canon::subscribe_request_sha256(&canon::SubscribeRequestFields {
        interest_id: &request.interest_id,
        generation: request.generation,
        target,
        collection: &request.collection,
        filter: &request.filter,
        after_cursor: request.after_cursor,
        stream_epoch: request.stream_epoch.as_deref(),
    })
}

fn subscribe_proof(
    device: &Device,
    now: u64,
    binding: [u8; 32],
    nonce: &[u8],
    request: &v1::SubscribeRequest,
) -> v1::DeviceReadProof {
    read_proof(
        device,
        now,
        binding,
        nonce,
        Covers {
            method: canon::SYNC_EVENTS_METHOD,
            request_sha256: subscribe_sha256(request),
            scope: read_auth::subscribe_request_scope_digest(request),
            subscription_id: Some(&request.interest_id),
        },
    )
}

/// A direct subscribe to B bound to `conn`'s exporter (`h_cg`, since B terminates that TLS).
fn direct_subscription(
    device: &Device,
    conn: &Conn,
    now: u64,
    nonce: &[u8],
    interest: &str,
    collection: &str,
) -> v1::SubscribeRequest {
    let mut request = subscription(ENV_B, interest, collection);
    request.read_proof = Some(subscribe_proof(device, now, conn.h_cg(), nonce, &request));
    request
}

type Frames = tonic::Streaming<v1::ServerFrame>;

async fn open_stream(
    conn: &Conn,
    device: &Device,
    request: v1::SubscribeRequest,
) -> Result<(mpsc::Sender<v1::ClientFrame>, Frames), Status> {
    let (tx, rx) = mpsc::channel(4);
    tx.send(v1::ClientFrame {
        frame: Some(v1::client_frame::Frame::Subscribe(request)),
    })
    .await
    .expect("queue subscribe");
    let frames = conn
        .events()
        .sync_events(as_device(
            tokio_stream::wrappers::ReceiverStream::new(rx),
            device,
        ))
        .await?
        .into_inner();
    Ok((tx, frames))
}

async fn next_frame(frames: &mut Frames) -> Result<v1::server_frame::Frame, Status> {
    within("a frame", frames.message())
        .await?
        .and_then(|frame| frame.frame)
        .ok_or_else(|| Status::cancelled("stream ended"))
}

async fn first_frame(
    conn: &Conn,
    device: &Device,
    request: v1::SubscribeRequest,
) -> Result<v1::server_frame::Frame, Status> {
    let (_tx, mut frames) = open_stream(conn, device, request).await?;
    next_frame(&mut frames).await
}

async fn first_error(frames: &mut Frames) -> Status {
    loop {
        if let Err(status) = next_frame(frames).await {
            return status;
        }
    }
}

/// B with phone and tablet paired directly over TLS (each holding a bearer on B).
async fn direct_host() -> (Node, Device, Device) {
    let b = Node::open(ENV_B, wall_now_ms()).await;
    let phone = pair(&b, device_keys("phone", 3), &["read", "write"]).await;
    let tablet = pair(&b, device_keys("tablet", 13), &["read", "write"]).await;
    (b, phone, tablet)
}

#[tokio::test]
async fn a_direct_tls_device_subscribes_to_its_own_host_but_bearer_x_with_device_y_proof_is_denied()
{
    let (b, phone, tablet) = direct_host().await;
    let (home, other) = (Conn::to(&b).await, Conn::to(&b).await);
    let request = direct_subscription(&phone, &home, b.now_ms(), &[1; 16], "i", "");
    assert!(matches!(
        first_frame(&home, &phone, request)
            .await
            .expect("admitted on its own connection"),
        v1::server_frame::Frame::Ready(_)
    ));

    let moved = direct_subscription(&phone, &home, b.now_ms(), &[2; 16], "i", "");
    assert!(
        first_frame(&other, &phone, moved.clone()).await.is_err(),
        "h_cg of another connection"
    );
    let err = first_frame(&home, &tablet, moved).await.unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied, "{err}");
    assert_eq!(err.message(), "read proof does not belong to the caller");
}

#[tokio::test]
async fn sync_events_proves_subscribe_and_replay_and_checks_live_frames() {
    let (b, phone, _) = direct_host().await;
    let conn = Conn::to(&b).await;
    mission(&b).await;

    let mut unproved = subscription(ENV_B, "i", "");
    unproved.after_cursor = Some(0);
    assert_eq!(
        first_frame(&conn, &phone, unproved)
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated
    );

    let mut replay = subscription(ENV_B, "i", "");
    replay.after_cursor = Some(0);
    replay.read_proof = Some(subscribe_proof(
        &phone,
        b.now_ms(),
        conn.h_cg(),
        &[1; 16],
        &replay,
    ));
    let (tx, mut frames) = open_stream(&conn, &phone, replay)
        .await
        .expect("replay admitted");
    let mut replayed = 0;
    loop {
        match next_frame(&mut frames).await.expect("replay frame") {
            v1::server_frame::Frame::Delta(_) => replayed += 1,
            v1::server_frame::Frame::CaughtUp(_) => break,
            _ => {}
        }
    }
    assert!(replayed > 0, "the proved replay carries history");

    mission(&b).await;
    loop {
        match next_frame(&mut frames).await.expect("live frame") {
            v1::server_frame::Frame::Delta(_) => break,
            _ => continue,
        }
    }

    // A resubscribe on the same stream needs its own proof.
    let mut resubscribe = subscription(ENV_B, "i", "");
    resubscribe.generation = 2;
    tx.send(v1::ClientFrame {
        frame: Some(v1::client_frame::Frame::Subscribe(resubscribe)),
    })
    .await
    .expect("resubscribe");
    assert_eq!(first_error(&mut frames).await.code(), Code::Unauthenticated);
}

#[tokio::test]
async fn sync_events_tear_down_on_expiry_or_revoke() {
    let (b, phone, _) = direct_host().await;
    let conn = Conn::to(&b).await;
    let request = direct_subscription(&phone, &conn, b.now_ms(), &[1; 16], "i", "");
    let (_tx, mut frames) = open_stream(&conn, &phone, request).await.expect("open");
    next_frame(&mut frames).await.expect("ready");
    b.advance(61_000);
    assert_eq!(
        first_error(&mut frames).await.message(),
        "read proof expired"
    );

    let conn = Conn::to(&b).await;
    let request = direct_subscription(&phone, &conn, b.now_ms(), &[2; 16], "i", "");
    let (_tx, mut frames) = open_stream(&conn, &phone, request).await.expect("open");
    next_frame(&mut frames).await.expect("ready");
    revoke_device(&b, "phone").await;
    assert_eq!(
        first_error(&mut frames).await.code(),
        Code::PermissionDenied
    );
}

fn tls_ctx(exporter: [u8; 32]) -> ConnCtx {
    ConnCtx {
        locality: Locality::Remote,
        transport: Transport::Tls,
        binding: ChannelBinding::TlsExporter(exporter),
        mesh_peer: None,
        device_static: None,
    }
}

/// An in-process stream on a real daemon, left unpolled so frames queue.
fn queued_stream(
    b: &Node,
    device: &Device,
    request: v1::SubscribeRequest,
    exporter: [u8; 32],
) -> (
    mpsc::Sender<Result<v1::ClientFrame, Status>>,
    akort_daemon_runtime::stream::Outbound,
) {
    let (tx, rx) = mpsc::channel(4);
    tx.try_send(Ok(v1::ClientFrame {
        frame: Some(v1::client_frame::Frame::Subscribe(request)),
    }))
    .expect("queue");
    let frames = akort_daemon_runtime::stream::sync_events(
        b.daemon.clone(),
        Actor::device("owner", device.id.clone()),
        tls_ctx(exporter),
        tokio_stream::wrappers::ReceiverStream::new(rx),
    );
    (tx, frames)
}

fn exporter_subscription(
    device: &Device,
    exporter: [u8; 32],
    now: u64,
    nonce: &[u8],
) -> v1::SubscribeRequest {
    let mut request = subscription(ENV_B, "i", "");
    request.after_cursor = Some(0);
    let binding = canon::h_cg(canon::GatewayBinding::TlsExporter(&exporter));
    request.read_proof = Some(subscribe_proof(device, now, binding, nonce, &request));
    request
}

#[tokio::test]
async fn a_downgrade_drops_every_queued_frame() {
    let (b, phone, _) = direct_host().await;
    let (_tx, mut frames) = queued_stream(
        &b,
        &phone,
        exporter_subscription(&phone, [5; 32], b.now_ms(), &[1; 16]),
        [5; 32],
    );
    // Drain the replay up to CaughtUp, so everything after it is live.
    loop {
        let frame = within("replay", frames.next())
            .await
            .expect("item")
            .expect("admitted");
        if matches!(frame.frame, Some(v1::server_frame::Frame::CaughtUp(_))) {
            break;
        }
    }
    // Park the interest right after it queues a live delta, so that frame sits unpolled in Outbound.
    let queued = b
        .daemon
        .mesh()
        .failpoints()
        .barrier(Point::StreamAfterLiveQueue);
    mission(&b).await;
    within("a live delta queued", queued.reached()).await;
    // Downgrade, then poll at once: no other task runs in between, so only the per-frame check stands
    // between the queued delta and the client.
    b.daemon.mesh().bump_authz_epoch("phone");
    let first = frames.next().await;
    queued.release();
    match first {
        Some(Err(status)) => {
            assert_eq!(status.code(), Code::PermissionDenied, "{status}");
            assert_eq!(status.message(), "read access changed or expired");
        }
        other => panic!("a queued frame leaked past the downgrade: {other:?}"),
    }
    assert!(
        within("the end", frames.next()).await.is_none(),
        "queued frames are gone"
    );
}

#[tokio::test]
async fn a_frame_queued_before_expiry_is_dropped_at_emission() {
    let (b, phone, _) = direct_host().await;
    let (tx, mut frames) = queued_stream(
        &b,
        &phone,
        exporter_subscription(&phone, [6; 32], b.now_ms(), &[1; 16]),
        [6; 32],
    );
    let ready = within("ready", frames.next())
        .await
        .expect("item")
        .expect("admitted");
    assert!(matches!(
        ready.frame,
        Some(v1::server_frame::Frame::Ready(_))
    ));
    let mut first = within("caught up", frames.next()).await;
    assert!(matches!(first, Some(Ok(_))), "{first:?}");
    // A live delta is queued while the proof is current, then the proof expires before it is polled.
    // Park the interest right after it queues a live delta, so that frame is in Outbound before expiry.
    let queued = b
        .daemon
        .mesh()
        .failpoints()
        .barrier(Point::StreamAfterLiveQueue);
    mission(&b).await;
    within("a live delta queued", queued.reached()).await;
    b.boot.advance(Duration::from_millis(60_001));
    // The stream task returns (closing its inbound half) only after the lapse marked the gate expired.
    within("the lapse ending the stream", tx.closed()).await;
    queued.release();
    first = within("an item", frames.next()).await;
    match first {
        // The barrier proved a delta was queued; ending the stream drops it unemitted (an expired
        // gate ends at emission, a retired one is skipped), so the first item is the denial.
        Some(Err(status)) => assert_eq!(status.code(), Code::PermissionDenied, "{status}"),
        other => panic!("a frame queued before expiry was emitted after it: {other:?}"),
    }
    assert!(within("the end", frames.next()).await.is_none());
}

#[tokio::test]
async fn a_peer_environment_subscribe_goes_through_the_gateway() {
    let m = device_mesh().await;
    let gw = Conn::to(&m.a).await;
    let challenge = challenge_via(&gw, &m.phone).await.expect("challenge");
    let now = m.a.now_ms();
    let mut request = subscription(ENV_B, "i", "");
    let h_cd = canon::h_cd(canon::DestinationBinding::DestChallenge(&challenge));
    request.read_proof = Some(subscribe_proof(&m.phone, now, h_cd, &challenge, &request));
    let unproved_hop = request.clone();
    request.gateway_read_proof = Some(subscribe_proof(
        &m.phone,
        now,
        gw.h_cg(),
        &[9; 16],
        &request,
    ));

    assert_eq!(
        first_frame(&gw, &m.phone, unproved_hop)
            .await
            .unwrap_err()
            .code(),
        Code::Unauthenticated,
        "the gateway hop needs its own h_cg proof"
    );
    assert!(matches!(
        first_frame(&gw, &m.phone, request)
            .await
            .expect("relayed to B"),
        v1::server_frame::Frame::Ready(_)
    ));
}

// ---------------------------------------------------------------------------------------------
// Receipts
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn receipts_converge_across_paths_and_stay_with_the_device_that_owns_them() {
    let m = device_mesh().await;
    let target = mission(&m.b).await;
    let gw = Conn::to(&m.a).await;
    let rid = common::rid();
    let forwarded = forward_via(
        &gw,
        &m.phone,
        archive_envelope(&m.phone, ENV_B, &target, &rid, true, m.a.now_ms() + 60_000),
    )
    .await
    .expect("forwarded write");

    // Direct path: the destination's own GetReceipt as the device.
    let direct =
        m.b.daemon
            .get_receipt(
                &Actor::device("owner", "phone"),
                v1::ReceiptQuery {
                    environment_id: ENV_B.into(),
                    device_id: "phone".into(),
                    client_request_id: rid.clone(),
                },
            )
            .await
            .expect("direct lookup");
    // Gateway path: a forwarded, proof-bound GetReceipt.
    let challenge = challenge_via(&gw, &m.phone).await.expect("challenge");
    let via_gateway = read_via(
        &gw,
        &m.phone,
        forwarded_read(
            &m.phone,
            &gw,
            m.a.now_ms(),
            &[1; 16],
            &challenge,
            receipt_query("phone", &rid),
        ),
    )
    .await
    .expect("gateway lookup");
    let Some(v1::receipt_lookup::Lookup::Receipt(stored)) = direct.lookup.clone() else {
        panic!("direct path found no receipt: {direct:?}");
    };
    assert_eq!(stored, forwarded);
    assert_eq!(via_gateway, direct, "direct and gateway paths converge");

    // Device B under the same principal, holding every scope a replay or read needs, can neither
    // read device A's receipt nor replay it: the rejection comes from receipt ownership.
    let laptop = pair(
        &m.a,
        device_keys("laptop", 33),
        &["read", "write", "forward"],
    )
    .await;
    pair(&m.b, device_keys("laptop", 33), &["read", "write"]).await;
    let err =
        m.b.daemon
            .get_receipt(
                &Actor::device("owner", "laptop"),
                v1::ReceiptQuery {
                    environment_id: ENV_B.into(),
                    device_id: "phone".into(),
                    client_request_id: rid.clone(),
                },
            )
            .await
            .unwrap_err();
    assert_eq!(err.message(), "cross-device receipt access denied");
    let challenge = challenge_via(&gw, &laptop).await.expect("laptop challenge");
    let err = read_via(
        &gw,
        &laptop,
        forwarded_read(
            &laptop,
            &gw,
            m.a.now_ms(),
            &[2; 16],
            &challenge,
            receipt_query("phone", &rid),
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(err.message(), "cross-device receipt access denied", "{err}");
    // Device B's OWN command with device A's client_request_id (on its own mission, so it can
    // succeed): it must run and store B's own receipt, never select A's or collide with it.
    let own_target = mission(&m.b).await;
    let own_revision =
        m.b.daemon
            .read(|s| {
                s.get::<v1::Mission>(&own_target.0)
                    .and_then(|mission| mission.r#ref.as_ref())
                    .map(|r| r.revision)
            })
            .expect("mission revision");
    let own = forward_via(
        &gw,
        &laptop,
        archive_envelope_at(
            &laptop,
            ENV_B,
            &own_target,
            &rid,
            true,
            m.a.now_ms() + 60_000,
            own_revision,
        ),
    )
    .await
    .expect("device B's own command with the same request id runs");
    common::assert_accepted(&own);
    assert_eq!(own.client_request_id, rid);
    assert_eq!(
        own.target.as_ref().and_then(|t| t.mission_id.as_deref()),
        Some(own_target.0.as_str()),
        "B's receipt is for B's command"
    );
    assert_ne!(
        own.result, forwarded.result,
        "a different receipt ref from A's"
    );
    assert_ne!(
        own.committed_at, forwarded.committed_at,
        "a separately committed receipt"
    );
    let owned =
        m.b.daemon
            .get_receipt(
                &Actor::device("owner", "laptop"),
                v1::ReceiptQuery {
                    environment_id: ENV_B.into(),
                    device_id: "laptop".into(),
                    client_request_id: rid.clone(),
                },
            )
            .await
            .expect("B's receipt");
    assert_eq!(
        owned.lookup,
        Some(v1::receipt_lookup::Lookup::Receipt(own.clone())),
        "the stored receipt is B's own"
    );
    let still =
        m.b.daemon
            .get_receipt(
                &Actor::device("owner", "phone"),
                v1::ReceiptQuery {
                    environment_id: ENV_B.into(),
                    device_id: "phone".into(),
                    client_request_id: rid.clone(),
                },
            )
            .await
            .expect("phone's receipt");
    assert_eq!(still, direct, "device A's receipt is untouched");

    // A digest conflict on the same request id, and a stale owner epoch.
    let conflict = forward_via(
        &gw,
        &m.phone,
        archive_envelope(&m.phone, ENV_B, &target, &rid, false, m.a.now_ms() + 60_000),
    )
    .await;
    let conflicted = match &conflict {
        Ok(receipt) => {
            receipt.issue.as_ref().and_then(|issue| issue.code)
                == Some(v1::IssueCode::IdempotencyConflict as i32)
        }
        Err(status) => {
            status.message().contains("IDEMPOTENCY") || status.code() == Code::AlreadyExists
        }
    };
    assert!(conflicted, "{conflict:?}");
    let older = (target.0.clone(), target.1 - 1);
    let err = forward_via(
        &gw,
        &m.phone,
        archive_envelope(
            &m.phone,
            ENV_B,
            &older,
            &common::rid(),
            true,
            m.a.now_ms() + 60_000,
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied, "{err}");
    assert!(err.message().contains("owner_epoch is stale"), "{err}");
    let stale = (target.0.clone(), target.1 + 1);
    let err = forward_via(
        &gw,
        &m.phone,
        archive_envelope(
            &m.phone,
            ENV_B,
            &stale,
            &common::rid(),
            true,
            m.a.now_ms() + 60_000,
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied, "{err}");
    assert!(err.message().contains("owner_epoch"), "{err}");
}

// ---------------------------------------------------------------------------------------------
// Throughput (throughput only, not CPU)
// ---------------------------------------------------------------------------------------------

const PAYLOAD: usize = 64 << 20;
const RUNS: usize = 5;
const CHUNK: usize = 64 << 10;

/// Reads everything the client sends, then answers one byte.
async fn sink_server(node: &Node) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let runtime = node.daemon.mesh().clone();
    let keys = node.keys();
    tokio::spawn(async move {
        let acceptor = transport::acceptor(&keys).expect("acceptor");
        while let Ok((tcp, _)) = listener.accept().await {
            let io = transport::accept_connection(tcp, &acceptor, &keys, &runtime).await;
            let Ok(mut io) = io else { continue };
            tokio::spawn(async move {
                let mut buf = vec![0; CHUNK];
                let mut total = 0;
                while total < PAYLOAD {
                    match io.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => total += n,
                    }
                }
                let _ = io.write_all(&[1]).await;
                let _ = io.flush().await;
            });
        }
    });
    addr
}

async fn pump<S: AsyncRead + AsyncWrite + Unpin>(mut io: S) -> Duration {
    let chunk = vec![0x5a; CHUNK];
    let started = Instant::now();
    for _ in 0..PAYLOAD / CHUNK {
        io.write_all(&chunk).await.expect("write");
    }
    io.flush().await.expect("flush");
    let mut done = [0u8; 1];
    io.read_exact(&mut done).await.expect("ack");
    started.elapsed()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mesh_throughput_is_at_least_half_of_plain_tls() {
    let (a, b) = linked_pair().await;
    let addr = sink_server(&b).await;
    let clock = ClientClock::at(0);
    // Interleaved runs of PAYLOAD bytes each way; the gate is the median per-run ratio.
    let mut ratios = Vec::with_capacity(RUNS);
    for _ in 0..RUNS {
        let plain = connect_with(
            addr,
            client_config(Arc::new(Pinned(b.spki())), &clock, &[tls::ALPN_H2]),
        )
        .await
        .expect("plain tls");
        let plain = pump(plain).await;
        let tls = connect_with(
            addr,
            client_config(Arc::new(Pinned(b.spki())), &clock, &[tls::ALPN_MESH]),
        )
        .await
        .expect("mesh tls");
        let (stream, _) = noise::initiate(tls, &a.keys().noise, &b.keys().noise.public)
            .await
            .expect("IK");
        let mesh = pump(stream).await;
        ratios.push(plain.as_secs_f64() / mesh.as_secs_f64());
    }
    ratios.sort_by(f64::total_cmp);
    let ratio = ratios[RUNS / 2];
    eprintln!(
        "{} MiB × {RUNS} runs, mesh/plain throughput ratios {ratios:.2?}, median {ratio:.2}",
        PAYLOAD >> 20
    );
    assert!(ratio >= 0.5, "mesh throughput {ratio:.2}× plain TLS");
}

// ---------------------------------------------------------------------------------------------
// Revocation closes live sessions
// ---------------------------------------------------------------------------------------------

/// A server stream parked on `session` with nothing to send; it ends only if the connection dies.
async fn parked(channel: Channel) -> Frames {
    let (tx, rx) = mpsc::channel::<v1::ClientFrame>(1);
    std::mem::forget(tx);
    EventStreamServiceClient::new(channel)
        .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .expect("open")
        .into_inner()
}

#[tokio::test]
async fn revoking_a_pin_closes_the_live_accepted_and_dialed_sessions() {
    // Accepted side: B revokes A, and the session A dialed into B dies.
    let (a, b) = linked_pair().await;
    let session = peer_router::peer_session(&a.daemon, ENV_B)
        .await
        .expect("session");
    let mut frames = parked(session.channel.clone()).await;
    revoke_pin(&b, ENV_A).await;
    assert!(
        within("the accepted session closing", frames.message())
            .await
            .is_err()
    );

    // Dialed side: A revokes B, and A's own dialed session dies.
    let (a, b) = linked_pair().await;
    let session = peer_router::peer_session(&a.daemon, ENV_B)
        .await
        .expect("session");
    let mut frames = parked(session.channel.clone()).await;
    revoke_pin(&a, ENV_B).await;
    assert!(
        within("the dialed session closing", frames.message())
            .await
            .is_err()
    );
    assert_eq!(
        peer_router::peer_session(&a.daemon, ENV_B)
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    drop(b);
}

#[tokio::test]
async fn revoking_a_device_closes_its_live_noise_session_and_its_streams() {
    let (b, phone, _) = direct_host().await;

    // A live CoordNoise session admitted for the device's static, over a real IK handshake.
    let device_static = StaticKeypair::generate().expect("device static");
    let grant = DeviceGrant {
        device_id: "phone-coord".into(),
        principal_id: "owner".into(),
        ed25519_pub: SigningKey::from_bytes(&[44; 32]).verifying_key().to_bytes(),
        x25519_pub: device_static.public,
        scopes: ScopeSet::of(&[Scope::Read]),
        revoked: false,
    };
    b.daemon
        .host(move |tx| mesh::insert_device_key(tx, &grant, b"cert", 0).map(drop))
        .await
        .expect("host")
        .expect("grant");
    let (client_io, server_io) = tokio::io::duplex(64 << 10);
    let host_noise = b.keys().noise.public;
    let host = b.keys();
    let (initiated, responded) = tokio::join!(
        noise::initiate(client_io, &device_static, &host_noise),
        noise::respond(server_io, &host.noise),
    );
    let (_client, _) = initiated.expect("device IK");
    let (stream, session) = responded.expect("host IK");
    let admission =
        transport::admit_ik(b.daemon.mesh(), &session, Transport::CoordNoise).expect("admitted");
    let mut io = transport::MeshIo::admitted(stream, b.daemon.mesh(), admission);
    let read = tokio::spawn(async move {
        let mut buf = [0u8; 1];
        io.read(&mut buf).await
    });
    revoke_device(&b, "phone-coord").await;
    let error = within("the device session closing", read)
        .await
        .expect("join")
        .expect_err("revoked");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);

    // A direct TLS device's live stream ends too, and its bearer stops working.
    let conn = Conn::to(&b).await;
    let request = direct_subscription(&phone, &conn, b.now_ms(), &[1; 16], "i", "");
    let (_tx, mut frames) = open_stream(&conn, &phone, request).await.expect("open");
    next_frame(&mut frames).await.expect("ready");
    revoke_device(&b, "phone").await;
    assert_eq!(
        first_error(&mut frames).await.code(),
        Code::PermissionDenied
    );
    let err = conn
        .missions()
        .get_receipt(as_device(
            v1::ReceiptQuery {
                environment_id: ENV_B.into(),
                device_id: "phone".into(),
                client_request_id: common::rid(),
            },
            &phone,
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
}
