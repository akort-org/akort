//! S1 no-downgrade dialer (T4): follows the operator's route order only, never falls back across kinds.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use akort_mesh::noise;
use akort_mesh::tls::{self, SpkiPolicy};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use super::host_keys::TLS_SERVER_NAME;
use super::transport::{ALPN_MESH, HANDSHAKE_TIMEOUT, MeshIo, admit};
use super::{ChannelBinding, ConnCtx, Locality, MeshHost, MeshPeer, Transport};
use crate::error::DaemonError;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteKind {
    Direct,
    Tunnel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub kind: RouteKind,
    pub address: String,
}

/// A pinned peer: routes in operator order, its IK static, and the SPKI policy its TLS leaf must satisfy.
/// The local static comes from `mesh.host_keys()`; the session closes once the peer's pin stops being live.
#[derive(Clone)]
pub struct DialTarget {
    pub env_id: String,
    pub routes: Vec<Route>,
    pub mesh: MeshHost,
    pub remote_static: [u8; 32],
    pub spki: Arc<dyn SpkiPolicy>,
}

impl std::fmt::Debug for DialTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DialTarget")
            .field("env_id", &self.env_id)
            .field("routes", &self.routes)
            .field("remote_static", &hex::encode(self.remote_static))
            .finish_non_exhaustive()
    }
}

pub struct DialedPeer {
    pub ctx: ConnCtx,
    pub channel: tonic::transport::Channel,
}

/// Tries routes of the first route's kind in order; a later route of another kind is never used.
pub async fn dial(target: &DialTarget) -> Result<DialedPeer, DaemonError> {
    let kind = target
        .routes
        .first()
        .ok_or_else(|| DaemonError::Invalid(format!("no route to {}", target.env_id)))?
        .kind;
    let mut failure = None;
    for route in target.routes.iter().take_while(|route| route.kind == kind) {
        match dial_route(target, route).await {
            Ok(peer) => return Ok(peer),
            Err(error) => {
                tracing::info!(env = %target.env_id, address = %route.address, %error, "mesh route failed");
                // A pin mismatch on any route is the actionable failure (re-pair/bootstrap); later errors must not mask it.
                if !matches!(failure, Some(DaemonError::SpkiPinMismatch)) {
                    failure = Some(error);
                }
            }
        }
    }
    Err(failure.unwrap_or_else(|| DaemonError::Invalid("no route".into())))
}

async fn dial_route(target: &DialTarget, route: &Route) -> Result<DialedPeer, DaemonError> {
    match route.kind {
        RouteKind::Direct => {
            let address = direct_address(&route.address)?;
            let io = connect_direct(target, address).await?;
            let ctx = io.ctx().clone();
            Ok(DialedPeer {
                ctx,
                channel: channel(io).await?,
            })
        }
        RouteKind::Tunnel => Err(DaemonError::Unsupported(
            "tunnel routes are dialed by coord_tunnel".into(),
        )),
    }
}

/// `host:port` or `https://host:port`; any other scheme (notably `http://`) is a plaintext downgrade.
fn direct_address(raw: &str) -> Result<&str, DaemonError> {
    let address = match raw.split_once("://") {
        None => raw,
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => rest,
        Some((scheme, _)) => {
            return Err(DaemonError::Invalid(format!(
                "refusing {scheme}:// mesh route: direct routes are pinned TLS only"
            )));
        }
    };
    let address = address.trim_end_matches('/');
    if address.is_empty() || address.contains('/') {
        return Err(DaemonError::Invalid(format!(
            "malformed mesh route {raw:?}"
        )));
    }
    Ok(address)
}

