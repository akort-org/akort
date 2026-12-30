#![cfg(feature = "mesh-test-hooks")]
//! K3 · `coordination_e2ee_wire`: the repo-level real-crypto proof against the spawned
//! `coordination-server` binary. Every byte the relay sees passes a TLS-terminating tap, and the
//! daemon's relay link and HTTP client are wrapped so the test waits on events, never on time.
//!
//! Accepted residual: the zero-knowledge scans do not cover the Mode 2 `PairStartResponse`
//! metadata (audience, scopes, direct-SPKI hash) that pairing frames carry past the relay.
//!
//! The two daemon→daemon legs run both daemons against the spawned relay behind the same tap.

mod common;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command as Process, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use akort_client::identity::{DeviceKeys, ForwardOptions, sign_forwarded_command};
use akort_client::{
    AkortClient, BackendMode, ClientError, Command, ConnectedClient, DeviceSigner, GrpcTransport,
    Inbound, PairingInput, connect_with_auth,
};
use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::identity::{Actor, PeerTransport};
use akort_daemon_kernel::mesh::clock::FakeBootClock;
use akort_daemon_kernel::mesh::push::WakeKind;
use akort_daemon_kernel::mesh::{ChannelBinding, ConnCtx, PeerPin, Transport, pin_peer};
use akort_daemon_mesh::coord_tunnel::{
    self, CoordConfig, CoordHttp, CoordTunnel, HttpReply, HttpRequest, HyperHttp, PushPlatform,
    TunnelConnector, TunnelLink, WakePrivacy,
};
use akort_daemon_mesh::{pairing, peer_router};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::ids;
use akort_daemon_runtime::mesh_rpc;
use akort_mesh::tunnel::{
    DeliveryCursor, SignalKind, TunnelClient, TunnelConfig, TunnelError, TunnelEvent,
};
use akort_proto::v1;
use akort_proto::v1::client_frame::Frame as Out;
use akort_proto::v1::server_frame::Frame as In;
use akort_rpc::v1::environment_service_client::EnvironmentServiceClient;
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use parking_lot::Mutex;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio_stream::StreamExt;
use zeroize::Zeroizing;

use common::TestDir;

/// Shared with K2's leak detector: source, a prompt, a path and a credential.
const MARKERS: [&str; 4] = [
    "fn secret_code()",
    "PROMPT: refactor auth",
    "/home/user/repo/src/main.rs",
    "sk-ant-oauth-REFRESH",
];
/// A prompt carrying every marker; it crosses the relay only inside Noise.
const SECRET_PROMPT: &str = "PROMPT: refactor auth in /home/user/repo/src/main.rs so fn secret_code() drops sk-ant-oauth-REFRESH";
const EVENT_DEADLINE: Duration = Duration::from_secs(30);
const OPERATOR_SEED: [u8; 32] = [7; 32];

// ---------------------------------------------------------------- relay process

/// Builds the relay from its current sources once per test process, so a stale binary never
/// masks a relay regression. `AKORT_COORD_SERVER_BIN` names a binary the caller built itself.
fn relay_binary() -> PathBuf {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    if let Some(path) = std::env::var_os("AKORT_COORD_SERVER_BIN") {
        return path.into();
    }
    BUILT
        .get_or_init(|| {
            let manifest =
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../apps/coordination-server");
            let status = Process::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
                .args(["build", "--quiet", "--manifest-path"])
                .arg(manifest.join("Cargo.toml"))
                .status()
                .expect("spawn cargo build for coordination-server");
            assert!(status.success(), "coordination-server build failed");
            manifest.join("target/debug/coordination-server")
        })
        .clone()
}

/// One `coordination-server` process on an ephemeral port; killed on drop.
struct Relay {
    child: Child,
    addr: SocketAddr,
    log: Arc<Mutex<Vec<String>>>,
}

impl Relay {
    async fn spawn() -> Self {
        init_tracing();
        let mut child = Process::new(relay_binary())
            .env_clear()
            .env("COORD_BIND", "127.0.0.1:0")
            .env("COORD_PUSH_SINK", "memory")
            .env("RUST_LOG", "info")
            .env("NO_COLOR", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn coordination-server");
        let stdout = child.stdout.take().expect("relay stdout");
        let (tx, rx) = oneshot::channel();
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = log.clone();
        // Drains stdout for the process lifetime so the relay never blocks on a full pipe.
        std::thread::spawn(move || {
            let mut tx = Some(tx);
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                eprintln!("relay: {line}");
                sink.lock().push(line.clone());
                if let Some(rest) = line.split("listening on: ").nth(1) {
                    let addr: String = rest
                        .chars()
                        .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == ':')
                        .collect();
                    if let (Some(tx), Ok(addr)) = (tx.take(), addr.parse::<SocketAddr>()) {
                        let _ = tx.send(addr);
                    }
                }
            }
        });
        let addr = tokio::time::timeout(EVENT_DEADLINE, rx)
            .await
            .expect("relay announced its port in time")
            .expect("relay exited before listening");
        Self { child, addr, log }
    }

    /// Everything the relay process printed so far; it logs no payload, and the gate proves it.
    fn log(&self) -> Vec<String> {
        self.log.lock().clone()
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------- wire tap

#[derive(Default)]
struct ConnRecord {
    c2s: Vec<u8>,
    s2c: Vec<u8>,
}

/// TLS-terminating proxy in front of the relay. It records every plaintext byte in both
/// directions; `upstream` is swappable so a relay restart keeps the same public origin.
struct WireTap {
    port: u16,
    upstream: Arc<Mutex<SocketAddr>>,
    conns: Arc<Mutex<Vec<Arc<Mutex<ConnRecord>>>>>,
    live: Arc<Mutex<Vec<JoinHandle<()>>>>,
    flip: Flip,
    client_tls: Arc<rustls::ClientConfig>,
    ca_pem: String,
    activity: Arc<watch::Sender<u64>>,
    accept: JoinHandle<()>,
}

impl Drop for WireTap {
    fn drop(&mut self) {
        self.accept.abort();
        self.drop_connections();
    }
}

/// Armed with a node id, the tap flips one ciphertext byte in the next client→relay data frame
/// addressed to that node, re-masking it so the relay still sees a well-formed frame.
#[derive(Default)]
struct FlipState {
    target: Option<String>,
    flipped: usize,
}

type Flip = Arc<Mutex<FlipState>>;

/// Client→relay stream rewriter: HTTP passes through; WebSocket frames pass whole so one can be
/// flipped in place.
#[derive(Default)]
struct Rewriter {
    pending: Vec<u8>,
    websocket: Option<bool>,
}

const TUNNEL_UPGRADE: &[u8] = b"GET /v1/tunnel";

impl Rewriter {
    fn feed(&mut self, bytes: &[u8], flip: &Flip) -> Vec<u8> {
        self.pending.extend_from_slice(bytes);
        let mut out = Vec::new();
        if self.websocket.is_none() {
            let n = self.pending.len().min(TUNNEL_UPGRADE.len());
            if self.pending[..n] != TUNNEL_UPGRADE[..n] {
                self.websocket = Some(false);
            } else if let Some(end) = head_end(&self.pending) {
                out.extend(self.pending.drain(..end));
                self.websocket = Some(true);
            } else {
                return out;
            }
        }
        if self.websocket == Some(false) {
            out.append(&mut self.pending);
            return out;
        }
        while let Some((start, len, mask)) = frame_bounds(&self.pending) {
            let mut frame: Vec<u8> = self.pending.drain(..start + len).collect();
            if let Some(key) = mask {
                flip_data_frame(&mut frame[start..], key, flip);
            }
            out.extend(frame);
        }
        out
    }
}

/// The tap's leaf as a PEM root, for `akortd --coord-ca`.
fn pem_certificate(der: &[u8]) -> String {
    let body = STANDARD.encode(der);
    let lines: Vec<&str> = body
        .as_bytes()
        .chunks(64)
        .map(|chunk| std::str::from_utf8(chunk).expect("base64 is ascii"))
        .collect();
    format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        lines.join("\n")
    )
}

fn head_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
}

/// `(payload_start, payload_len, mask)` of the first complete frame in `bytes`.
fn frame_bounds(bytes: &[u8]) -> Option<(usize, usize, Option<[u8; 4]>)> {
    let second = *bytes.get(1)?;
    let (len, mut at) = match second & 0x7f {
        126 => (
            u16::from_be_bytes(bytes.get(2..4)?.try_into().ok()?) as usize,
            4,
        ),
        127 => (
            u64::from_be_bytes(bytes.get(2..10)?.try_into().ok()?) as usize,
            10,
        ),
        n => (n as usize, 2),
    };
    let mask = if second & 0x80 != 0 {
        let key: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
        at += 4;
        Some(key)
    } else {
        None
    };
    (bytes.len() >= at + len).then_some((at, len, mask))
}

fn unmask(payload: &[u8], key: [u8; 4]) -> Vec<u8> {
    payload
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ key[i % 4])
        .collect()
}

