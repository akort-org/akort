//! The phone lifecycle over the relay, against the spawned `coordination-server` behind a TLS front.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use akort_client::{GrpcTransport, connect_with_auth};
use akort_daemon_mesh::coord_tunnel::{CoordConfig, CoordTunnel, WakePrivacy};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use super::phones::{CODES, Host};
use super::*;

/// Built from its current sources unless `AKORT_COORD_SERVER_BIN` names a binary.
fn relay_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("AKORT_COORD_SERVER_BIN") {
        return path.into();
    }
    let relay = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../apps/coordination-server");
    let status = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
        .args(["build", "--quiet", "--manifest-path"])
        .arg(relay.join("Cargo.toml"))
        .status()
        .expect("spawn cargo build for coordination-server");
    assert!(status.success(), "coordination-server build failed");
    relay.join("target/debug/coordination-server")
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// One relay process and the lines it logs.
struct Relay {
    _child: KillOnDrop,
    lines: mpsc::UnboundedReceiver<String>,
}

impl Relay {
    fn spawn() -> Self {
        let mut child = KillOnDrop(
            Command::new(relay_binary())
                .env_clear()
                .env("COORD_BIND", "127.0.0.1:0")
                .env("COORD_PUSH_SINK", "memory")
                .env("RUST_LOG", "info,coordination_server=debug")
                .env("NO_COLOR", "1")
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn coordination-server"),
        );
        let stdout = child.0.stdout.take().expect("relay stdout");
        let (tx, lines) = mpsc::unbounded_channel();
        // Drains stdout for the life of the process, so the relay never blocks on a full pipe.
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        Self {
            _child: child,
            lines,
        }
    }

    /// What follows `marker` in the next line that has it.
    async fn after(&mut self, marker: &str) -> String {
        let found = async {
            while let Some(line) = self.lines.recv().await {
                if let Some((_, rest)) = line.split_once(marker) {
                    return rest.to_owned();
                }
            }
            panic!("the relay exited before it logged {marker:?}")
        };
        within(marker, found).await
    }

    async fn address(&mut self) -> SocketAddr {
        let rest = self.after("listening on: ").await;
        let address: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | ':'))
            .collect();
        address.parse().expect("relay address")
    }
}

/// Terminates TLS in front of `relay`; the URL it answers on and a client config that trusts it.
async fn tls_front(relay: SocketAddr) -> (String, Arc<rustls::ClientConfig>) {
    let leaf = akort_mesh::tls::generate_leaf(&["localhost".to_owned()]).expect("leaf");
    let cert = CertificateDer::from(leaf.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf.key_der.to_vec()));
    let provider = akort_mesh::tls::crypto_provider();
    let server = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key)
        .expect("server config");
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).expect("root");
    let client = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut near) = acceptor.accept(tcp).await else {
                    return;
                };
                let Ok(mut far) = TcpStream::connect(relay).await else {
                    return;
                };
                let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
            });
        }
    });
    (format!("https://localhost:{port}"), Arc::new(client))
}

fn start_tunnel(host: &Host, url: &str, tls: Arc<rustls::ClientConfig>) -> CoordTunnel {
    let operator = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
    let config = CoordConfig {
        coordination_url: url.to_owned(),
        enabled: true,
        operator_pub: Some(operator.verifying_key().to_bytes()),
        wake_privacy: WakePrivacy::Generic,
        tls: Some(tls),
    };
    mesh_rpc::coord::start(&host.daemon, config)
        .expect("start the tunnel")
        .expect("the tunnel is enabled")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_phone_pairs_over_the_relay_by_qr_and_by_typed_code() {
    HoldBackLog::install();
    let mut relay = Relay::spawn();
    let (url, tls) = tls_front(relay.address().await).await;
    let host = Host::open();
    let _tunnel = start_tunnel(&host, &url, tls.clone());
    relay.after("tunnel node connected").await;
    for (code, device_id) in CODES {
        let input = host.offer(code, &url).await;
        let signer = Host::signer(device_id);
        let pairing = GrpcTransport::pair_via_coordination_with_tls(&input, &signer, tls.clone());
        let paired = within("pairing over the relay", pairing)
            .await
            .unwrap_or_else(|error| panic!("{code:?}: {error:?}"));
        let mode = paired.backend(signer).expect("relay backend");
        let phone = within("connect", connect_with_auth(mode, None))
            .await
            .expect("connect over the relay");
        host.uses_and_loses(phone.client.as_ref(), device_id).await;
    }
}
