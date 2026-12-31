//! What a daemon that holds peer daemons back refuses, as every shipped akortd does, and that phones keep working.

mod common;
#[path = "peer_hold_back/connections.rs"]
mod connections;
#[path = "peer_hold_back/phones.rs"]
mod phones;
#[cfg(feature = "mesh-test-hooks")]
#[path = "peer_hold_back/relay_phones.rs"]
mod relay_phones;
#[path = "peer_hold_back/statuses.rs"]
mod statuses;

use std::collections::BTreeMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::mesh::clock::FakeBootClock;
use akort_daemon_kernel::mesh::{PEER_DAEMONS_HELD_BACK, PeerDaemons, PeerPin, pin_peer};
use akort_daemon_mesh::host_keys::HostKeys;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::mesh_rpc;
use akort_proto::v1;
use common::TestDir;
use parking_lot::Mutex;
use tokio::net::TcpListener;
use tracing_subscriber::layer::{Context, SubscriberExt};

/// Bound on a step already in flight; never a pacing delay.
const BOUND: Duration = Duration::from_secs(30);

async fn within<T>(what: &str, step: impl Future<Output = T>) -> T {
    tokio::time::timeout(BOUND, step)
        .await
        .unwrap_or_else(|_| panic!("{what} did not finish in time"))
}

type Line = BTreeMap<&'static str, String>;

/// Every event of this process logged with `code = "peer_daemons_held_back"`, by field.
#[derive(Clone, Default)]
struct HoldBackLog(Arc<Mutex<Vec<Line>>>);

struct Fields(Line);

impl tracing::field::Visit for Fields {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.insert(field.name(), value.to_owned());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name(), format!("{value:?}"));
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for HoldBackLog {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut fields = Fields(Line::new());
        event.record(&mut fields);
        if fields.0.get("code").map(String::as_str) == Some("peer_daemons_held_back") {
            self.0.lock().push(fields.0);
        }
    }
}

impl HoldBackLog {
    /// Global, because daemons log from their own threads; call it before opening one.
    fn install() -> &'static Self {
        static LOG: OnceLock<HoldBackLog> = OnceLock::new();
        LOG.get_or_init(|| {
            let log = Self::default();
            let subscriber = tracing_subscriber::registry().with(log.clone());
            tracing::subscriber::set_global_default(subscriber).expect("the only subscriber");
            log
        })
    }

    fn having(&self, field: &str, value: &str) -> Vec<Line> {
        let lines = self.0.lock();
        let matching = lines
            .iter()
            .filter(|line| line.get(field).map(String::as_str) == Some(value));
        matching.cloned().collect()
    }

    /// The transport of each refused session with the peer `env`.
    fn refused(&self, env: &str) -> Vec<String> {
        let lines = self.having("env", env);
        lines.iter().map(|line| line["transport"].clone()).collect()
    }
}

/// Follows the wall clock at open, which the pairing client checks offers against.
fn config(dir: &TestDir, mode: PeerDaemons) -> DaemonConfig {
    let now = chrono::Utc::now();
    DaemonConfig::new(dir.path())
        .with_clock(Arc::new(ManualClock::new(now)))
        .with_mesh_clock(Arc::new(FakeBootClock::new(now.timestamp_millis())))
        .with_account_providers(akort_daemon_harness::test_support::account_port())
        .with_peer_daemons(mode)
}

/// Serves `daemon` on a pinned TLS listener for the rest of the test.
async fn serve_tls(daemon: &Arc<AkortDaemon>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(mesh_rpc::serve::serve_tls_listener_with_shutdown(
        daemon.clone(),
        listener,
        std::future::pending(),
    ));
    addr
}

/// A daemon named `env`, served over pinned TLS.
struct Node {
    env: String,
    daemon: Arc<AkortDaemon>,
    addr: SocketAddr,
    _dir: TestDir,
}

impl Node {
    async fn open(env: String, mode: PeerDaemons) -> Self {
        let dir = TestDir::new(&env);
        let daemon = AkortDaemon::open(config(&dir, mode).with_environment(&*env, &*env))
            .expect("open daemon");
        let addr = serve_tls(&daemon).await;
        Self {
            env,
            daemon,
            addr,
            _dir: dir,
        }
    }

    fn keys(&self) -> Arc<HostKeys> {
        self.daemon.mesh().host_keys().expect("host keys")
    }

    /// Pins `peer` and adds a direct route to it.
    async fn link(&self, peer: &Node) {
        let keys = peer.keys();
        let pin = PeerPin {
            env_id: peer.env.clone(),
            ed25519_pub: keys.ed25519.verifying_key().to_bytes(),
            noise_x25519_pub: keys.noise.public,
            sealing_x25519_pub: keys.sealing_pub(),
            revoked: false,
        };
        let (address, spki) = (peer.addr.to_string(), keys.tls_leaf.spki_sha256);
        self.daemon
            .host(move |tx| {
                pin_peer(tx, &pin, 0)?;
                let route = v1::ConnectionRoute {
                    r#ref: Some(tx.make_ref("routes", &format!("lan-{}", pin.env_id), 1)),
                    environment_id: pin.env_id.clone(),
                    kind: Some(v1::ConnectionRouteKind::Lan as i32),
                    address,
                    preferred: true,
                    tls_spki_sha256: Some(hex::encode(spki)),
                    ..Default::default()
                };
                tx.put(route);
                Ok(())
            })
            .await
            .expect("host")
            .expect("link");
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

#[tokio::test]
async fn boot_warns_once_with_the_number_of_linked_computers() {
    let log = HoldBackLog::install();
    let dir = TestDir::new("hold-back-boot");
    let reopen = |mode| AkortDaemon::open(config(&dir, mode)).expect("open daemon");
    let daemon = reopen(PeerDaemons::HeldBack);
    daemon
        .host(|tx| {
            for seed in 1..=4u8 {
                let pin = PeerPin {
                    env_id: format!("env-boot-{seed}"),
                    ed25519_pub: [seed; 32],
                    noise_x25519_pub: [seed + 10; 32],
                    sealing_x25519_pub: [seed + 20; 32],
                    revoked: seed == 4,
                };
                pin_peer(tx, &pin, 0)?;
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("pins");
    common::shutdown(daemon);
    assert_eq!(
        log.having("pins", "3").len(),
        0,
        "no pins at the first boot"
    );

    common::shutdown(reopen(PeerDaemons::Enabled));
    assert_eq!(log.having("pins", "3").len(), 0, "peers can connect");

    common::shutdown(reopen(PeerDaemons::HeldBack));
    let warned = log.having("pins", "3");
    assert_eq!(warned.len(), 1, "one warning, without the revoked pin");
    assert_eq!(warned[0]["error"], PEER_DAEMONS_HELD_BACK);
}