fn flip_data_frame(payload: &mut [u8], key: [u8; 4], flip: &Flip) {
    let mut state = flip.lock();
    let Some(target) = state.target.clone() else {
        return;
    };
    let mut plain = unmask(payload, key);
    let Ok(text) = std::str::from_utf8(&plain) else {
        return;
    };
    if !text.starts_with(r#"{"type":"data""#) || !text.contains(&format!(r#""dest_id":"{target}""#))
    {
        return;
    }
    let field = r#""ciphertext_b64":""#;
    let Some(begin) = text.find(field).map(|i| i + field.len()) else {
        return;
    };
    let end = begin + text[begin..].find('"').expect("closed string");
    let mut ciphertext = URL_SAFE_NO_PAD
        .decode(&text[begin..end])
        .expect("tunnel ciphertext is base64url");
    let middle = ciphertext.len() / 2;
    ciphertext[middle] ^= 0x01;
    let flipped = URL_SAFE_NO_PAD.encode(&ciphertext);
    assert_eq!(flipped.len(), end - begin, "a flip keeps the frame length");
    plain[begin..end].copy_from_slice(flipped.as_bytes());
    payload.copy_from_slice(&unmask(&plain, key));
    state.target = None;
    state.flipped += 1;
}

async fn pump<R, W>(
    mut from: R,
    mut to: W,
    record: Arc<Mutex<ConnRecord>>,
    flip: Option<Flip>,
    activity: Arc<watch::Sender<u64>>,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; 16 * 1024];
    let mut rewriter = Rewriter::default();
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let out = match &flip {
            Some(flip) => rewriter.feed(&buf[..n], flip),
            None => buf[..n].to_vec(),
        };
        {
            let mut rec = record.lock();
            let side = if flip.is_some() {
                &mut rec.c2s
            } else {
                &mut rec.s2c
            };
            side.extend_from_slice(&out);
        }
        activity.send_modify(|count| *count += 1);
        if to.write_all(&out).await.is_err() {
            break;
        }
    }
    let _ = to.shutdown().await;
}

/// coord_tunnel's self-addressed echo session: daemon plumbing, never an application attempt.
const BARRIER_SESSION: &str = "akort-barrier";

impl WireTap {
    async fn start(upstream: SocketAddr) -> Self {
        let leaf = akort_mesh::tls::generate_leaf(&["localhost".to_owned()]).expect("tap leaf");
        let cert = CertificateDer::from(leaf.cert_der.clone());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf.key_der.to_vec()));
        let provider = akort_mesh::tls::crypto_provider();
        let server = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .expect("tap server config");
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).expect("tap root");
        let client_tls = Arc::new(
            rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("tls versions")
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tap");
        let port = listener.local_addr().expect("tap addr").port();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
        let upstream = Arc::new(Mutex::new(upstream));
        let conns: Arc<Mutex<Vec<Arc<Mutex<ConnRecord>>>>> = Arc::default();
        let live: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::default();
        let flip: Flip = Arc::default();
        let activity = Arc::new(watch::channel(0u64).0);
        let ca_pem = pem_certificate(&leaf.cert_der);
        let accept = tokio::spawn({
            let (upstream, conns, live, flip, activity) = (
                upstream.clone(),
                conns.clone(),
                live.clone(),
                flip.clone(),
                activity.clone(),
            );
            async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    let record = Arc::new(Mutex::new(ConnRecord::default()));
                    conns.lock().push(record.clone());
                    let (acceptor, target, flip, activity) = (
                        acceptor.clone(),
                        *upstream.lock(),
                        flip.clone(),
                        activity.clone(),
                    );
                    live.lock().push(tokio::spawn(async move {
                        let Ok(tls) = acceptor.accept(tcp).await else {
                            return;
                        };
                        let Ok(relay) = TcpStream::connect(target).await else {
                            return;
                        };
                        let (cr, cw) = tokio::io::split(tls);
                        let (rr, rw) = relay.into_split();
                        tokio::join!(
                            pump(cr, rw, record.clone(), Some(flip), activity.clone()),
                            pump(rr, cw, record, None, activity)
                        );
                    }));
                }
            }
        });
        Self {
            port,
            upstream,
            conns,
            live,
            flip,
            client_tls,
            ca_pem,
            activity,
            accept,
        }
    }

    /// Waits until the tapped traffic satisfies `found`; wakes on every tapped read, never on time.
    async fn wait_seen(&self, what: &str, mut found: impl FnMut(&[String]) -> bool) {
        let mut rx = self.activity.subscribe();
        let waited = tokio::time::timeout(EVENT_DEADLINE, async {
            while !found(&self.observed()) {
                if rx.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
        assert!(waited.is_ok(), "the tap never saw: {what}");
    }

    fn coordination_url(&self) -> String {
        format!("https://localhost:{}", self.port)
    }

    fn set_upstream(&self, addr: SocketAddr) {
        *self.upstream.lock() = addr;
    }

    /// Severs every proxied connection, as a network drop would.
    fn drop_connections(&self) {
        for task in self.live.lock().drain(..) {
            task.abort();
        }
    }

    fn arm_flip(&self, dest_node: String) {
        self.flip.lock().target = Some(dest_node);
    }

    fn flipped(&self) -> usize {
        self.flip.lock().flipped
    }

    /// Every message the relay saw or sent: HTTP verbatim, WebSocket payloads unmasked.
    fn observed(&self) -> Vec<String> {
        let mut seen = Vec::new();
        for record in self.conns.lock().iter() {
            let record = record.lock();
            for (label, bytes) in [("c2s", &record.c2s), ("s2c", &record.s2c)] {
                decode_stream(label, bytes, &mut seen);
            }
        }
        seen
    }

    /// Every client→relay data frame addressed to `dest_node`, in order.
    fn data_frames(&self, dest_node: &str) -> Vec<serde_json::Value> {
        self.observed()
            .iter()
            .filter_map(|text| text.strip_prefix("c2s ws: "))
            .filter_map(|json| serde_json::from_str::<serde_json::Value>(json).ok())
            .filter(|frame| frame["type"] == "data" && frame["dest_id"] == dest_node)
            .collect()
    }

    /// The sessions of every data frame sent to `dest_node` after the first `skip` of them.
    fn sessions_since(&self, dest_node: &str, skip: usize) -> BTreeSet<String> {
        self.data_frames(dest_node)
            .iter()
            .skip(skip)
            .filter_map(|frame| frame["session_id"].as_str())
            .filter(|session| *session != BARRIER_SESSION)
            .map(str::to_owned)
            .collect()
    }

    fn data_sessions(&self, dest_node: &str) -> BTreeSet<String> {
        self.data_frames(dest_node)
            .iter()
            .filter_map(|frame| frame["session_id"].as_str().map(str::to_owned))
            .collect()
    }
}

/// An IK handshake hash: the one place that decides "this is a fresh handshake". A redial or a
/// WS reconnect must change it, whoever holds the link (the client's `MeshLink`, or a daemon's
/// admitted peer session).
struct IkHandshake([u8; 32]);

impl IkHandshake {
    fn of(hash: Option<[u8; 32]>) -> Self {
        Self(hash.expect("a Mode 2 connection has an IK handshake hash"))
    }

    fn assert_renewed(&self, now: Option<[u8; 32]>, what: &str) {
        let now = now.expect("a Mode 2 connection has an IK handshake hash");
        assert_ne!(self.0, now, "{what}: the IK handshake hash did not change");
    }
}

/// Splits an upgraded stream into its HTTP head plus unmasked WebSocket payloads.
fn decode_stream(label: &str, bytes: &[u8], seen: &mut Vec<String>) {
    let upgraded = bytes.starts_with(TUNNEL_UPGRADE) || bytes.starts_with(b"HTTP/1.1 101");
    let (Some(end), true) = (head_end(bytes), upgraded) else {
        seen.push(format!("{label} http: {}", String::from_utf8_lossy(bytes)));
        return;
    };
    seen.push(format!(
        "{label} head: {}",
        String::from_utf8_lossy(&bytes[..end])
    ));
    let mut rest = &bytes[end..];
    while let Some((start, len, mask)) = frame_bounds(rest) {
        let payload = &rest[start..start + len];
        let payload = match mask {
            Some(key) => unmask(payload, key),
            None => payload.to_vec(),
        };
        seen.push(format!("{label} ws: {}", String::from_utf8_lossy(&payload)));
        rest = &rest[start + len..];
    }
    if !rest.is_empty() {
        seen.push(format!("{label} tail: {}", String::from_utf8_lossy(rest)));
    }
}

fn is_base64_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'-' | b'_' | b'=')
}

/// Every plausible raw decoding of one base64 or base64url token, whatever its alignment: the
/// token may start or end mid-quantum, so a few leading and trailing characters are shed.
fn decodings(token: &[u8]) -> Vec<Vec<u8>> {
    let token: Vec<u8> = token.iter().copied().filter(|b| *b != b'=').collect();
    let url = token.iter().any(|b| matches!(b, b'-' | b'_'));
    let standard = token.iter().any(|b| matches!(b, b'+' | b'/'));
    let mut out = Vec::new();
    for skip in 0..4 {
        let mut part = token.get(skip..).unwrap_or_default();
        if part.len() % 4 == 1 {
            part = &part[..part.len() - 1];
        }
        if !standard && let Ok(bytes) = URL_SAFE_NO_PAD.decode(part) {
            out.push(bytes);
        }
        if !url && let Ok(bytes) = STANDARD_NO_PAD.decode(part) {
            out.push(bytes);
        }
    }
    out
}

/// The text itself plus every base64 token inside it decoded to raw bytes, and every token
/// inside those, so a marker buried in an encoded protobuf at any byte offset is visible raw.
fn leak_views(text: &str) -> Vec<Vec<u8>> {
    let mut views = vec![text.as_bytes().to_vec()];
    let mut frontier = views.clone();
    for _ in 0..3 {
        let mut next = Vec::new();
        for bytes in &frontier {
            for token in bytes
                .split(|b| !is_base64_char(*b))
                .filter(|t| t.len() >= 12)
            {
                next.extend(decodings(token));
            }
        }
        views.extend(next.iter().cloned());
        frontier = next;
    }
    views
}