async fn connect_direct(target: &DialTarget, address: &str) -> Result<MeshIo, DaemonError> {
    let local = target
        .mesh
        .host_keys()
        .ok_or_else(|| DaemonError::Invalid("dialing needs installed host keys".into()))?;
    let config = tls::pinned_client_config(target.spki.clone(), &[ALPN_MESH])
        .map_err(|error| DaemonError::Invalid(format!("tls client config: {error}")))?;
    let name = rustls::pki_types::ServerName::try_from(TLS_SERVER_NAME)
        .map_err(|error| DaemonError::Invalid(error.to_string()))?;
    let tcp = connect_tcp(address, CONNECT_TIMEOUT).await?;
    let handshake = async {
        let tls = TlsConnector::from(config)
            .connect(name, tcp)
            .await
            .map_err(tls_error)?;
        if tls.get_ref().1.alpn_protocol() != Some(ALPN_MESH) {
            return Err(DaemonError::MeshHandshake(
                "peer did not select akort-mesh/1".into(),
            ));
        }
        let (stream, session) = noise::initiate(tls, &local.noise, &target.remote_static)
            .await
            .map_err(|error| DaemonError::MeshHandshake(error.to_string()))?;
        let ctx = ConnCtx {
            locality: Locality::Remote,
            transport: Transport::MeshNoise,
            binding: ChannelBinding::Noise(session.handshake_hash.0),
            mesh_peer: Some(MeshPeer {
                env_id: target.env_id.clone(),
                noise_static: session.remote_static,
            }),
            device_static: None,
        };
        let admission = admit(&target.mesh, ctx)?;
        Ok(MeshIo::admitted(stream, &target.mesh, admission))
    };
    tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake)
        .await
        .map_err(|_| DaemonError::MeshHandshake("handshake timed out".into()))?
}

/// TCP connect is the only dial stage that yields [`DaemonError::Io`], timeouts included,
/// so [`is_unreachable`] can classify by type.
async fn connect_tcp(address: &str, timeout: Duration) -> Result<TcpStream, DaemonError> {
    match tokio::time::timeout(timeout, akort_mesh::tcp::connect(address)).await {
        Ok(connected) => Ok(connected?),
        Err(_) => Err(DaemonError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("connect to {address} timed out"),
        ))),
    }
}

/// True when a [`dial`] failure means no TCP connection reached the peer (refused, network
/// error, connect timeout), so another path such as the relay may help. A peer that answered
/// but failed TLS pinning, IK, admission or revocation is never unreachable.
pub fn is_unreachable(error: &DaemonError) -> bool {
    matches!(error, DaemonError::Io(_))
}

fn tls_error(error: io::Error) -> DaemonError {
    match error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
    {
        Some(rustls::Error::InvalidCertificate(_)) => DaemonError::SpkiPinMismatch,
        _ => DaemonError::MeshHandshake(format!("tls: {error}")),
    }
}

