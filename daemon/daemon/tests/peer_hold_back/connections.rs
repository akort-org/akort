//! Sessions between daemons: direct TLS and relay, inbound and dialed.

use akort_daemon_kernel::mesh::{DeviceGrant, Scope, ScopeSet, insert_device_key};
use akort_daemon_mesh::coord_tunnel::dial_peer_via_relay;
use akort_daemon_mesh::host_keys::TLS_SERVER_NAME;
use akort_daemon_mesh::peer_router::peer_session;
use akort_daemon_runtime::mesh_rpc::coord_test_support::relay_pair;
use akort_mesh::{noise, tls};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use super::*;

const MODES: [(PeerDaemons, bool); 2] =
    [(PeerDaemons::Enabled, true), (PeerDaemons::HeldBack, false)];

/// The Noise handshake authenticates the daemon, so any TLS leaf will do.
#[derive(Debug)]
struct AnyLeaf;

impl tls::SpkiPolicy for AnyLeaf {
    fn accepts(&self, _spki_sha256: &[u8; 32], _now_ms: u64) -> bool {
        true
    }
}

/// Whether `to` answers the first Noise message of `from` with the second.
async fn gets_second_message(from: &Node, to: &Node) -> bool {
    let config =
        tls::pinned_client_config(Arc::new(AnyLeaf), &[tls::ALPN_MESH]).expect("client config");
    let name = rustls::pki_types::ServerName::try_from(TLS_SERVER_NAME).expect("name");
    let tcp = TcpStream::connect(to.addr).await.expect("connect");
    let stream = TlsConnector::from(config)
        .connect(name, tcp)
        .await
        .expect("TLS comes before the peer is known");
    noise::initiate(stream, &from.keys().noise, &to.keys().noise.public)
        .await
        .is_ok()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pinned_peer_connects_over_tls_only_where_peers_are_enabled() {
    let log = HoldBackLog::install();
    for (mode, admitted) in MODES {
        let caller = Node::open(format!("env-tls-in-{admitted}"), PeerDaemons::Enabled).await;
        let host = Node::open(format!("env-tls-host-{admitted}"), mode).await;
        host.link(&caller).await;
        caller.link(&host).await;

        let answered = within("handshake", gets_second_message(&caller, &host)).await;
        assert_eq!(answered, admitted, "{mode:?}: the second Noise message");
        let session = within("session", peer_session(&caller.daemon, &host.env)).await;
        assert_eq!(session.is_ok(), admitted, "{mode:?}: {:?}", session.err());
        let refused = log.refused(&caller.env);
        assert_eq!(refused.is_empty(), admitted, "{mode:?}: {refused:?}");
        assert!(refused.iter().all(|t| t == "MeshNoise"), "{refused:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_direct_dial_leaves_no_session_while_peers_are_held_back() {
    let log = HoldBackLog::install();
    for (mode, admitted) in MODES {
        let dialer = Node::open(format!("env-tls-dialer-{admitted}"), mode).await;
        let host = Node::open(format!("env-tls-out-{admitted}"), PeerDaemons::Enabled).await;
        host.link(&dialer).await;
        dialer.link(&host).await;

        match within("dial", peer_session(&dialer.daemon, &host.env)).await {
            Ok(_) => assert!(admitted, "{mode:?} opened a session"),
            Err(status) => {
                assert!(!admitted, "{mode:?}: {status}");
                assert!(
                    status.message().contains(PEER_DAEMONS_HELD_BACK),
                    "{status}"
                );
            }
        }
        let expected: &[&str] = if admitted { &[] } else { &["MeshNoise"] };
        assert_eq!(log.refused(&host.env), expected, "{mode:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_relay_carries_no_peer_session_in_or_out_while_peers_are_held_back() {
    let log = HoldBackLog::install();
    let peer = Node::open("env-relay-peer".into(), PeerDaemons::Enabled).await;
    let host = Node::open("env-relay-host".into(), PeerDaemons::HeldBack).await;
    host.link(&peer).await;
    peer.link(&host).await;
    let _relay = relay_pair(&peer.daemon, &host.daemon).await.expect("relay");

    let inbound = within("inbound", dial_peer_via_relay(&peer.daemon, &host.env)).await;
    assert!(inbound.is_err(), "the held-back host served a peer");
    assert_eq!(log.refused(&peer.env), ["CoordNoise"]);

    let outbound = within("outbound", dial_peer_via_relay(&host.daemon, &peer.env)).await;
    let refused = outbound.expect_err("the held-back host dialed a peer");
    assert_eq!(refused.message(), PEER_DAEMONS_HELD_BACK, "{refused}");
    assert_eq!(log.refused(&peer.env), ["CoordNoise", "CoordNoise"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_key_pinned_as_a_peer_and_granted_to_a_phone_is_refused_in_both_modes() {
    let log = HoldBackLog::install();
    for (mode, admitted) in MODES {
        let peer = Node::open(format!("env-both-{admitted}"), PeerDaemons::Enabled).await;
        let host = Node::open(format!("env-both-host-{admitted}"), mode).await;
        host.link(&peer).await;
        peer.link(&host).await;
        let _relay = relay_pair(&peer.daemon, &host.daemon).await.expect("relay");
        if admitted {
            let alone = within("peer alone", dial_peer_via_relay(&peer.daemon, &host.env)).await;
            assert!(alone.is_ok(), "{:?}", alone.err());
        }

        let shared = peer.keys().noise.public;
        let grant = DeviceGrant {
            device_id: "phone".into(),
            principal_id: "owner".into(),
            ed25519_pub: [1; 32],
            x25519_pub: shared,
            scopes: ScopeSet::of(&Scope::ALL),
            revoked: false,
        };
        host.daemon
            .host(move |tx| insert_device_key(tx, &grant, b"cert", 0))
            .await
            .expect("host")
            .expect("grant");
        let mesh = host.daemon.mesh();
        assert!(mesh.peer_by_static(&shared).is_some(), "{mode:?}");
        assert!(mesh.device_by_static(&shared).is_some(), "{mode:?}");

        let both = within("both", dial_peer_via_relay(&peer.daemon, &host.env)).await;
        assert!(both.is_err(), "{mode:?} admitted an ambiguous key");
        let by_hold_back = log.refused(&peer.env);
        assert!(by_hold_back.is_empty(), "refused as ambiguous: {mode:?}");
    }
}