/// A marker raw, in hex, and base64 or base64url encoded at each of the three byte alignments
/// (only the characters that do not depend on the neighbouring bytes).
fn leak_needles(marker: &str) -> Vec<Vec<u8>> {
    let mut needles = vec![marker.as_bytes().to_vec(), hex::encode(marker).into_bytes()];
    for pad in 0..3usize {
        let mut padded = vec![0u8; pad];
        padded.extend_from_slice(marker.as_bytes());
        let lead = (pad * 8).div_ceil(6);
        for encoded in [STANDARD.encode(&padded), URL_SAFE_NO_PAD.encode(&padded)] {
            let stable = &encoded.as_bytes()[lead..encoded.len() - 2];
            needles.push(stable.to_vec());
        }
    }
    needles
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// The first marker found in any tapped text, decoded or not, with the text it hid in.
fn find_leak(seen: &[String], extra: &[&str]) -> Option<String> {
    let markers: Vec<&str> = MARKERS.iter().chain(extra).copied().collect();
    let needles: Vec<(&str, Vec<Vec<u8>>)> = markers
        .iter()
        .map(|marker| (*marker, leak_needles(marker)))
        .collect();
    for text in seen {
        for view in leak_views(text) {
            for (marker, variants) in &needles {
                if variants.iter().any(|needle| contains_bytes(&view, needle)) {
                    return Some(format!("marker {marker:?} leaked in {text}"));
                }
            }
        }
    }
    None
}

fn assert_no_markers(seen: &[String], extra: &[&str]) {
    assert!(!seen.is_empty(), "the tap saw nothing");
    if let Some(leak) = find_leak(seen, extra) {
        panic!("{leak}");
    }
}

/// The scan is only worth its green if it catches a marker the old text match could not:
/// buried at any byte offset in an encoded blob, or one blob inside another.
#[test]
fn leak_scan_catches_markers_buried_in_base64_at_every_alignment() {
    type Encode = fn(&[u8]) -> String;
    let frame = |blob: &[u8], engine: Encode| {
        vec![format!(
            r#"c2s ws: {{"type":"data","ciphertext_b64":"{}"}}"#,
            engine(blob)
        )]
    };
    let engines: [Encode; 2] = [|b| STANDARD.encode(b), |b| URL_SAFE_NO_PAD.encode(b)];
    for marker in MARKERS.iter().copied().chain([SECRET_PROMPT]) {
        for pad in 0..3 {
            for engine in engines {
                let mut blob = vec![0xAB; pad];
                blob.extend_from_slice(marker.as_bytes());
                blob.extend_from_slice(&[0xCD; 5]);
                assert!(
                    find_leak(&frame(&blob, engine), &[]).is_some(),
                    "{marker:?} at offset {pad} slipped through"
                );
                let nested = engine(&blob).into_bytes();
                assert!(
                    find_leak(&frame(&nested, engine), &[]).is_some(),
                    "{marker:?} nested at offset {pad} slipped through"
                );
            }
        }
    }
    let ciphertext: Vec<u8> = (0..=255u8).cycle().take(600).collect();
    assert_eq!(find_leak(&frame(&ciphertext, engines[0]), &[]), None);
}

// ---------------------------------------------------------------- daemon-side taps

#[derive(Debug, Clone)]
struct Exchange {
    method: String,
    path: String,
    request: Option<Vec<u8>>,
    status: u16,
    reply: Vec<u8>,
}

/// The daemon's real HTTP client, logging every exchange for event-driven waits.
#[derive(Clone)]
struct TapHttp {
    http: Arc<HyperHttp>,
    log: Arc<watch::Sender<Vec<Exchange>>>,
}

impl TapHttp {
    fn new(url: &str, tls: Arc<rustls::ClientConfig>) -> Self {
        Self {
            http: Arc::new(HyperHttp::new(url, tls).expect("coordination http")),
            log: Arc::new(watch::channel(Vec::new()).0),
        }
    }

    async fn wait<T>(&self, mut found: impl FnMut(&[Exchange]) -> Option<T>) -> T {
        let mut rx = self.log.subscribe();
        let mut out = None;
        tokio::time::timeout(
            EVENT_DEADLINE,
            rx.wait_for(|log| {
                out = found(log);
                out.is_some()
            }),
        )
        .await
        .expect("http event in time")
        .expect("http log open");
        out.expect("predicate matched")
    }
}

impl CoordHttp for TapHttp {
    async fn send(
        &self,
        request: HttpRequest,
    ) -> Result<HttpReply, akort_daemon_kernel::error::DaemonError> {
        let (method, path) = (request.method.to_string(), request.path_and_query.clone());
        let body = request.json.clone();
        let reply = self.http.send(request).await?;
        self.log.send_modify(|log| {
            log.push(Exchange {
                method,
                path,
                request: body,
                status: reply.status,
                reply: reply.body.clone(),
            })
        });
        Ok(reply)
    }
}

/// The relay `Welcome`s each connection received, in order.
type Welcomes = Arc<watch::Sender<Vec<(String, bool)>>>;

/// The `(session_id, kind)` of every signal the daemon sent through the relay link, in order.
type Signals = Arc<watch::Sender<Vec<(String, SignalKind)>>>;

struct TapConnector {
    url: String,
    environment_id: String,
    node_seed: Zeroizing<[u8; 32]>,
    tls: Arc<rustls::ClientConfig>,
    welcomes: Welcomes,
    signals: Signals,
}

struct TapLink {
    inner: TunnelClient,
    welcomes: Welcomes,
    signals: Signals,
}

impl TunnelConnector for TapConnector {
    type Link = TapLink;

    async fn connect(&self, cursor: DeliveryCursor) -> Result<TapLink, TunnelError> {
        let config = TunnelConfig {
            url: self.url.clone(),
            environment_id: self.environment_id.clone(),
            node_signing_key: self.node_seed.clone(),
            tls: Some(self.tls.clone()),
        };
        Ok(TapLink {
            inner: TunnelClient::connect_with_cursor(config, cursor).await?,
            welcomes: self.welcomes.clone(),
            signals: self.signals.clone(),
        })
    }
}

impl TunnelLink for TapLink {
    type Cursor = DeliveryCursor;

    fn node_id(&self) -> &str {
        self.inner.node_id()
    }

    fn cursor(&self) -> DeliveryCursor {
        self.inner.cursor().clone()
    }

    async fn recv(&mut self) -> Result<TunnelEvent, TunnelError> {
        let event = self.inner.recv().await?;
        if let TunnelEvent::Welcome {
            relay_instance_id,
            resumed,
        } = &event
        {
            let welcome = (relay_instance_id.clone(), *resumed);
            self.welcomes.send_modify(|all| all.push(welcome));
        }
        Ok(event)
    }

    async fn ack(&mut self, seq: u64) -> Result<(), TunnelError> {
        self.inner.ack(seq).await
    }

    async fn send_data(
        &mut self,
        session_id: &str,
        dest_node: &str,
        ciphertext: &[u8],
    ) -> Result<(), TunnelError> {
        self.inner
            .send_data(session_id, dest_node, ciphertext)
            .await
    }

    async fn send_signal(
        &mut self,
        session_id: &str,
        dest_node: &str,
        kind: SignalKind,
        payload: &[u8],
    ) -> Result<(), TunnelError> {
        self.inner
            .send_signal(session_id, dest_node, kind, payload)
            .await?;
        self.signals
            .send_modify(|all| all.push((session_id.to_owned(), kind)));
        Ok(())
    }
}

fn session_closes(all: &[(String, SignalKind)]) -> impl Iterator<Item = &str> {
    all.iter()
        .filter(|(_, kind)| *kind == SignalKind::SessionClose)
        .map(|(session, _)| session.as_str())
}

/// The session of the `seen`-th `SessionClose` the daemon sent, which must go out within `deadline`.
async fn nth_close(signals: &Signals, seen: usize, deadline: Duration) -> String {
    let mut rx = signals.subscribe();
    let waited = tokio::time::timeout(
        deadline,
        rx.wait_for(|all| session_closes(all).count() > seen),
    )
    .await;
    let closed = match waited {
        Ok(Ok(all)) => session_closes(&all).nth(seen).map(str::to_owned),
        _ => None,
    };
    closed.unwrap_or_else(|| panic!("no SessionClose within {deadline:?}"))
}

async fn wait_welcomes(welcomes: &Welcomes, count: usize) -> Vec<(String, bool)> {
    let mut rx = welcomes.subscribe();
    match tokio::time::timeout(EVENT_DEADLINE, rx.wait_for(|all| all.len() >= count)).await {
        Ok(all) => all.expect("welcome log open").clone(),
        Err(_) => panic!(
            "relay welcome #{count} never arrived; saw {:?}",
            welcomes.borrow()
        ),
    }
}

/// `RUST_LOG=akort=debug` shows the daemon's view of the tunnel when a gate fails.
fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
}

// ---------------------------------------------------------------- scene

/// One Mode 2 `akortd` reaching the spawned relay only through the tap.
struct Node {
    _dir: TestDir,
    state_dir: String,
    clock: Arc<ManualClock>,
    daemon: Arc<AkortDaemon>,
    http: TapHttp,
    welcomes: Welcomes,
    signals: Signals,
    tunnel: CoordTunnel<TapHttp>,
}

