//! Coordination tunnel client (contract delta v3 on `/v1/tunnel`) with the S4 delivery rules.
//!
//! The relay only ever sees opaque Noise ciphertext. Delivery is at-least-once: every
//! relayed frame carries a per-destination `seq`, and the receiver acks cumulatively only
//! after it has processed the frame. Dedupe state is keyed by the relay's
//! `relay_instance_id` and survives reconnects through [`DeliveryCursor`]. Every new
//! connection (reconnect or relay resume) invalidates all Noise sessions that ran over the
//! previous one; callers run a fresh IK on new `session_id`s.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signer, SigningKey};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use zeroize::Zeroizing;

/// Relay cap on one frame's decoded ciphertext (wire contract).
pub const MAX_FRAME_CIPHERTEXT_BYTES: usize = 1024 * 1024;
const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const TUNNEL_HELLO_LABEL: &str = "akort-tunnel-v1";
const RELAY_V2_LABEL: &str = "akort-relay-v2";

#[derive(Debug, thiserror::Error)]
pub enum TunnelError {
    #[error("tunnel url must use wss://")]
    InsecureUrl,
    #[error("websocket: {0}")]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("relay handshake timed out")]
    HandshakeTimeout,
    #[error("relay protocol violation: {0}")]
    Protocol(&'static str),
    #[error("relay rejected hello")]
    HelloRejected,
    #[error("ciphertext must be 1..={MAX_FRAME_CIPHERTEXT_BYTES} bytes")]
    FrameSize,
    #[error("ack {seq} was never delivered (delivered up to {delivered:?})")]
    AckBeyondDelivered { seq: u64, delivered: Option<u64> },
    #[error("tunnel closed")]
    Closed,
}

pub struct TunnelConfig {
    /// `wss://host[:port]/v1/tunnel`; plaintext `ws://` is refused.
    pub url: String,
    pub environment_id: String,
    pub node_signing_key: Zeroizing<[u8; 32]>,
    /// TLS client config; `None` uses the bundled webpki roots.
    pub tls: Option<Arc<rustls::ClientConfig>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalKind {
    IceOffer,
    IceAnswer,
    IceCandidate,
    DirectUpgraded,
    DirectLost,
    /// The sender ended this session; the 1-byte payload is its reason code. For IK sessions it
    /// is the only close signal: their data frames are raw Noise bytes with arbitrary chunking.
    SessionClose,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelEvent {
    /// Always the first event of a connection. Every Noise session that ran over an
    /// earlier connection is dead; `resumed` is false when the relay restarted.
    Welcome {
        relay_instance_id: String,
        resumed: bool,
    },
    Data {
        session_id: String,
        source_node: String,
        seq: u64,
        ciphertext: Vec<u8>,
    },
    Signal {
        session_id: String,
        source_node: String,
        seq: u64,
        kind: SignalKind,
        ciphertext: Vec<u8>,
    },
    /// Non-fatal relay error frame (the relay closes after repeated violations).
    RelayError {
        error: String,
    },
    Closed,
}

/// Highest acked `seq` of one node's queue on one relay instance; carry it across reconnects.
/// The relay numbers from 0, so `None` (not 0) means nothing has been acked yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeliveryCursor {
    relay_instance_id: Option<String>,
    node_id: Option<String>,
    acked: Option<u64>,
}

impl DeliveryCursor {
    /// Rebuilds a cursor persisted by the caller (e.g. across a daemon restart).
    pub fn restore(relay_instance_id: String, node_id: String, acked: Option<u64>) -> Self {
        Self {
            relay_instance_id: Some(relay_instance_id),
            node_id: Some(node_id),
            acked,
        }
    }

    pub fn node_id(&self) -> Option<&str> {
        self.node_id.as_deref()
    }

    pub fn relay_instance_id(&self) -> Option<&str> {
        self.relay_instance_id.as_deref()
    }

    pub fn acked(&self) -> Option<u64> {
        self.acked
    }

