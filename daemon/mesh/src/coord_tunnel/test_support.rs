//! A Mode 2 origin with a scripted relay and coordination server, for every crate that tests one.

use chrono::{TimeZone, Utc};
use ed25519_dalek::SigningKey;
use parking_lot::Mutex;

use super::*;
use crate::test_host::{CoreConfig, TestHost};
use crate::test_support::TempDir;
use crate::{DeviceGrant, Scope, ScopeSet};
use akort_daemon_kernel::clock::ManualClock;

pub const ENV: &str = "env-origin";

pub const OPERATOR_SEED: [u8; 32] = [42; 32];

pub const NOW_MS: u64 = 1_764_547_200_000;

pub struct Origin {
    pub daemon: Arc<DaemonCore>,
    pub clock: Arc<ManualClock>,
    pub _dir: TempDir,
}

impl Origin {
    pub fn tick(&self, ms: i64) {
        self.clock.advance(chrono::Duration::milliseconds(ms));
    }
}

pub fn origin_on(
    host: &TestHost,
    label: &str,
    extra: impl FnOnce(CoreConfig) -> CoreConfig,
) -> Origin {
    let dir = TempDir::new(&format!("coord-{label}"));
    let clock = Arc::new(ManualClock::new(
        Utc.timestamp_millis_opt(NOW_MS as i64).unwrap(),
    ));
    let daemon = host.open(extra(
        CoreConfig::new(&dir.0)
            .with_environment(ENV, ENV)
            .with_clock(clock.clone()),
    ));
    Origin {
        daemon,
        clock,
        _dir: dir,
    }
}

pub fn operator() -> SigningKey {
    SigningKey::from_bytes(&OPERATOR_SEED)
}

pub fn config() -> CoordConfig {
    CoordConfig {
        coordination_url: "https://coord.example".into(),
        enabled: true,
        operator_pub: Some(operator().verifying_key().to_bytes()),
        wake_privacy: WakePrivacy::Typed,
        tls: None,
    }
}

pub type Script = Box<dyn FnMut(&HttpRequest) -> HttpReply + Send>;

#[derive(Clone)]
pub struct FakeHttp {
    pub log: Arc<Mutex<Vec<HttpRequest>>>,
    pub script: Arc<Mutex<Script>>,
    pub notify: Option<mpsc::UnboundedSender<String>>,
}

impl FakeHttp {
    pub fn new(script: impl FnMut(&HttpRequest) -> HttpReply + Send + 'static) -> Self {
        Self {
            log: Arc::default(),
            script: Arc::new(Mutex::new(Box::new(script))),
            notify: None,
        }
    }

    /// Reports each request's `METHOD /path` as it is sent, so tests await requests as events.
    pub fn notifying(mut self) -> (Self, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        self.notify = Some(tx);
        (self, rx)
    }

    /// Enrollment succeeds and nothing is revoked.
    pub fn enrolled() -> Self {
        Self::relay(Arc::default())
    }

    /// Enrollment succeeds; revocation fetches return `revocations`.
    pub(super) fn relay(revocations: Arc<Mutex<Vec<RevocationEnvelope>>>) -> Self {
        Self::new(move |request| match request.method {
            http::Method::GET => reply(
                200,
                serde_json::json!({ "revocations": *revocations.lock() }),
            ),
            _ => reply(201, serde_json::json!({ "enrolled": true })),
        })
    }