impl Node {
    /// `env_id: None` opens the seeded atlas (missions, agents, queue) under its own environment.
    fn start(tap: &WireTap, env_id: Option<&str>, wake_privacy: WakePrivacy) -> Self {
        let dir = TestDir::new("coord-e2ee");
        let now = chrono::Utc::now();
        let clock = Arc::new(ManualClock::new(now));
        // The owner credential is a marker: it must never reach the relay.
        let config = DaemonConfig::new(dir.path())
            .with_owner_session_token(MARKERS[3])
            .with_clock(clock.clone())
            .with_mesh_clock(Arc::new(FakeBootClock::new(now.timestamp_millis())));
        let config = match env_id {
            Some(env_id) => config.with_environment(env_id, env_id),
            None => config.with_atlas_seed(),
        };
        let daemon = AkortDaemon::open(config).expect("open Mode 2 daemon");
        let env_id = daemon.environment_id().to_owned();
        let url = tap.coordination_url();
        let config = CoordConfig {
            coordination_url: url.clone(),
            enabled: true,
            operator_pub: Some(
                ed25519_dalek::SigningKey::from_bytes(&OPERATOR_SEED)
                    .verifying_key()
                    .to_bytes(),
            ),
            wake_privacy,
            tls: Some(tap.client_tls.clone()),
        };
        let http = TapHttp::new(&url, tap.client_tls.clone());
        let welcomes: Welcomes = Arc::new(watch::channel(Vec::new()).0);
        let signals: Signals = Arc::new(watch::channel(Vec::new()).0);
        let keys = daemon.mesh().host_keys().expect("host keys");
        let connector = TapConnector {
            url: coord_tunnel::tunnel_url(&url).expect("tunnel url"),
            environment_id: env_id,
            node_seed: Zeroizing::new(keys.ed25519.to_bytes()),
            tls: tap.client_tls.clone(),
            welcomes: welcomes.clone(),
            signals: signals.clone(),
        };
        let tunnel = mesh_rpc::coord::start_with(&daemon, &config, connector, http.clone())
            .expect("start Mode 2")
            .expect("Mode 2 enabled");
        Self {
            state_dir: dir.path().display().to_string(),
            _dir: dir,
            clock,
            daemon,
            http,
            welcomes,
            signals,
            tunnel,
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

impl Node {
    fn node_id(&self) -> String {
        let keys = self.daemon.mesh().host_keys().expect("host keys");
        akort_mesh::tunnel::node_id_from_pub(&keys.ed25519.verifying_key().to_bytes())
    }

    fn env(&self) -> String {
        self.daemon.environment_id().to_owned()
    }

    async fn side_effects(&self) -> SideEffects {
        side_effects(&self.daemon).await
    }
}

type SideEffects = (u64, Vec<(&'static str, i64)>);

/// Ledger head plus the rows a delivered frame could write.
async fn side_effects(daemon: &AkortDaemon) -> SideEffects {
    let counts = daemon
        .host(|tx| {
            Ok(["receipts", "entities", "read_nonce_seen"]
                .into_iter()
                .map(|table| {
                    let count = tx
                        .sql()
                        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                            row.get::<_, i64>(0)
                        })
                        .unwrap_or_else(|error| panic!("count {table}: {error}"));
                    (table, count)
                })
                .collect::<Vec<_>>())
        })
        .await
        .expect("host")
        .expect("count rows");
    (daemon.head(), counts)
}

fn rows(effects: &SideEffects, table: &str) -> i64 {
    effects
        .1
        .iter()
        .find_map(|(name, count)| (*name == table).then_some(*count))
        .unwrap_or_else(|| panic!("no counter for {table}"))
}

/// Owner-side `CreatePairingOffer` over loopback (never through the relay); the daemon publishes
/// its rendezvous blob in the background, so this waits for that POST to land.
async fn publish_offer(node: &Node) -> v1::PairingQr {
    let published = |log: &[Exchange]| {
        log.iter()
            .filter(|e| e.path == "/v1/rendezvous" && e.status < 300)
            .count()
    };
    let before = published(&node.http.log.borrow());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind owner");
    let addr = listener.local_addr().expect("owner addr");
    let server = tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
        listener,
        node.daemon.clone(),
        std::future::pending(),
    ));
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .expect("endpoint")
        .connect()
        .await
        .expect("owner connect");
    let created =
        EnvironmentServiceClient::with_interceptor(channel, common::owner_auth(&node.daemon))
            .create_pairing_offer(v1::CreatePairingOfferRequest::default())
            .await
            .expect("owner creates an offer")
            .into_inner();
    server.abort();
    node.http
        .wait(|log| (published(log) > before).then_some(()))
        .await;
    let qr = created.qr.expect("qr");
    assert!(
        qr.coordination_url.is_some() && qr.locator.is_some(),
        "Mode 2 on: the QR names the relay and a locator"
    );
    qr
}

/// A device paired through the relay and connected to the origin over Noise IK.
struct Phone {
    device_id: String,
    client: Arc<dyn AkortClient>,
    connected: ConnectedClient,
}
/// Every network step is bounded so a broken path fails with its name instead of hanging.
async fn within<T>(what: &str, step: impl std::future::Future<Output = T>) -> T {
    tracing::info!("K3 step: {what}");
    tokio::time::timeout(EVENT_DEADLINE, step)
        .await
        .unwrap_or_else(|_| panic!("{what} did not finish in time"))
}

async fn pair_phone(node: &Node, tap: &WireTap, device_id: &str) -> Phone {
    let qr = publish_offer(node).await;
    pair_with_qr(qr, tap, device_id, node.env()).await
}

/// Rendezvous pairing from `qr` through the tap, then a client connected over Noise IK.
async fn pair_with_qr(qr: v1::PairingQr, tap: &WireTap, device_id: &str, env: String) -> Phone {
    let keys = Arc::new(DeviceKeys::generate().expect("device keys"));
    let signer = DeviceSigner::new(keys.clone(), device_id, "owner", env);
    let paired = within(
        "Mode 2 pairing",
        GrpcTransport::pair_via_coordination_with_tls(
            &PairingInput::Qr(qr),
            &signer,
            tap.client_tls.clone(),
        ),
    )
    .await
    .expect("Mode 2 rendezvous pairing");
    assert!(
        paired.result.bearer.is_none(),
        "Mode 2 devices get no bearer"
    );
    let backend = paired.backend(signer).expect("Coord backend");
    assert!(
        matches!(
            &backend,
            BackendMode::Coord {
                peer: Some(_),
                tls: Some(_),
                ..
            }
        ),
        "Mode 2 pairing yields a Coord backend that keeps the relay CA"
    );
    let connected = within("Coord connect", connect_with_auth(backend, None))
        .await
        .expect("Coord client");
    Phone {
        device_id: device_id.to_owned(),
        client: connected.client.clone(),
        connected,
    }
}

impl Phone {
    fn ik(&self) -> Option<[u8; 32]> {
        self.connected.mesh_handshake_hash()
    }