    fn covers(&self, seq: u64) -> bool {
        self.acked.is_some_and(|acked| seq <= acked)
    }
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub struct TunnelClient {
    ws: Ws,
    node_id: String,
    cursor: DeliveryCursor,
    /// Highest `seq` handed to the caller on this connection.
    delivered: Option<u64>,
    /// Last ack sent on this connection: the relay only accepts acks for seqs written on the
    /// current connection, monotonically, or an exact repeat of the previous one.
    conn_acked: Option<u64>,
    pending_welcome: Option<TunnelEvent>,
}

impl TunnelClient {
    pub async fn connect(config: TunnelConfig) -> Result<Self, TunnelError> {
        Self::connect_with_cursor(config, DeliveryCursor::default()).await
    }

    /// Connects and authenticates. A different `relay_instance_id` or node key resets the cursor.
    pub async fn connect_with_cursor(
        config: TunnelConfig,
        cursor: DeliveryCursor,
    ) -> Result<Self, TunnelError> {
        if !config.url.starts_with("wss://") {
            return Err(TunnelError::InsecureUrl);
        }
        let signing = SigningKey::from_bytes(&config.node_signing_key);
        let node_pub = signing.verifying_key().to_bytes();
        let connector = config.tls.map(tokio_tungstenite::Connector::Rustls);
        tokio::time::timeout(HANDSHAKE_TIMEOUT, async move {
            let (mut ws, _) = tokio_tungstenite::connect_async_tls_with_config(
                &config.url,
                None,
                false,
                connector,
            )
            .await?;
            let nonce_b64 = match next_server_frame(&mut ws).await? {
                ServerFrame::Challenge { nonce_b64 } => nonce_b64,
                _ => return Err(TunnelError::Protocol("expected challenge")),
            };
            let sig =
                signing.sign(tunnel_hello_message(&nonce_b64, &config.environment_id).as_bytes());
            send_json(
                &mut ws,
                &ClientFrame::Hello {
                    node_pub_b64: b64(&node_pub),
                    environment_id: config.environment_id.clone(),
                    sig_b64: b64(&sig.to_bytes()),
                },
            )
            .await?;
            let (node_id, relay_instance_id) = match next_server_frame(&mut ws).await {
                Ok(ServerFrame::Welcome {
                    node_id,
                    relay_instance_id,
                    ..
                }) => (node_id, relay_instance_id),
                Ok(_) => return Err(TunnelError::Protocol("expected welcome")),
                Err(TunnelError::Closed) => return Err(TunnelError::HelloRejected),
                Err(err) => return Err(err),
            };
            if node_id != node_id_from_pub(&node_pub) {
                return Err(TunnelError::Protocol("welcome node_id mismatch"));
            }
            let resumed = cursor.relay_instance_id.as_deref() == Some(relay_instance_id.as_str())
                && cursor.node_id.as_deref() == Some(node_id.as_str());
            let cursor = if resumed {
                cursor
            } else {
                DeliveryCursor {
                    relay_instance_id: Some(relay_instance_id.clone()),
                    node_id: Some(node_id.clone()),
                    acked: None,
                }
            };
            Ok(Self {
                ws,
                node_id,
                delivered: cursor.acked,
                conn_acked: None,
                cursor,
                pending_welcome: Some(TunnelEvent::Welcome {
                    relay_instance_id,
                    resumed,
                }),
            })
        })
        .await
        .map_err(|_| TunnelError::HandshakeTimeout)?
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    pub fn cursor(&self) -> &DeliveryCursor {
        &self.cursor
    }

    pub async fn send_data(
        &mut self,
        session_id: &str,
        dest_node: &str,
        ciphertext: &[u8],
    ) -> Result<(), TunnelError> {
        if ciphertext.is_empty() || ciphertext.len() > MAX_FRAME_CIPHERTEXT_BYTES {
            return Err(TunnelError::FrameSize);
        }
        let frame = ClientFrame::Data(DataFrame {
            source_id: self.node_id.clone(),
            dest_id: dest_node.to_owned(),
            session_id: session_id.to_owned(),
            byte_len: ciphertext.len() as u64,
            timestamp_ms: now_ms(),
            ciphertext_b64: b64(ciphertext),
        });
        send_json(&mut self.ws, &frame).await
    }

    /// Sends a session signal (e.g. [`SignalKind::SessionClose`]) to `dest_node`.
    pub async fn send_signal(
        &mut self,
        session_id: &str,
        dest_node: &str,
        kind: SignalKind,
        payload: &[u8],
    ) -> Result<(), TunnelError> {
        if payload.is_empty() || payload.len() > MAX_FRAME_CIPHERTEXT_BYTES {
            return Err(TunnelError::FrameSize);
        }
        let frame = ClientFrame::Signal(SignalFrame {
            source_id: self.node_id.clone(),
            dest_id: dest_node.to_owned(),
            session_id: session_id.to_owned(),
            timestamp_ms: now_ms(),
            kind,
            ciphertext_b64: b64(payload),
        });
        send_json(&mut self.ws, &frame).await
    }

    /// Cumulatively acks every frame up to `seq`. Call only after the frame is processed:
    /// decrypted into a session, or deterministically discarded (duplicate, unknown
    /// session, or AEAD failure after tearing that session down).
    pub async fn ack(&mut self, seq: u64) -> Result<(), TunnelError> {
        if self.cursor.covers(seq) {
            return Ok(());
        }
        if self.delivered.is_none_or(|delivered| seq > delivered) {
            return Err(TunnelError::AckBeyondDelivered {
                seq,
                delivered: self.delivered,
            });
        }
        send_json(&mut self.ws, &ClientFrame::Ack { seq }).await?;
        self.cursor.acked = Some(seq);
        self.conn_acked = Some(seq);
        Ok(())
    }

    /// Next event. Already-acked duplicates are re-acked on this connection and skipped.
    pub async fn recv(&mut self) -> Result<TunnelEvent, TunnelError> {
        if let Some(welcome) = self.pending_welcome.take() {
            return Ok(welcome);
        }
        loop {
            let frame = match next_server_frame(&mut self.ws).await {
                Ok(frame) => frame,
                Err(TunnelError::Closed) => return Ok(TunnelEvent::Closed),
                Err(err) => return Err(err),
            };
            let (seq, event) = match frame {
                ServerFrame::Data(f) => (
                    f.seq,
                    TunnelEvent::Data {
                        session_id: f.frame.session_id,
                        source_node: f.frame.source_id,
                        seq: f.seq,
                        ciphertext: decode_ciphertext(&f.frame.ciphertext_b64)?,
                    },
                ),
                ServerFrame::Signal(f) => (
                    f.seq,
                    TunnelEvent::Signal {
                        session_id: f.frame.session_id,
                        source_node: f.frame.source_id,
                        seq: f.seq,
                        kind: f.frame.kind,
                        ciphertext: decode_ciphertext(&f.frame.ciphertext_b64)?,
                    },
                ),
                ServerFrame::Error { error } => return Ok(TunnelEvent::RelayError { error }),
                ServerFrame::Challenge { .. } | ServerFrame::Welcome { .. } => {
                    return Err(TunnelError::Protocol("unexpected handshake frame"));
                }
            };
            if self.cursor.covers(seq) {
                // Re-ack with a seq this connection actually carried (or repeat its last ack),
                // never the cursor's high-water, which may not be resent yet.
                let reack = self.conn_acked.map_or(seq, |last| seq.max(last));
                send_json(&mut self.ws, &ClientFrame::Ack { seq: reack }).await?;
                self.conn_acked = Some(reack);
                continue;
            }
            if self.delivered.is_some_and(|delivered| seq <= delivered) {
                return Err(TunnelError::Protocol("seq went backwards"));
            }
            self.delivered = Some(seq);
            return Ok(event);
        }
    }

    pub async fn close(mut self) -> Result<(), TunnelError> {
        match self.ws.close(None).await {
            Ok(()) | Err(tokio_tungstenite::tungstenite::Error::ConnectionClosed) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

/// Headers for `POST /v1/relay` (`X-Akort-Node-Pub`, `X-Akort-Node-Sig`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayPostAuth {
    pub node_pub_b64: String,
    pub node_sig_b64: String,
}

/// Signs a relay POST over the v2 string, which binds the full routing envelope.
pub fn sign_relay_v2(
    node_signing_key: &[u8; 32],
    dest_id: &str,
    session_id: &str,
    signal_kind: Option<SignalKind>,
    timestamp_ms: u64,
    ciphertext: &[u8],
) -> RelayPostAuth {
    let signing = SigningKey::from_bytes(node_signing_key);
    let node_pub = signing.verifying_key().to_bytes();
    let msg = relay_message_v2(
        &node_id_from_pub(&node_pub),
        dest_id,
        session_id,
        signal_kind,
        timestamp_ms,
        ciphertext,
    );
    RelayPostAuth {
        node_pub_b64: b64(&node_pub),
        node_sig_b64: b64(&signing.sign(msg.as_bytes()).to_bytes()),
    }
}

pub fn node_id_from_pub(node_pub: &[u8; 32]) -> String {
    hex::encode(Sha256::digest(node_pub))
}

fn tunnel_hello_message(nonce_b64: &str, environment_id: &str) -> String {
    format!("{TUNNEL_HELLO_LABEL}\n{nonce_b64}\n{environment_id}")
}

fn relay_message_v2(
    source_id: &str,
    dest_id: &str,
    session_id: &str,
    signal_kind: Option<SignalKind>,
    timestamp_ms: u64,
    ciphertext: &[u8],
) -> String {
    let kind = signal_kind.map_or("-", SignalKind::as_str);
    let digest = hex::encode(Sha256::digest(ciphertext));
    format!(
        "{RELAY_V2_LABEL}\n{source_id}\n{dest_id}\n{session_id}\n{kind}\n{timestamp_ms}\n{digest}"
    )
}

impl SignalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::IceOffer => "ice_offer",
            Self::IceAnswer => "ice_answer",
            Self::IceCandidate => "ice_candidate",
            Self::DirectUpgraded => "direct_upgraded",
            Self::DirectLost => "direct_lost",
            Self::SessionClose => "session_close",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DataFrame {
    source_id: String,
    dest_id: String,
    session_id: String,
    byte_len: u64,
    timestamp_ms: u64,
    ciphertext_b64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignalFrame {
    source_id: String,
    dest_id: String,
    session_id: String,
    timestamp_ms: u64,
    kind: SignalKind,
    ciphertext_b64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Sequenced<T> {
    seq: u64,
    #[serde(flatten)]
    frame: T,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientFrame {
    Hello {
        node_pub_b64: String,
        environment_id: String,
        sig_b64: String,
    },
    Data(DataFrame),
    Signal(SignalFrame),
    Ack {
        seq: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerFrame {
    Challenge {
        nonce_b64: String,
    },
    Welcome {
        node_id: String,
        queued: usize,
        relay_instance_id: String,
    },
    Data(Sequenced<DataFrame>),
    Signal(Sequenced<SignalFrame>),
    Error {
        error: String,
    },
}

async fn next_server_frame(ws: &mut Ws) -> Result<ServerFrame, TunnelError> {
    loop {
        match ws.next().await {
            None | Some(Err(tokio_tungstenite::tungstenite::Error::ConnectionClosed)) => {
                return Err(TunnelError::Closed);
            }
            Some(Err(err)) => return Err(err.into()),
            Some(Ok(Message::Text(text))) => {
                return serde_json::from_str(text.as_str())
                    .map_err(|_| TunnelError::Protocol("malformed server frame"));
            }
            Some(Ok(Message::Close(_))) => return Err(TunnelError::Closed),
            Some(Ok(Message::Binary(_))) => {
                return Err(TunnelError::Protocol("binary frame"));
            }
            Some(Ok(_)) => {}
        }
    }
}

async fn send_json<T: Serialize>(ws: &mut Ws, frame: &T) -> Result<(), TunnelError> {
    let text = serde_json::to_string(frame).map_err(|_| TunnelError::Protocol("encode"))?;
    ws.send(Message::text(text)).await?;
    Ok(())
}

fn decode_ciphertext(value: &str) -> Result<Vec<u8>, TunnelError> {
    let bytes = URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| TunnelError::Protocol("invalid ciphertext base64"))?;
    if bytes.is_empty() || bytes.len() > MAX_FRAME_CIPHERTEXT_BYTES {
        return Err(TunnelError::Protocol("ciphertext size"));
    }
    Ok(bytes)
}

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ed25519_dalek::{Signature, VerifyingKey};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;

    const ENV: &str = "env-test";
    const PEER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    type ServerWs = WebSocketStream<tokio_rustls::server::TlsStream<TcpStream>>;

    struct FakeRelay {
        listener: TcpListener,
        acceptor: TlsAcceptor,
        client_tls: Arc<rustls::ClientConfig>,
    }

    impl FakeRelay {
        async fn start() -> Self {
            let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])
                .expect("self-signed cert");
            let cert_der: CertificateDer<'static> = certified.cert.der().clone();
            let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                certified.signing_key.serialize_der(),
            ));
            let server = rustls::ServerConfig::builder_with_provider(crate::tls::crypto_provider())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .expect("tls13")
                .with_no_client_auth()
                .with_single_cert(vec![cert_der.clone()], key_der)
                .expect("server config");
            let mut roots = rustls::RootCertStore::empty();
            roots.add(cert_der).expect("root");
            let client = rustls::ClientConfig::builder_with_provider(crate::tls::crypto_provider())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .expect("tls13")
                .with_root_certificates(roots)
                .with_no_client_auth();
            Self {
                listener: TcpListener::bind("127.0.0.1:0").await.expect("bind"),
                acceptor: TlsAcceptor::from(Arc::new(server)),
                client_tls: Arc::new(client),
            }
        }

        fn config(&self, key: [u8; 32]) -> TunnelConfig {
            let port = self.listener.local_addr().expect("addr").port();
            TunnelConfig {
                url: format!("wss://localhost:{port}/v1/tunnel"),
                environment_id: ENV.to_owned(),
                node_signing_key: Zeroizing::new(key),
                tls: Some(self.client_tls.clone()),
            }
        }

        /// Accepts one TLS + WebSocket upgrade and runs challenge/hello/welcome.
        async fn accept(&self, relay_instance_id: &str) -> (ServerWs, String) {
            let (tcp, _) = self.listener.accept().await.expect("accept");
            let tls = self.acceptor.accept(tcp).await.expect("tls handshake");
            let mut ws = tokio_tungstenite::accept_async(tls)
                .await
                .expect("ws upgrade");
            let nonce = b64(&[9u8; 32]);
            server_send(
                &mut ws,
                &ServerFrame::Challenge {
                    nonce_b64: nonce.clone(),
                },
            )
            .await;
            let ClientFrame::Hello {
                node_pub_b64,
                environment_id,
                sig_b64,
            } = server_recv(&mut ws).await
            else {
                panic!("expected hello");
            };
            assert_eq!(environment_id, ENV);
            let pub_bytes: [u8; 32] = URL_SAFE_NO_PAD
                .decode(node_pub_b64)
                .unwrap()
                .try_into()
                .unwrap();
            let sig: [u8; 64] = URL_SAFE_NO_PAD.decode(sig_b64).unwrap().try_into().unwrap();
            VerifyingKey::from_bytes(&pub_bytes)
                .unwrap()
                .verify_strict(
                    tunnel_hello_message(&nonce, ENV).as_bytes(),
                    &Signature::from_bytes(&sig),
                )
                .expect("hello signature verifies");
            let node_id = node_id_from_pub(&pub_bytes);
            server_send(
                &mut ws,
                &ServerFrame::Welcome {
                    node_id: node_id.clone(),
                    queued: 0,
                    relay_instance_id: relay_instance_id.to_owned(),
                },
            )
            .await;
            (ws, node_id)
        }
    }

    async fn server_send(ws: &mut ServerWs, frame: &ServerFrame) {
        ws.send(Message::text(serde_json::to_string(frame).unwrap()))
            .await
            .unwrap();
    }

    async fn server_recv(ws: &mut ServerWs) -> ClientFrame {
        loop {
            match ws.next().await.expect("frame").expect("ws ok") {
                Message::Text(t) => return serde_json::from_str(t.as_str()).expect("client frame"),
                Message::Ping(_) | Message::Pong(_) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    fn relayed(seq: u64, dest: &str, payload: &[u8]) -> ServerFrame {
        ServerFrame::Data(Sequenced {
            seq,
            frame: DataFrame {
                source_id: PEER.to_owned(),
                dest_id: dest.to_owned(),
                session_id: "s1".to_owned(),
                byte_len: payload.len() as u64,
                timestamp_ms: 1,
                ciphertext_b64: b64(payload),
            },
        })
    }

    #[tokio::test]
    async fn loopback_tls_websocket_tunnel_delivers_acks_and_dedupes() {
        let relay = FakeRelay::start().await;
        let config = relay.config([7; 32]);
        let (client, server) = tokio::join!(TunnelClient::connect(config), relay.accept("relay-1"));
        let mut client = client.expect("client connects over real TLS + WS upgrade");
        let (mut ws, node_id) = server;
        assert_eq!(client.node_id(), node_id);
        assert_eq!(
            client.recv().await.unwrap(),
            TunnelEvent::Welcome {
                relay_instance_id: "relay-1".to_owned(),
                resumed: false
            }
        );

        server_send(&mut ws, &relayed(1, &node_id, b"ct-1")).await;
        let TunnelEvent::Data {
            seq,
            ciphertext,
            source_node,
            ..
        } = client.recv().await.unwrap()
        else {
            panic!("expected data");
        };
        assert_eq!(
            (seq, ciphertext.as_slice(), source_node.as_str()),
            (1, &b"ct-1"[..], PEER)
        );
        assert!(matches!(
            client.ack(2).await,
            Err(TunnelError::AckBeyondDelivered {
                seq: 2,
                delivered: Some(1)
            })
        ));
        client.ack(1).await.unwrap();
        assert_eq!(server_recv(&mut ws).await, ClientFrame::Ack { seq: 1 });

        // A duplicate of an acked frame is re-acked at once and never surfaced.
        server_send(&mut ws, &relayed(1, &node_id, b"ct-1")).await;
        server_send(&mut ws, &relayed(2, &node_id, b"ct-2")).await;
        let (event, reack) = tokio::join!(client.recv(), server_recv(&mut ws));
        assert_eq!(reack, ClientFrame::Ack { seq: 1 });
        let TunnelEvent::Data { seq, .. } = event.unwrap() else {
            panic!("expected data");
        };
        assert_eq!(seq, 2);

        client.send_data("s1", PEER, b"outbound").await.unwrap();
        let ClientFrame::Data(sent) = server_recv(&mut ws).await else {
            panic!("expected data");
        };
        assert_eq!(
            (sent.source_id.as_str(), sent.dest_id.as_str()),
            (node_id.as_str(), PEER)
        );
        assert_eq!(sent.byte_len, 8);
        assert_eq!(
            URL_SAFE_NO_PAD.decode(&sent.ciphertext_b64).unwrap(),
            b"outbound"
        );

        ws.close(None).await.unwrap();
        assert_eq!(client.recv().await.unwrap(), TunnelEvent::Closed);
    }

    /// R6: the relay's first `seq` is 0; a fresh cursor must surface it, not drop it as a duplicate.
    #[tokio::test]
    async fn fresh_client_surfaces_seq_zero_and_dedupes_it_once_acked() {
        let relay = FakeRelay::start().await;
        let (client, (mut ws, node_id)) = tokio::join!(
            TunnelClient::connect(relay.config([7; 32])),
            relay.accept("relay-0")
        );
        let mut client = client.unwrap();
        client.recv().await.unwrap();
        assert!(matches!(
            client.ack(0).await,
            Err(TunnelError::AckBeyondDelivered {
                seq: 0,
                delivered: None
            })
        ));
        server_send(&mut ws, &relayed(0, &node_id, b"first")).await;
        assert!(matches!(
            client.recv().await.unwrap(),
            TunnelEvent::Data { seq: 0, .. }
        ));
        client.ack(0).await.unwrap();
        assert_eq!(server_recv(&mut ws).await, ClientFrame::Ack { seq: 0 });
        assert_eq!(client.cursor().acked(), Some(0));
        server_send(&mut ws, &relayed(0, &node_id, b"first")).await;
        server_send(&mut ws, &relayed(1, &node_id, b"second")).await;
        let (event, reack) = tokio::join!(client.recv(), server_recv(&mut ws));
        assert_eq!(reack, ClientFrame::Ack { seq: 0 });
        assert!(matches!(event.unwrap(), TunnelEvent::Data { seq: 1, .. }));
    }

    #[tokio::test]
    async fn cursor_survives_resume_and_resets_on_new_relay_instance() {
        let relay = FakeRelay::start().await;
        let node = node_id_from_pub(&SigningKey::from_bytes(&[7; 32]).verifying_key().to_bytes());
        let cursor = DeliveryCursor {
            relay_instance_id: Some("relay-1".to_owned()),
            node_id: Some(node),
            acked: Some(5),
        };
        let (client, (mut ws, node_id)) = tokio::join!(
            TunnelClient::connect_with_cursor(relay.config([7; 32]), cursor.clone()),
            relay.accept("relay-1")
        );
        let mut client = client.unwrap();
        assert!(matches!(
            client.recv().await.unwrap(),
            TunnelEvent::Welcome { resumed: true, .. }
        ));
        server_send(&mut ws, &relayed(5, &node_id, b"old")).await;
        server_send(&mut ws, &relayed(6, &node_id, b"new")).await;
        let (event, reack) = tokio::join!(client.recv(), server_recv(&mut ws));
        assert_eq!(reack, ClientFrame::Ack { seq: 5 });
        assert!(matches!(event.unwrap(), TunnelEvent::Data { seq: 6, .. }));

        let (client, (mut ws, node_id)) = tokio::join!(
            TunnelClient::connect_with_cursor(relay.config([7; 32]), cursor),
            relay.accept("relay-2")
        );
        let mut client = client.unwrap();
        assert!(matches!(
            client.recv().await.unwrap(),
            TunnelEvent::Welcome { resumed: false, .. }
        ));
        assert_eq!(client.cursor().acked(), None);
        server_send(&mut ws, &relayed(1, &node_id, b"fresh")).await;
        assert!(matches!(
            client.recv().await.unwrap(),
            TunnelEvent::Data { seq: 1, .. }
        ));
    }

    /// R1: the relay may not have processed our last ack, so it resends older frames first.
    /// Each re-ack must name a seq written on this connection, never the cursor's high-water.
    #[tokio::test]
    async fn resume_reacks_only_seqs_resent_on_this_connection() {
        let relay = FakeRelay::start().await;
        let node = node_id_from_pub(&SigningKey::from_bytes(&[7; 32]).verifying_key().to_bytes());
        let cursor = DeliveryCursor {
            relay_instance_id: Some("relay-1".to_owned()),
            node_id: Some(node),
            acked: Some(5),
        };
        let (client, (mut ws, node_id)) = tokio::join!(
            TunnelClient::connect_with_cursor(relay.config([7; 32]), cursor),
            relay.accept("relay-1")
        );
        let mut client = client.unwrap();
        client.recv().await.unwrap();
        for seq in [4, 5] {
            server_send(&mut ws, &relayed(seq, &node_id, b"dup")).await;
        }
        server_send(&mut ws, &relayed(6, &node_id, b"new")).await;
        let (event, acks) = tokio::join!(client.recv(), async {
            (server_recv(&mut ws).await, server_recv(&mut ws).await)
        });
        assert_eq!(
            acks,
            (ClientFrame::Ack { seq: 4 }, ClientFrame::Ack { seq: 5 })
        );
        assert!(matches!(event.unwrap(), TunnelEvent::Data { seq: 6, .. }));
    }

    #[tokio::test]
    async fn a_different_node_key_never_inherits_the_cursor() {
        let relay = FakeRelay::start().await;
        let node = node_id_from_pub(&SigningKey::from_bytes(&[7; 32]).verifying_key().to_bytes());
        let cursor = DeliveryCursor {
            relay_instance_id: Some("relay-1".to_owned()),
            node_id: Some(node),
            acked: Some(9),
        };
        let (client, (mut ws, node_id)) = tokio::join!(
            TunnelClient::connect_with_cursor(relay.config([8; 32]), cursor),
            relay.accept("relay-1")
        );
        let mut client = client.unwrap();
        assert!(matches!(
            client.recv().await.unwrap(),
            TunnelEvent::Welcome { resumed: false, .. }
        ));
        assert_eq!(client.cursor().acked(), None);
        server_send(&mut ws, &relayed(1, &node_id, b"fresh")).await;
        assert!(matches!(
            client.recv().await.unwrap(),
            TunnelEvent::Data { seq: 1, .. }
        ));
    }

    #[tokio::test]
    async fn untrusted_certificate_and_plaintext_url_are_refused() {
        let relay = FakeRelay::start().await;
        let mut config = relay.config([7; 32]);
        config.tls = Some(Arc::new(
            rustls::ClientConfig::builder_with_provider(crate::tls::crypto_provider())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(rustls::RootCertStore::empty())
                .with_no_client_auth(),
        ));
        let server = async {
            let (tcp, _) = relay.listener.accept().await.unwrap();
            relay
                .acceptor
                .accept(tcp)
                .await
                .expect_err("client aborts the handshake");
        };
        let (client, ()) = tokio::join!(TunnelClient::connect(config), server);
        assert!(matches!(client, Err(TunnelError::WebSocket(_))));

        let mut plain = relay.config([7; 32]);
        plain.url = plain.url.replacen("wss://", "ws://", 1);
        assert!(matches!(
            TunnelClient::connect(plain).await,
            Err(TunnelError::InsecureUrl)
        ));
    }

    #[test]
    fn relay_v2_signature_binds_the_routing_envelope() {
        let key = [3u8; 32];
        let auth = sign_relay_v2(&key, PEER, "s1", None, 42, b"ct");
        let pub_bytes = SigningKey::from_bytes(&key).verifying_key().to_bytes();
        let source = node_id_from_pub(&pub_bytes);
        let msg = relay_message_v2(&source, PEER, "s1", None, 42, b"ct");
        assert_eq!(
            msg,
            format!(
                "akort-relay-v2\n{source}\n{PEER}\ns1\n-\n42\n{}",
                hex::encode(Sha256::digest(b"ct"))
            )
        );
        let sig: [u8; 64] = URL_SAFE_NO_PAD
            .decode(&auth.node_sig_b64)
            .unwrap()
            .try_into()
            .unwrap();
        let vk = VerifyingKey::from_bytes(&pub_bytes).unwrap();
        vk.verify_strict(msg.as_bytes(), &Signature::from_bytes(&sig))
            .unwrap();
        let other = relay_message_v2(&source, PEER, "s2", None, 42, b"ct");
        assert!(
            vk.verify_strict(other.as_bytes(), &Signature::from_bytes(&sig))
                .is_err()
        );
        assert_eq!(
            relay_message_v2(&source, PEER, "s1", Some(SignalKind::IceOffer), 42, b"ct")
                .lines()
                .nth(4),
            Some("ice_offer")
        );
    }

    #[test]
    fn frame_json_matches_relay_wire() {
        let ack = serde_json::to_string(&ClientFrame::Ack { seq: 3 }).unwrap();
        assert_eq!(ack, r#"{"type":"ack","seq":3}"#);
        let welcome: ServerFrame = serde_json::from_str(
            r#"{"type":"welcome","node_id":"n","queued":0,"relay_instance_id":"r"}"#,
        )
        .unwrap();
        assert!(matches!(welcome, ServerFrame::Welcome { .. }));
        let data: ServerFrame = serde_json::from_str(&format!(
            r#"{{"type":"data","seq":4,"source_id":"{PEER}","dest_id":"{PEER}","session_id":"s","byte_len":2,"timestamp_ms":1,"ciphertext_b64":"YWI"}}"#
        ))
        .unwrap();
        assert!(matches!(data, ServerFrame::Data(Sequenced { seq: 4, .. })));
    }

    #[tokio::test]
    async fn session_close_signals_travel_both_ways() {
        let relay = FakeRelay::start().await;
        let (client, (mut ws, node_id)) = tokio::join!(
            TunnelClient::connect(relay.config([7; 32])),
            relay.accept("relay-c")
        );
        let mut client = client.unwrap();
        client.recv().await.unwrap();
        client
            .send_signal("s1", PEER, SignalKind::SessionClose, &[5])
            .await
            .unwrap();
        let ClientFrame::Signal(sent) = server_recv(&mut ws).await else {
            panic!("expected a signal");
        };
        assert_eq!(
            (sent.kind, sent.session_id.as_str()),
            (SignalKind::SessionClose, "s1")
        );
        assert_eq!(URL_SAFE_NO_PAD.decode(&sent.ciphertext_b64).unwrap(), [5]);
        let wire = serde_json::to_value(ClientFrame::Signal(sent)).unwrap();
        assert_eq!(wire["kind"], "session_close");

        server_send(
            &mut ws,
            &ServerFrame::Signal(Sequenced {
                seq: 0,
                frame: SignalFrame {
                    source_id: PEER.to_owned(),
                    dest_id: node_id,
                    session_id: "s2".to_owned(),
                    timestamp_ms: 1,
                    kind: SignalKind::SessionClose,
                    ciphertext_b64: b64(&[1]),
                },
            }),
        )
        .await;
        assert_eq!(
            client.recv().await.unwrap(),
            TunnelEvent::Signal {
                session_id: "s2".to_owned(),
                source_node: PEER.to_owned(),
                seq: 0,
                kind: SignalKind::SessionClose,
                ciphertext: vec![1],
            }
        );
    }
}