    pub fn routes(&self) -> Vec<String> {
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

    pub fn bodies(&self) -> Vec<serde_json::Value> {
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

pub fn reply(status: u16, body: serde_json::Value) -> HttpReply {
    HttpReply {
        status,
        body: serde_json::to_vec(&body).unwrap(),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Sent {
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
pub struct RelayMode {
    /// Predates `session_close`: every signal draws `invalid_body`.
    pub old: bool,
    /// The next this many signals are refused for capacity.
    pub reject_controls: u32,
    /// The next this many in-band fallback closes are refused for capacity.
    pub reject_fallbacks: u32,
    /// Every write blocks forever, like a WebSocket whose peer stopped reading.
    pub stall: bool,
    /// Self-addressed frames and errors wait in `held` until [`Relay::release`].
    pub hold: bool,
    pub held: Vec<TunnelEvent>,
}

pub struct FakeLink {
    pub events: mpsc::UnboundedReceiver<TunnelEvent>,
    /// Weak, so dropping [`Relay::events`] still ends the connection.
    pub loopback: mpsc::WeakUnboundedSender<TunnelEvent>,
    pub seq: Arc<std::sync::atomic::AtomicU64>,
    pub mode: Arc<Mutex<RelayMode>>,
    pub sent: mpsc::UnboundedSender<Sent>,
    pub relay_instance_id: Option<String>,
    pub acked: Option<u64>,
}

pub struct Relay {
    pub events: mpsc::UnboundedSender<TunnelEvent>,
    pub sent: mpsc::UnboundedReceiver<Sent>,
    pub seq: Arc<std::sync::atomic::AtomicU64>,
    pub mode: Arc<Mutex<RelayMode>>,
    /// Closes seen while waiting for acks; [`Relay::until_ack`] sets them aside.
    pub closes: Vec<Sent>,
}

pub const ORIGIN_NODE: &str = "origin-node";

pub const JOINER: &str = "joiner-node";

impl FakeLink {
    /// What the relay sends back to us, in the order it would: errors before later echoes.
    pub fn reply(&self, event: TunnelEvent) {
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

pub fn fake_link() -> (FakeLink, Relay) {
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
    pub fn welcome(&self, relay_instance_id: &str) {
        self.events
            .send(TunnelEvent::Welcome {
                relay_instance_id: relay_instance_id.into(),
                resumed: false,
            })
            .unwrap();
    }

    pub fn data(&mut self, session_id: &str, bytes: &[u8]) -> u64 {
        let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.data_at(session_id, bytes, seq)
    }

    /// Delivers at an explicit seq: one below every pending seq is acked as soon as it is
    /// processed, which makes it a sync point even while other sessions hold acks back.
    pub fn data_at(&mut self, session_id: &str, bytes: &[u8], seq: u64) -> u64 {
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

    pub fn release(&self) {
        let mut mode = self.mode.lock();
        mode.hold = false;
        for event in mode.held.drain(..) {
            self.events.send(event).unwrap();
        }
    }

    pub async fn next(&mut self) -> Sent {
        self.sent.recv().await.expect("link alive")
    }

    /// Everything sent up to and including `done`.
    pub async fn until(&mut self, done: impl Fn(&Sent) -> bool) -> Vec<Sent> {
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
    pub async fn until_ack(&mut self, seq: u64) -> Vec<Sent> {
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

pub(super) fn core(origin: &Origin, http: FakeHttp) -> Arc<Core<FakeHttp>> {
    Arc::new(Core::new(&origin.daemon, &config(), http).unwrap())
}

pub async fn admit_device_as(o: &Origin, device_id: &str, revoked: bool) -> noise::StaticKeypair {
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
        .host(move |tx| crate::insert_device_key(tx, &grant, b"cert", 0))
        .await
        .unwrap()
        .unwrap();
    device
}

/// The push worker alone, on the caller's own event stream; dropping it stops the worker.
pub fn spawn_push_worker(
    origin: &Origin,
    http: FakeHttp,
    events: broadcast::Receiver<Arc<CommitBatch>>,
    commands: mpsc::UnboundedReceiver<PushCommand>,
) -> impl Drop + use<> {
    AbortOnDrop(tokio::spawn(push_worker(
        core(origin, http),
        events,
        commands,
        PushWatch::default(),
    )))
}

impl<H: CoordHttp> CoordTunnel<H> {
    /// The push tokens the server holds; the worker keeps this locked from a commit through its token check.
    pub async fn synced_push_tokens(&self) -> usize {
        self.core.synced_push.lock().await.len()
    }
}