    async fn list_missions(&self, env: &str) -> Result<v1::ListMissionsResponse, ClientError> {
        let call = self.client.list_missions(v1::ListMissionsRequest {
            window: Some(v1::Window {
                target: Some(common::target(env)),
                page: Some(v1::PageRequest {
                    page_size: 10,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
        });
        within("ListMissions", call).await
    }

    /// Seals the prompt on `env` and returns the Send that parks it on the seeded coordinator.
    async fn queue_request(&self, env: &str) -> v1::SendRequest {
        let mut stage = common::stage_message(common::target(env), SECRET_PROMPT);
        stage.meta.as_mut().expect("meta").device_id = self.device_id.clone();
        let sealed = within("StageBatch", self.client.stage_batch(stage))
            .await
            .expect("stage over Mode 2");
        common::assert_accepted(&sealed);
        let target = v1::Target {
            entity_id: Some(ids::AGENT_COORDINATOR.into()),
            ..common::target(env)
        };
        let mut request = common::queue_send(target, sealed.result.expect("sealed ref"));
        request.meta.as_mut().expect("meta").device_id = self.device_id.clone();
        request
    }

    async fn send(&self, request: v1::SendRequest) -> Result<v1::Receipt, ClientError> {
        within("Send", self.client.send(request)).await
    }

    async fn receipt(&self, env: &str, client_request_id: &str) -> v1::ReceiptLookup {
        let call = self.client.get_receipt(v1::ReceiptQuery {
            environment_id: env.to_owned(),
            device_id: self.device_id.clone(),
            client_request_id: client_request_id.to_owned(),
        });
        within("GetReceipt", call)
            .await
            .expect("GetReceipt over Mode 2")
    }
}

async fn next_frame(inbound: &mut Inbound) -> In {
    tokio::time::timeout(EVENT_DEADLINE, inbound.next())
        .await
        .expect("frame in time")
        .expect("stream open")
        .expect("frame ok")
        .frame
        .expect("frame body")
}

fn is_enroll(e: &Exchange) -> bool {
    e.method == "POST" && e.path.starts_with("/v2/ns/") && e.path.ends_with("/signers")
}

fn is_fetch(e: &Exchange) -> bool {
    e.method == "GET" && e.path.starts_with("/v2/ns/") && e.path.contains("/revocations?")
}

/// Index just past the first successful enrollment at or after `from` that a successful
/// revocation fetch follows.
fn enroll_then_fetch(log: &[Exchange], from: usize) -> Option<usize> {
    let enroll = from
        + log[from..]
            .iter()
            .position(|e| is_enroll(e) && e.status < 300)?;
    let fetch = enroll + 1 + log[enroll + 1..].iter().position(is_fetch)?;
    (log[fetch].status == 200).then_some(fetch + 1)
}

// ---------------------------------------------------------------- gates

// The tunnel reconnects at once after a healthy connection drops, but a second consecutive drop
// waits out a boot-clock backoff; each reconnect gate therefore drops exactly once.

/// A WS drop resumes the same relay instance: same queue, no re-enrollment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ws_reconnect_resumes_the_relay_instance_without_reenrolling() {
    let relay = Relay::spawn().await;
    let tap = WireTap::start(relay.addr).await;
    let node = Node::start(&tap, Some("env-k3-reconnect"), WakePrivacy::Typed);
    node.http.wait(|log| enroll_then_fetch(log, 0)).await;
    let instance = wait_welcomes(&node.welcomes, 1).await[0].0.clone();

    tap.drop_connections();
    let welcomes = wait_welcomes(&node.welcomes, 2).await;
    assert_eq!(
        welcomes[1],
        (instance, true),
        "a WS drop resumes the same relay instance"
    );
    let enrolls = node
        .http
        .log
        .borrow()
        .iter()
        .filter(|e| is_enroll(e))
        .count();
    assert_eq!(enrolls, 1, "a resumed connection does not re-enroll");
    assert_no_markers(&wire_view(&tap, &relay), &[&node.state_dir]);
}

/// A relay restart is a new instance with empty state, so the daemon re-enrolls its signer and
/// then fetches revocations from the new instance.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_restart_reenrolls_then_fetches() {
    let relay = Relay::spawn().await;
    let tap = WireTap::start(relay.addr).await;
    let node = Node::start(&tap, Some("env-k3-restart"), WakePrivacy::Typed);
    let first = node.http.wait(|log| enroll_then_fetch(log, 0)).await;
    let instance = wait_welcomes(&node.welcomes, 1).await[0].0.clone();

    // The enrollment clock must pass the last signed `issued_at_ms`; the relay allows +30 s.
    node.clock.advance(chrono::Duration::seconds(1));
    let restarted = Relay::spawn().await;
    tap.set_upstream(restarted.addr);
    drop(relay);
    let welcomes = wait_welcomes(&node.welcomes, 2).await;
    assert_ne!(
        welcomes[1].0, instance,
        "a restarted relay is a new instance"
    );
    assert!(
        !welcomes[1].1,
        "a restarted relay cannot resume the old queue"
    );
    node.http.wait(|log| enroll_then_fetch(log, first)).await;

    let report = node
        .tunnel
        .fetch_revocations(0)
        .await
        .expect("fetch after re-enrollment");
    assert_eq!((report.applied, report.rejected), (0, 0));
    assert_no_markers(&wire_view(&tap, &restarted), &[&node.state_dir]);
}

/// What is wrong with one `POST /v1/wakeups` body as the daemon sent it, if anything: an extra
/// or missing key, a typed kind, a foreign environment, a malformed nonce, or any leak marker.
fn wake_body_problem(raw: &[u8], env: &str, extra: &[&str]) -> Option<String> {
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(raw) else {
        return Some("the wake body is not json".into());
    };
    let Some(object) = body.as_object() else {
        return Some("the wake body is not an object".into());
    };
    let keys: BTreeSet<&str> = object.keys().map(String::as_str).collect();
    if keys != BTreeSet::from(["environment_id", "opaque_nonce", "wake_kind"]) {
        return Some(format!("wake body keys are {keys:?}"));
    }
    if body["wake_kind"] != "generic" || body["environment_id"] != env {
        return Some(format!(
            "wake body is not this environment's generic wake: {body}"
        ));
    }
    let nonce = body["opaque_nonce"].as_str().unwrap_or_default();
    let well_formed = (16..=64).contains(&nonce.len())
        && nonce
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if !well_formed {
        return Some(format!("malformed opaque_nonce {nonce:?}"));
    }
    find_leak(&[String::from_utf8_lossy(raw).into_owned()], extra)
}

/// What is wrong with the `SyncEvents` delta for the queued write, if anything: an empty event,
/// another request's event, a different change kind, or a queue item without our message.
fn queue_delta_problem(delta: &v1::DeltaFrame, crid: &str, device_id: &str) -> Option<String> {
    let Some(event) = &delta.event else {
        return Some("the delta carries no event".into());
    };
    if event.event_id.is_empty() {
        return Some("the event is not identified".into());
    }
    if event.client_request_id.as_deref() != Some(crid) {
        return Some(format!("the event is not the write just made: {event:?}"));
    }
    let Some(v1::event::Change::QueueItem(item)) = &event.change else {
        return Some(format!("expected the queued item, got {event:?}"));
    };
    if item.text_preview != SECRET_PROMPT {
        return Some(format!("the queued message did not arrive: {item:?}"));
    }
    (item.origin_device != device_id).then(|| format!("wrong origin device: {item:?}"))
}

#[test]
fn the_wake_and_delta_checks_reject_what_they_guard_against() {
    let env = "env-k3";
    let nonce = "AbCdEfGhIjKlMnOpQrStUvWx";
    let body = |extra: &str, kind: &str, nonce: &str| {
        format!(
            r#"{{"environment_id":"{env}","wake_kind":"{kind}","opaque_nonce":"{nonce}"{extra}}}"#
        )
        .into_bytes()
    };
    assert_eq!(
        wake_body_problem(&body("", "generic", nonce), env, &[]),
        None
    );
    let bad = [
        body(r#","push_token":"x""#, "generic", nonce),
        body("", "needs_you", nonce),
        body("", "generic", "short"),
        body("", "generic", &"x".repeat(80)),
        body("", "generic", "has spaces in the nonce!!"),
        body("", "generic", &URL_SAFE_NO_PAD.encode(MARKERS[1])),
        b"not json".to_vec(),
    ];
    for raw in bad {
        assert!(
            wake_body_problem(&raw, env, &[]).is_some(),
            "accepted {}",
            String::from_utf8_lossy(&raw)
        );
    }
    let leaky = br#"{"environment_id":"env-k3","wake_kind":"generic","opaque_nonce":"AbCdEfGhIjKlMnOpQrStUvWx","note":"fn secret_code()"}"#;
    assert!(wake_body_problem(leaky, env, &[]).is_some());

    let item = |preview: &str| v1::QueueItem {
        text_preview: preview.into(),
        origin_device: "k3-phone".into(),
        ..Default::default()
    };
    let delta = |event: Option<v1::Event>| v1::DeltaFrame {
        event,
        ..Default::default()
    };
    let event = |crid: Option<&str>, change| v1::Event {
        event_id: "e1".into(),
        client_request_id: crid.map(str::to_owned),
        change,
    };
    let good = event(
        Some("crid"),
        Some(v1::event::Change::QueueItem(item(SECRET_PROMPT))),
    );
    assert_eq!(
        queue_delta_problem(&delta(Some(good.clone())), "crid", "k3-phone"),
        None
    );
    for (name, delta_frame) in [
        ("no event", delta(None)),
        ("empty event", delta(Some(v1::Event::default()))),
        ("no change", delta(Some(event(Some("crid"), None)))),
        (
            "other request",
            delta(Some(event(
                Some("other"),
                Some(v1::event::Change::QueueItem(item(SECRET_PROMPT))),
            ))),
        ),
        (
            "empty queue item",
            delta(Some(event(
                Some("crid"),
                Some(v1::event::Change::QueueItem(v1::QueueItem::default())),
            ))),
        ),
    ] {
        assert!(
            queue_delta_problem(&delta_frame, "crid", "k3-phone").is_some(),
            "accepted a delta with {name}"
        );
    }
}

/// Generic privacy downgrades every wake before it leaves the daemon; the relay's own counters
/// record only `generic`, and nothing it saw carries plaintext.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wakeups_are_generic_and_tapped_traffic_carries_no_plaintext() {
    let relay = Relay::spawn().await;
    let tap = WireTap::start(relay.addr).await;
    let node = Node::start(&tap, Some("env-k3-wake"), WakePrivacy::Generic);
    node.http.wait(|log| enroll_then_fetch(log, 0)).await;
    assert_generic_wakes(&tap, &relay, &node).await;
}

/// Everything an observer of the relay can read: the tapped wire plus the relay's own log.
fn wire_view(tap: &WireTap, relay: &Relay) -> Vec<String> {
    let mut seen = tap.observed();
    seen.extend(
        relay
            .log()
            .into_iter()
            .map(|line| format!("relay log: {line}")),
    );
    seen
}

/// `node` wakes three typed kinds; the relay sees and counts only `generic`. Needs a relay and
/// tap on which no other node has woken, and a node that already finished enrolling.
async fn assert_generic_wakes(tap: &WireTap, relay: &Relay, node: &Node) {
    node.tunnel
        .set_push_registration(PushPlatform::Test, "k3-push-target", true)
        .await
        .expect("push registration");
    for kind in [WakeKind::NeedsYou, WakeKind::WaveDone, WakeKind::CiFailed] {
        node.tunnel.wake(kind).await.expect("wake accepted");
    }
    let wakes: Vec<Exchange> = node
        .http
        .log
        .borrow()
        .iter()
        .filter(|e| e.path == "/v1/wakeups")
        .cloned()
        .collect();
    assert_eq!(wakes.len(), 3);
    for wake in &wakes {
        assert_eq!(wake.status, 202);
        assert_eq!(String::from_utf8_lossy(&wake.reply), r#"{"delivered":1}"#);
    }

    let metrics = node
        .http
        .send(HttpRequest {
            method: http::Method::GET,
            path_and_query: "/metrics".into(),
            headers: Vec::new(),
            json: None,
        })
        .await
        .expect("relay metrics");
    let metrics = String::from_utf8(metrics.body).expect("utf-8 metrics");
    for (kind, count) in [
        ("generic", 3),
        ("needs_you", 0),
        ("wave_done", 0),
        ("ci_failed", 0),
    ] {
        let line = format!("akort_coord_wakeups_total{{wake_kind=\"{kind}\"}} {count}");
        assert!(metrics.contains(&line), "missing `{line}` in\n{metrics}");
    }

    // K2's sink-shape test (`coordination_zero_knowledge`) proves the push payload is exactly
    // `environment_id`, `wake_kind` and `opaque_nonce`, with the kind already generic. The relay
    // copies those values from the `POST /v1/wakeups` body, so the exact bodies the daemon sent
    // are the other half of that proof: no extra key, a generic kind, a well-formed nonce, no marker.
    let bodies: Vec<String> = wakes
        .iter()
        .map(|wake| {
            let raw = wake.request.as_deref().expect("a wake request body");
            if let Some(problem) = wake_body_problem(raw, &node.env(), &[&node.state_dir]) {
                panic!("{problem}");
            }
            String::from_utf8_lossy(raw).into_owned()
        })
        .collect();
    assert_eq!(bodies.len(), 3);
    assert_no_markers(&bodies, &[&node.state_dir, SECRET_PROMPT]);
    assert_no_markers(
        &relay
            .log()
            .into_iter()
            .map(|line| format!("relay log: {line}"))
            .collect::<Vec<_>>(),
        &[&node.state_dir, SECRET_PROMPT],
    );

    let seen = wire_view(tap, relay);
    let wake_bodies: Vec<&String> = seen
        .iter()
        .filter(|t| t.contains("POST /v1/wakeups"))
        .collect();
    assert_eq!(wake_bodies.len(), 3);
    for body in wake_bodies {
        assert!(body.contains(r#""wake_kind":"generic""#), "{body}");
        for typed in ["needs_you", "wave_done", "ci_failed"] {
            assert!(!body.contains(typed), "typed kind left the daemon: {body}");
        }
    }
    assert!(
        seen.iter()
            .any(|t| t.starts_with("c2s ws:") && t.contains("node_pub_b64")),
        "the tap decodes the tunnel hello, so the leak scan covers WebSocket frames"
    );
    assert_no_markers(&seen, &[&node.state_dir]);
}

/// Production delivery over Mode 2, in the parent's order: rendezvous pairing, `ListMissions`, a
/// write and its receipt, a WS reconnect with a fresh IK, and a second rendezvous pairing last.
/// The relay saw none of the prompt, path, source or credential.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mode2_client_delivery_carries_no_plaintext_and_reconnects_with_a_fresh_ik() {
    let relay = Relay::spawn().await;
    let tap = WireTap::start(relay.addr).await;
    let node = Node::start(&tap, None, WakePrivacy::Generic);
    node.http.wait(|log| enroll_then_fetch(log, 0)).await;
    let env = node.env();
    let phone = pair_phone(&node, &tap, "k3-phone").await;

    let missions = phone
        .list_missions(&env)
        .await
        .expect("ListMissions over Mode 2");
    assert!(
        !missions.rows.is_empty(),
        "the seeded missions arrive through the relay"
    );

    let request = phone.queue_request(&env).await;
    let crid = request
        .meta
        .as_ref()
        .expect("meta")
        .client_request_id
        .clone();
    let receipt = phone.send(request).await.expect("write over Mode 2");
    common::assert_accepted(&receipt);
    assert_eq!(
        phone.receipt(&env, &crid).await.lookup,
        Some(v1::receipt_lookup::Lookup::Receipt(receipt))
    );

    let ik_before = IkHandshake::of(phone.ik());
    let hellos = |tap: &WireTap| {
        tap.observed()
            .iter()
            .filter(|t| t.starts_with("c2s ws:") && t.contains("node_pub_b64"))
            .count()
    };
    let hellos_before = hellos(&tap);
    tap.drop_connections();
    // The first call after the drop may surface the dead connection; the retry redials.
    let missions = match phone.list_missions(&env).await {
        Ok(missions) => missions,
        Err(_) => phone
            .list_missions(&env)
            .await
            .expect("ListMissions after a WS reconnect"),
    };
    assert!(!missions.rows.is_empty());
    ik_before.assert_renewed(phone.ik(), "a WS reconnect runs a fresh IK");
    assert!(
        hellos(&tap) > hellos_before,
        "the redial opened a fresh tunnel"
    );

    let second = pair_phone(&node, &tap, "k3-tablet").await;
    assert!(
        !second
            .list_missions(&env)
            .await
            .expect("second device")
            .rows
            .is_empty()
    );

    let seen = wire_view(&tap, &relay);
    assert!(
        seen.iter()
            .any(|t| t.starts_with("c2s ws:") && t.contains(r#""type":"data""#)),
        "the scan covers the relayed Noise data frames"
    );
    assert_no_markers(&seen, &[&node.state_dir, SECRET_PROMPT]);
}

/// `SyncEvents` over Mode 2: a proved home subscribe, then the write arrives as a delta.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sync_events_delta_over_mode2() {
    let relay = Relay::spawn().await;
    let tap = WireTap::start(relay.addr).await;
    let node = Node::start(&tap, None, WakePrivacy::Generic);
    node.http.wait(|log| enroll_then_fetch(log, 0)).await;
    let env = node.env();
    let phone = pair_phone(&node, &tap, "k3-phone").await;
    let request = phone.queue_request(&env).await;
    let crid = request
        .meta
        .as_ref()
        .expect("meta")
        .client_request_id
        .clone();
    let subscribe = v1::SubscribeRequest {
        interest_id: "queue".into(),
        generation: 1,
        target: Some(common::target(&env)),
        collection: "queue".into(),
        filter: String::new(),
        after_cursor: None,
        stream_epoch: Some(node.daemon.stream_epoch().into()),
        read_proof: None,
        gateway_read_proof: None,
    };
    // The client proves the home subscribe itself, over the IK binding of the stream's connection.
    let (outbound, rx) = tokio::sync::mpsc::channel::<v1::ClientFrame>(16);
    outbound
        .send(v1::ClientFrame {
            frame: Some(Out::Subscribe(subscribe)),
        })
        .await
        .expect("subscribe");
    let mut inbound = within(
        "SyncEvents",
        phone
            .client
            .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx)),
    )
    .await
    .expect("SyncEvents over Mode 2");
    let snapshot = match next_frame(&mut inbound).await {
        In::Ready(ready) => ready.snapshot_cursor,
        other => panic!("expected SubscribeReady, got {other:?}"),
    };
    assert!(matches!(next_frame(&mut inbound).await, In::CaughtUp(c) if c.cursor == snapshot));
    common::assert_accepted(&phone.send(request).await.expect("write"));
    match next_frame(&mut inbound).await {
        In::Delta(delta) => {
            assert_eq!(delta.interest_id, "queue");
            assert!(
                delta.cursor > snapshot,
                "the write arrives as a SyncEvents delta"
            );
            if let Some(problem) = queue_delta_problem(&delta, &crid, &phone.device_id) {
                panic!("{problem}");
            }
        }
        other => panic!("expected a SyncEvents delta, got {other:?}"),
    }
    drop(outbound);
    assert_no_markers(&wire_view(&tap, &relay), &[&node.state_dir, SECRET_PROMPT]);
}

/// The origin must end a session that failed AEAD this fast; `SessionClose` is the only signal
/// an IK session has, so it also reaches the joiner through the relay.
const TEARDOWN_DEADLINE: Duration = Duration::from_secs(1);

/// One flipped ciphertext byte in a client→origin frame kills the Noise session before anything
/// is applied: the origin sends `SessionClose` for that session within `TEARDOWN_DEADLINE`, the
/// ledger head, receipts, `entities` and `read_nonce_seen` are unchanged, nothing is re-sent,
/// and the caller's next call runs on a new session (a new IK handshake, hence a new `session_id`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flipped_byte_tears_the_session_down_with_no_side_effects() {
    let relay = Relay::spawn().await;
    let tap = WireTap::start(relay.addr).await;
    let node = Node::start(&tap, None, WakePrivacy::Generic);
    node.http.wait(|log| enroll_then_fetch(log, 0)).await;
    let env = node.env();
    let phone = pair_phone(&node, &tap, "k3-phone").await;
    phone.list_missions(&env).await.expect("session is live");
    let request = phone.queue_request(&env).await;
    let crid = request
        .meta
        .as_ref()
        .expect("meta")
        .client_request_id
        .clone();
    let before = node.side_effects().await;
    let origin = node.node_id();
    let sessions_before = tap.data_sessions(&origin);
    let ik_before = IkHandshake::of(phone.ik());
    let closes_before = session_closes(&node.signals.borrow()).count();
    let frames_before = tap.data_frames(&origin).len();

    tap.arm_flip(origin.clone());
    let (queued, closed) = tokio::join!(
        tokio::time::timeout(TEARDOWN_DEADLINE, phone.send(request)),
        nth_close(&node.signals, closes_before, TEARDOWN_DEADLINE)
    );
    let failure = queued
        .expect("the client tears the dead session down within TEARDOWN_DEADLINE")
        .expect_err("a tampered frame never yields a receipt");
    assert!(
        matches!(failure, ClientError::Transport(_)),
        "the in-flight call ends as a transport teardown; any server verdict means the request \
         was re-sent: {failure:?}"
    );
    assert_eq!(tap.flipped(), 1, "exactly one relayed frame was tampered");
    assert_eq!(
        tap.sessions_since(&origin, frames_before),
        BTreeSet::from([closed.clone()]),
        "exactly one attempt: a request that got any server verdict needs a new IK session, and \
         only the tampered one carried traffic"
    );
    assert!(
        sessions_before.contains(&closed),
        "the origin closed the session the tampered frame rode on"
    );
    assert!(
        tap.observed().iter().any(|text| text.starts_with("c2s ws:")
            && text.contains("session_close")
            && text.contains(&closed)),
        "the close signal crossed the tap to the relay"
    );
    assert_eq!(node.side_effects().await, before, "no side effects");

    phone
        .list_missions(&env)
        .await
        .expect("a new caller-initiated call runs on a new session");
    ik_before.assert_renewed(phone.ik(), "the follow-up ran a fresh IK handshake");
    let closes: Vec<String> = session_closes(&node.signals.borrow())
        .skip(closes_before)
        .map(str::to_owned)
        .collect();
    assert!(
        closes.iter().all(|session| *session == closed),
        "only the tampered session was closed, the new one survives: {closes:?}"
    );
    let lookup = phone.receipt(&env, &crid).await;
    assert!(
        !matches!(lookup.lookup, Some(v1::receipt_lookup::Lookup::Receipt(_))),
        "the redial did not re-send the tampered write: {lookup:?}"
    );
    assert_eq!(node.side_effects().await, before, "still no side effects");
}

// ---------------------------------------------------------------- daemon→daemon (G3)

const ENV_A: &str = "env-k3-a";
const ENV_B: &str = "env-k3-b";

/// Gateway A and destination B: two Mode 2 daemons on the spawned relay behind the tap, each
/// pinning the other and routing to it through that relay. Field order is drop order.
struct Duo {
    a: Node,
    b: Node,
    tap: WireTap,
    relay: Relay,
}

async fn duo() -> Duo {
    let relay = Relay::spawn().await;
    let tap = WireTap::start(relay.addr).await;
    let a = Node::start(&tap, Some(ENV_A), WakePrivacy::Generic);
    let b = Node::start(&tap, Some(ENV_B), WakePrivacy::Generic);
    for node in [&a, &b] {
        node.http.wait(|log| enroll_then_fetch(log, 0)).await;
    }
    pin_each_other(&a.daemon, &b.daemon).await;
    route_each_other(&a.daemon, &b.daemon, &tap.coordination_url()).await;
    Duo { a, b, tap, relay }
}

/// The relay never pins, so each daemon pins the other's identity and Noise static itself.
async fn pin_each_other(a: &Arc<AkortDaemon>, b: &Arc<AkortDaemon>) {
    for (owner, peer) in [(a, b), (b, a)] {
        let keys = peer.mesh().host_keys().expect("host keys");
        let pin = PeerPin {
            env_id: peer.environment_id().to_owned(),
            ed25519_pub: keys.ed25519.verifying_key().to_bytes(),
            noise_x25519_pub: keys.noise.public,
            sealing_x25519_pub: keys.sealing_pub(),
            revoked: false,
        };
        owner
            .host(move |tx| pin_peer(tx, &pin, 0))
            .await
            .expect("host")
            .expect("pin peer");
    }
}

/// Each daemon's only route to the other is a self-hosted relay route on the tapped relay.
async fn route_each_other(a: &Arc<AkortDaemon>, b: &Arc<AkortDaemon>, relay_url: &str) {
    for (owner, peer) in [(a, b), (b, a)] {
        let peer_env = peer.environment_id().to_owned();
        let url = relay_url.to_owned();
        owner
            .host(move |tx| {
                let r#ref = Some(tx.make_ref("routes", &format!("mode2-{peer_env}"), 1));
                tx.put(v1::ConnectionRoute {
                    r#ref,
                    environment_id: peer_env,
                    kind: Some(v1::ConnectionRouteKind::SelfHostedRelay as i32),
                    coordination_url: Some(url),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("route");
    }
}

/// Pairs a device with `daemon` over pinned direct TLS through the client's own pairing API.
async fn pair_device_directly(daemon: &Arc<AkortDaemon>, device_id: &str) -> DeviceSigner {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind tls");
    let addr = listener.local_addr().expect("tls addr");
    let (stop, stopped) = oneshot::channel::<()>();
    tokio::spawn(mesh_rpc::serve::serve_tls_listener_with_shutdown(
        daemon.clone(),
        listener,
        async move {
            let _ = stopped.await;
        },
    ));
    let offer = pairing::create_offer(
        daemon,
        &Actor::owner(),
        &ConnCtx::from_peer_transport(PeerTransport::UnixSocket),
        v1::CreatePairingOfferRequest {
            joiner_kind: Some(v1::PairingJoinerKind::Device as i32),
            requested_scopes: vec!["read".to_owned(), "write".to_owned()],
            ..Default::default()
        },
    )
    .await
    .expect("pairing offer");
    let signer = DeviceSigner::new(
        Arc::new(DeviceKeys::generate().expect("device keys")),
        device_id,
        "owner",
        daemon.environment_id().to_owned(),
    );
    let mut pending = within(
        "direct PairStart",
        GrpcTransport::pair_start_at(
            &addr.to_string(),
            PairingInput::Qr(offer.qr.expect("qr")),
            signer.clone(),
        ),
    )
    .await
    .expect("PairStart");
    within("direct PairFinish", pending.finish())
        .await
        .expect("PairFinish");
    let _ = stop.send(());
    signer
}

/// A mission the owner created on `daemon`; forwarded commands sign its current owner epoch.
async fn seed_mission(daemon: &AkortDaemon) -> (String, u64, u64) {
    let env = daemon.environment_id().to_owned();
    let project = daemon
        .submit(
            &Actor::owner(),
            v1::UpsertProjectRequest {
                meta: common::meta(common::target(&env), 0),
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
    let created = daemon
        .submit(
            &Actor::owner(),
            v1::CreateMissionRequest {
                meta: common::meta(
                    v1::Target {
                        project_id: Some(project.result.expect("project ref").id),
                        ..common::target(&env)
                    },
                    0,
                ),
                title: Some("k3 forwarded write".into()),
                runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
                interaction_mode: Some(v1::InteractionMode::Default as i32),
                worktree_policy: Some(v1::WorktreePolicy::IsolatedPerLane as i32),
                ..Default::default()
            },
        )
        .await
        .expect("mission");
    common::assert_accepted(&created);
    let mission_ref = created.result.expect("mission ref");
    let (id, revision) = (mission_ref.id, mission_ref.revision);
    let epoch = daemon
        .read(|state| state.internal.missions.get(&id).map(|m| m.owner_epoch))
        .expect("owner epoch");
    assert!(epoch >= 1, "a forwarded command signs a real owner epoch");
    (id, epoch, revision)
}

fn host_receipts(daemon: &AkortDaemon, message_id: &str) -> usize {
    daemon.read(|state| {
        state
            .rows::<v1::HostReceipt>()
            .values()
            .filter(|row| row.message_id == message_id)
            .count()
    })
}

/// No kind applies nothing: `CancelAck` needs a live dispatch and `OwnerChanged` a purge proof.
fn peer_payload() -> v1::PeerPayload {
    v1::PeerPayload { kind: None }
}

/// A peer-message id that carries every leak marker, so a plaintext hop would be caught.
fn marked(label: &str) -> String {
    format!("{label}:{SECRET_PROMPT}")
}

/// A's live session to B over the tapped relay, as its IK handshake hash.
async fn dial_over_relay(duo: &Duo) -> Option<[u8; 32]> {
    let session = within(
        "peer session",
        peer_router::peer_session(&duo.a.daemon, ENV_B),
    )
    .await
    .expect("A dials B through the tapped relay");
    assert_eq!(session.ctx.transport, Transport::CoordNoise);
    match session.ctx.binding {
        ChannelBinding::Noise(hash) => Some(hash),
        _ => None,
    }
}

/// A device paired with B writes through gateway A: the client's typed signer builds the
/// envelope (`owner_epoch` from the command's target, fence 0 on an undispatched lane), A relays
/// it to B over Mode 2 (Noise IK) through the spawned relay and the tap, B re-proves it and
/// applies it once, a replay converges on the same receipt, and the tap saw only ciphertext.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forwarded_write_receipt_through_gateway_over_mode2() {
    let duo = duo().await;
    let (a, b) = (&duo.a.daemon, &duo.b.daemon);
    let device = pair_device_directly(b, "k3-phone").await;
    let (mission_id, owner_epoch, revision) = seed_mission(b).await;
    let now_ms = u64::try_from(a.mesh().clock().now_ms()).expect("now");
    let rid = common::rid();
    let command = Command::ArchiveMission(v1::ArchiveMissionRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: rid.clone(),
            target: Some(v1::Target {
                mission_id: Some(mission_id),
                owner_epoch,
                ..common::target(ENV_B)
            }),
            device_id: device.device_id().to_owned(),
            expected_revision: revision,
        }),
        archived: true,
    });
    let envelope = sign_forwarded_command(
        &device,
        &command,
        ForwardOptions {
            operation_scope: "write",
            dispatch_fence: 0,
            expires_at_ms: now_ms + 60_000,
        },
        now_ms,
    )
    .expect("typed forwarded-command signer");

    let before = duo.b.side_effects().await;
    IkHandshake::of(dial_over_relay(&duo).await);
    let first = within(
        "forward A→B",
        peer_router::relay_forward(a, envelope.clone()),
    )
    .await
    .expect("forwarded over Mode 2");
    common::assert_accepted(&first);
    assert_eq!(first.client_request_id, rid);
    let applied = duo.b.side_effects().await;
    assert_eq!(
        rows(&applied, "receipts"),
        rows(&before, "receipts") + 1,
        "B applied the forwarded write exactly once"
    );

    let replay = within("replay A→B", peer_router::relay_forward(a, envelope))
        .await
        .expect("replay over Mode 2");
    assert_eq!(replay, first, "the gateway path converges on one receipt");
    assert_eq!(
        duo.b.side_effects().await,
        applied,
        "a replay writes nothing"
    );

    let seen = wire_view(&duo.tap, &duo.relay);
    assert!(
        seen.iter()
            .any(|t| t.starts_with("c2s ws:") && t.contains(r#""type":"data""#)),
        "the scan covers the relayed Noise data frames"
    );
    assert_no_markers(&seen, &[&duo.a.state_dir, &duo.b.state_dir, SECRET_PROMPT]);
}

/// A delivers a signed `DeliverPeerMessage` to B over Mode 2 through the spawned relay and the
/// tap: B persists exactly one `HostReceipt` for the message id, a resend adds none and writes
/// nothing, the relay's wakeups stay `generic`, and no frame carries a plaintext marker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn daemon_to_daemon_deliver_peer_message_persists_over_mode2() {
    let duo = duo().await;
    let (a, b) = (&duo.a.daemon, &duo.b.daemon);
    let before = duo.b.side_effects().await;
    let message = marked("k3-peer-1");

    IkHandshake::of(dial_over_relay(&duo).await);
    let receipt = within(
        "DeliverPeerMessage",
        peer_router::send_peer_message(a, ENV_B, &message, peer_payload()),
    )
    .await
    .expect("delivered over Mode 2");
    assert_eq!(receipt.phase(), v1::ReceiptPhase::Completed);
    let delivered = duo.b.side_effects().await;
    assert_eq!(host_receipts(b, &message), 1, "B persisted exactly one row");
    assert!(delivered.0 > before.0, "the delivery advanced B's ledger");
    assert!(rows(&delivered, "entities") > rows(&before, "entities"));

    within(
        "DeliverPeerMessage resend",
        peer_router::send_peer_message(a, ENV_B, &message, peer_payload()),
    )
    .await
    .expect("a resend of the same message id");
    assert_eq!(host_receipts(b, &message), 1, "a resend adds no row");
    assert_eq!(
        duo.b.side_effects().await,
        delivered,
        "a resend writes nothing"
    );

    assert_generic_wakes(&duo.tap, &duo.relay, &duo.a).await;
    let seen = wire_view(&duo.tap, &duo.relay);
    assert!(
        seen.iter()
            .any(|t| t.starts_with("c2s ws:") && t.contains(r#""type":"data""#)),
        "the scan covers the relayed Noise data frames"
    );
    assert_no_markers(&seen, &[&duo.a.state_dir, &duo.b.state_dir, SECRET_PROMPT]);
}

/// One flipped ciphertext byte in an A→B frame kills that Noise session at B: B sends
/// `SessionClose` within `TEARDOWN_DEADLINE`, nothing is applied, nothing is re-sent, and the
/// caller's next message runs on a new session (a new IK handshake) and lands once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flipped_byte_on_a_daemon_to_daemon_frame_tears_down_with_no_side_effects() {
    let duo = duo().await;
    let (a, b) = (&duo.a.daemon, &duo.b.daemon);
    let b_node = duo.b.node_id();
    IkHandshake::of(dial_over_relay(&duo).await);
    within(
        "warm-up delivery",
        peer_router::send_peer_message(a, ENV_B, "k3-warm", peer_payload()),
    )
    .await
    .expect("warm-up delivery over the live session");
    let before = duo.b.side_effects().await;
    let sessions_before = duo.tap.data_sessions(&b_node);
    let frames_before = duo.tap.data_frames(&b_node).len();
    let ik_before = IkHandshake::of(dial_over_relay(&duo).await);
    let closes_before = session_closes(&duo.b.signals.borrow()).count();

    duo.tap.arm_flip(b_node.clone());
    let (sent, closed) = tokio::join!(
        tokio::time::timeout(
            TEARDOWN_DEADLINE,
            peer_router::send_peer_message(a, ENV_B, "k3-tampered", peer_payload()),
        ),
        nth_close(&duo.b.signals, closes_before, TEARDOWN_DEADLINE)
    );
    let failure = sent
        .expect("the sender tears the dead session down within TEARDOWN_DEADLINE")
        .expect_err("a tampered frame never yields a receipt");
    assert_eq!(
        failure.code(),
        tonic::Code::Unavailable,
        "the send ends as a transport teardown; any server verdict means it was re-sent: {failure}"
    );
    assert_eq!(
        duo.tap.flipped(),
        1,
        "exactly one relayed frame was tampered"
    );
    assert_eq!(
        duo.tap.sessions_since(&b_node, frames_before),
        BTreeSet::from([closed.clone()]),
        "exactly one attempt: a message that got any server verdict needs a new IK session, and \
         only the tampered one carried traffic"
    );
    assert!(
        sessions_before.contains(&closed),
        "B closed the session the tampered frame rode on"
    );
    assert_eq!(host_receipts(b, "k3-tampered"), 0, "nothing was applied");
    assert_eq!(duo.b.side_effects().await, before, "no side effects");

    within(
        "caller-initiated delivery",
        peer_router::send_peer_message(a, ENV_B, "k3-after", peer_payload()),
    )
    .await
    .expect("a new call runs on a new session");
    ik_before.assert_renewed(
        dial_over_relay(&duo).await,
        "the next call ran a fresh IK handshake",
    );
    assert_eq!(host_receipts(b, "k3-after"), 1);
    assert_eq!(
        host_receipts(b, "k3-tampered"),
        0,
        "the redial did not re-send the tampered message"
    );
    let closes: Vec<String> = session_closes(&duo.b.signals.borrow())
        .skip(closes_before)
        .map(str::to_owned)
        .collect();
    assert!(
        closes.iter().all(|session| *session == closed),
        "only the tampered session was closed, the new one survives: {closes:?}"
    );
}

// ---------------------------------------------------------------- real akortd startup

/// A state dir short enough for a Unix socket path (`SUN_LEN`), removed on drop.
struct ShortDir(PathBuf);

impl ShortDir {
    fn new() -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let path = PathBuf::from("/tmp").join(format!("k3-{}", &id[id.len() - 8..]));
        std::fs::create_dir_all(&path).expect("create short state dir");
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for ShortDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Owns a spawned process from the moment it exists, so no early exit leaves it running.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The shipped `akortd` binary started with its Mode 2 flags; killed on drop.
struct Akortd {
    _child: KillOnDrop,
    dir: ShortDir,
    environment_id: String,
}

impl Akortd {
    /// Mode 2 comes only from `--coord-url`, `--coord-ca`, `--coord-operator-pub` and
    /// `--coord-generic-wake`, so broken CLI wiring leaves this without a relay connection.
    async fn spawn(tap: &WireTap) -> Self {
        let dir = ShortDir::new();
        let ca = dir.path().join("relay-ca.pem");
        std::fs::write(&ca, &tap.ca_pem).expect("write the relay CA");
        let operator = URL_SAFE_NO_PAD.encode(
            ed25519_dalek::SigningKey::from_bytes(&OPERATOR_SEED)
                .verifying_key()
                .to_bytes(),
        );
        let mut child = KillOnDrop(
            Process::new(env!("CARGO_BIN_EXE_akortd"))
                .env_remove("AKORT_COORD_URL")
                .env("RUST_LOG", "info")
                .arg("--state-dir")
                .arg(dir.path())
                .arg("--seed-atlas")
                .args(["--coord-url", &tap.coordination_url()])
                .arg("--coord-ca")
                .arg(&ca)
                .args(["--coord-operator-pub", &operator, "--coord-generic-wake"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn akortd"),
        );
        let stdout = child.0.stdout.take().expect("akortd stdout");
        let stderr = child.0.stderr.take().expect("akortd stderr");
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("akortd: {line}");
            }
        });
        let (tx, rx) = oneshot::channel();
        std::thread::spawn(move || {
            let mut tx = Some(tx);
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                eprintln!("akortd out: {line}");
                let ready = line
                    .strip_prefix("akortd ready environment=")
                    .and_then(|rest| rest.split_whitespace().next());
                if let (Some(tx), Some(env)) = (tx.take(), ready) {
                    let _ = tx.send(env.to_owned());
                }
            }
        });
        let environment_id = tokio::time::timeout(EVENT_DEADLINE, rx)
            .await
            .expect("akortd became ready in time")
            .expect("akortd exited before it was ready");
        Self {
            _child: child,
            dir,
            environment_id,
        }
    }
}

/// The production startup path end to end: `akortd` reads its Mode 2 flags, trusts only the
/// `--coord-ca` root, enrolls and connects through the tap, publishes a rendezvous for an offer
/// made over its own socket, and then serves a phone paired through the relay over Noise IK.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn akortd_cli_mode2_startup_enrolls_pairs_and_serves_through_the_tap() {
    let relay = Relay::spawn().await;
    let tap = WireTap::start(relay.addr).await;
    let akortd = Akortd::spawn(&tap).await;
    tap.wait_seen("akortd enrolling its signer", |seen| {
        seen.iter()
            .any(|t| t.contains("POST /v2/ns/") && t.contains("/signers"))
    })
    .await;
    tap.wait_seen("akortd's tunnel hello", |seen| {
        seen.iter()
            .any(|t| t.starts_with("c2s ws:") && t.contains("node_pub_b64"))
    })
    .await;

    let owner = BackendMode::local_unix(akortd.dir.path())
        .connect_with_token_file(None, "owner", "desktop-local")
        .await
        .expect("owner client over akortd's own socket");
    let qr = within(
        "CreatePairingOffer",
        owner
            .client
            .create_pairing_offer(v1::CreatePairingOfferRequest::default()),
    )
    .await
    .expect("owner creates an offer")
    .qr
    .expect("qr");
    assert_eq!(
        qr.coordination_url.as_deref(),
        Some(tap.coordination_url().as_str()),
        "the QR names the relay `--coord-url` gave"
    );
    assert_eq!(qr.origin_env_id, akortd.environment_id);
    tap.wait_seen("akortd publishing the rendezvous", |seen| {
        seen.iter().any(|t| t.contains("POST /v1/rendezvous"))
    })
    .await;

    let env = akortd.environment_id.clone();
    let phone = pair_with_qr(qr, &tap, "k3-phone", env.clone()).await;
    assert!(
        !phone
            .list_missions(&env)
            .await
            .expect("ListMissions over Mode 2")
            .rows
            .is_empty(),
        "the seeded missions arrive through the relay"
    );
    let request = phone.queue_request(&env).await;
    let crid = request
        .meta
        .as_ref()
        .expect("meta")
        .client_request_id
        .clone();
    let receipt = phone.send(request).await.expect("write over Mode 2");
    common::assert_accepted(&receipt);
    assert_eq!(
        phone.receipt(&env, &crid).await.lookup,
        Some(v1::receipt_lookup::Lookup::Receipt(receipt))
    );
    assert_no_markers(
        &wire_view(&tap, &relay),
        &[&akortd.dir.path().display().to_string(), SECRET_PROMPT],
    );
}