/// An h2 channel over exactly this connection; it never redials, so a drop cannot reconnect another way.
async fn channel(io: MeshIo) -> Result<tonic::transport::Channel, DaemonError> {
    let slot = Arc::new(Mutex::new(Some(io)));
    let channel = super::transport::mesh_endpoint()
        .connect_with_connector(tower::service_fn(move |_| {
            let io = slot.lock().take();
            async move {
                io.map(TokioIo::new).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotConnected, "mesh channel does not redial")
                })
            }
        }))
        .await?;
    Ok(channel)
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    use super::*;
    use crate::mesh::host_keys::HostKeys;
    use crate::mesh::transport::test_support::{FixedSpki, pin};
    use crate::mesh::transport::{accept_connection, acceptor};
    use crate::mesh::{MeshEffect, clock};

    fn runtime_with_keys() -> MeshHost {
        let runtime = MeshHost::new(Arc::new(clock::FakeBootClock::new(0)));
        let keys = HostKeys::generate().expect("keys");
        runtime.install_host_keys(Arc::new(keys)).expect("install");
        runtime
    }

    fn noise_pub(runtime: &MeshHost) -> [u8; 32] {
        runtime.host_keys().expect("keys").noise.public
    }

    #[tokio::test]
    async fn dialed_and_accepted_mesh_sockets_have_nodelay() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("addr").to_string();
        let dialed = connect_tcp(&address, CONNECT_TIMEOUT).await.expect("dial");
        assert!(dialed.nodelay().expect("nodelay"));

        let (accepted, _) = listener.accept().await.expect("accept");
        let accepted = accepted.into_std().expect("std");
        let same_socket = accepted.try_clone().expect("clone");
        assert!(!same_socket.nodelay().expect("nodelay"));
        drop(dialed);
        let runtime = runtime_with_keys();
        let keys = runtime.host_keys().expect("keys");
        let refused = accept_connection(
            TcpStream::from_std(accepted).expect("tokio"),
            &acceptor(&keys).expect("acceptor"),
            &keys,
            &runtime,
        )
        .await;
        assert!(refused.is_err(), "the client hung up before TLS");
        assert!(same_socket.nodelay().expect("nodelay"));
    }

    struct Peer {
        runtime: MeshHost,
        addr: SocketAddr,
        accepted: mpsc::Receiver<Result<ConnCtx, String>>,
        closed: mpsc::Receiver<()>,
    }

    async fn peer() -> Peer {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let runtime = runtime_with_keys();
        let (tx, accepted) = mpsc::channel(8);
        let (closed_tx, closed) = mpsc::channel(8);
        let srv_runtime = runtime.clone();
        tokio::spawn(async move {
            let keys = srv_runtime.host_keys().expect("keys");
            let acceptor = acceptor(&keys).expect("acceptor");
            while let Ok((tcp, _)) = listener.accept().await {
                match accept_connection(tcp, &acceptor, &keys, &srv_runtime).await {
                    Ok(io) => {
                        let _ = tx.send(Ok(io.ctx().clone())).await;
                        let closed_tx = closed_tx.clone();
                        tokio::spawn(async move {
                            serve_h2(io).await;
                            let _ = closed_tx.send(()).await;
                        });
                    }
                    Err(error) => {
                        let _ = tx.send(Err(error.to_string())).await;
                    }
                }
            }
        });
        Peer {
            runtime,
            addr,
            accepted,
            closed,
        }
    }

    async fn serve_h2(io: MeshIo) {
        let service = hyper::service::service_fn(|_req| async {
            Ok::<_, std::convert::Infallible>(http::Response::new(http_body_util::Empty::<
                bytes::Bytes,
            >::new()))
        });
        let _ = hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
            .serve_connection(TokioIo::new(io), service)
            .await;
    }

    /// Pins both directions: the peer knows us as `env-a`, we know it as `env-b`.
    fn linked(peer: &Peer, routes: Vec<Route>) -> DialTarget {
        let local = runtime_with_keys();
        pin(&peer.runtime, "env-a", noise_pub(&local));
        pin(&local, "env-b", noise_pub(&peer.runtime));
        let keys = peer.runtime.host_keys().expect("keys");
        DialTarget {
            env_id: "env-b".into(),
            routes,
            mesh: local,
            remote_static: keys.noise.public,
            spki: Arc::new(FixedSpki(keys.tls_leaf.spki_sha256)),
        }
    }

    fn direct(address: String) -> Route {
        Route {
            kind: RouteKind::Direct,
            address,
        }
    }

    async fn closes(closed: &mut mpsc::Receiver<()>) {
        tokio::time::timeout(Duration::from_secs(5), closed.recv())
            .await
            .expect("revoke closes the live session")
            .expect("closed signal");
    }

    #[tokio::test]
    async fn dials_pinned_tls_then_ik_and_both_sides_share_the_noise_binding() {
        let mut peer = peer().await;
        let target = linked(&peer, vec![direct(format!("https://{}", peer.addr))]);
        let dialed = dial(&target).await.expect("dial");
        let server = peer
            .accepted
            .recv()
            .await
            .expect("accepted")
            .expect("admitted");
        assert_eq!(dialed.ctx.transport, Transport::MeshNoise);
        assert_eq!(dialed.ctx.binding, server.binding);
        assert_eq!(
            dialed.ctx.mesh_peer.as_ref().map(|p| p.noise_static),
            Some(target.remote_static)
        );
        assert_eq!(server.mesh_peer.map(|p| p.env_id), Some("env-a".to_owned()));
    }

    #[tokio::test]
    async fn revoking_the_dialed_peer_closes_the_live_session() {
        let mut peer = peer().await;
        let target = linked(&peer, vec![direct(peer.addr.to_string())]);
        let dialed = dial(&target).await.expect("dial");
        peer.accepted
            .recv()
            .await
            .expect("accepted")
            .expect("admitted");
        target
            .mesh
            .apply_for_test(MeshEffect::PeerRevoked("env-b".into()));
        closes(&mut peer.closed).await;
        drop(dialed);
    }

    #[tokio::test]
    async fn revoking_the_accepted_peer_closes_the_live_session() {
        let mut peer = peer().await;
        let target = linked(&peer, vec![direct(peer.addr.to_string())]);
        let dialed = dial(&target).await.expect("dial");
        peer.accepted
            .recv()
            .await
            .expect("accepted")
            .expect("admitted");
        peer.runtime
            .apply_for_test(MeshEffect::PeerRevoked("env-a".into()));
        closes(&mut peer.closed).await;
        drop(dialed);
    }

    #[tokio::test]
    async fn an_unpinned_spki_fails_closed_with_pin_mismatch() {
        let peer = peer().await;
        let mut target = linked(&peer, vec![direct(peer.addr.to_string())]);
        target.spki = Arc::new(FixedSpki([0; 32]));
        assert!(matches!(
            dial(&target).await,
            Err(DaemonError::SpkiPinMismatch)
        ));
    }

    #[tokio::test]
    async fn a_pin_mismatch_on_the_preferred_route_is_not_masked_by_an_offline_backup() {
        let pinned = peer().await;
        let impostor = peer().await;
        let offline = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind")
            .local_addr()
            .expect("addr");
        let target = linked(
            &pinned,
            vec![
                direct(impostor.addr.to_string()),
                direct(offline.to_string()),
            ],
        );
        assert!(matches!(
            dial(&target).await,
            Err(DaemonError::SpkiPinMismatch)
        ));
    }

    #[tokio::test]
    async fn a_wrong_or_locally_unpinned_remote_static_never_yields_a_session() {
        let peer = peer().await;
        let mut target = linked(&peer, vec![direct(peer.addr.to_string())]);
        target.remote_static = HostKeys::generate().expect("other").noise.public;
        assert!(matches!(
            dial(&target).await,
            Err(DaemonError::MeshHandshake(_))
        ));

        let mut target = linked(&peer, vec![direct(peer.addr.to_string())]);
        target.env_id = "env-unknown".into();
        assert!(
            matches!(dial(&target).await, Err(DaemonError::MeshHandshake(_))),
            "a peer we have not pinned is refused after IK"
        );
    }

    #[tokio::test]
    async fn refused_and_timed_out_connects_are_unreachable() {
        let peer = peer().await;
        let offline = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind")
            .local_addr()
            .expect("addr");
        let refused = linked(&peer, vec![direct(offline.to_string())]);
        let error = dial(&refused).await.err().expect("refused");
        assert!(is_unreachable(&error), "refused: {error}");

        // A non-routable address with a 1 ms budget: a timeout or an immediate network error, both unreachable.
        let error = connect_tcp("10.255.255.1:9", Duration::from_millis(1))
            .await
            .expect_err("no connection");
        assert!(is_unreachable(&error), "timeout: {error}");
        assert!(matches!(&error, DaemonError::Io(e) if matches!(
            e.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable
        )));
    }

    #[tokio::test]
    async fn pin_ik_admission_and_revocation_failures_are_not_unreachable() {
        let peer = peer().await;
        let mut spki = linked(&peer, vec![direct(peer.addr.to_string())]);
        spki.spki = Arc::new(FixedSpki([0; 32]));
        let mut wrong_static = linked(&peer, vec![direct(peer.addr.to_string())]);
        wrong_static.remote_static = HostKeys::generate().expect("other").noise.public;
        let mut unpinned = linked(&peer, vec![direct(peer.addr.to_string())]);
        unpinned.env_id = "env-unknown".into();
        let revoked = linked(&peer, vec![direct(peer.addr.to_string())]);
        revoked
            .mesh
            .apply_for_test(MeshEffect::PeerRevoked("env-b".into()));
        for (case, target) in [
            ("spki mismatch", spki),
            ("wrong IK static", wrong_static),
            ("unpinned (admission)", unpinned),
            ("revoked locally", revoked),
        ] {
            let error = dial(&target).await.err().expect(case);
            assert!(!is_unreachable(&error), "{case}: {error}");
        }
    }

    #[tokio::test]
    async fn plaintext_and_cross_kind_fallback_are_refused() {
        let peer = peer().await;
        for raw in [
            "http://203.0.113.7:443",
            "ws://203.0.113.7",
            "h2c://x:1",
            "https://x:1/path",
        ] {
            assert!(
                matches!(direct_address(raw), Err(DaemonError::Invalid(_))),
                "{raw}"
            );
        }
        assert_eq!(
            direct_address("https://203.0.113.7:443/").expect("https"),
            "203.0.113.7:443"
        );

        let plaintext_first = linked(
            &peer,
            vec![
                direct(format!("http://{}", peer.addr)),
                direct(peer.addr.to_string()),
            ],
        );
        assert!(
            dial(&plaintext_first).await.is_ok(),
            "same-kind order continues past a refused route"
        );

        let tunnel_first = linked(
            &peer,
            vec![
                Route {
                    kind: RouteKind::Tunnel,
                    address: "wss://coord.invalid".into(),
                },
                direct(peer.addr.to_string()),
            ],
        );
        assert!(
            matches!(dial(&tunnel_first).await, Err(DaemonError::Unsupported(_))),
            "a failed tunnel route never falls back to direct"
        );
        let empty = linked(&peer, vec![]);
        assert!(dial(&empty).await.is_err());
    }
}
