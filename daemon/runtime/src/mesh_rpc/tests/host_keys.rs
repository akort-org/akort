//! Leaf rotation against the daemon's own listener.

use std::path::Path;
use std::sync::Arc;

use akort_mesh::tls::{self, SpkiPolicy};
use bytes::Bytes;
use chrono::DateTime;
use http_body_util::Empty;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;

use super::{DaemonHost, OnDaemon};
use crate::clock::ManualClock;
use crate::mesh::host_keys::test_support::*;
use crate::mesh::host_keys::{
    HostKeys, LeafPhase, TLS_SERVER_NAME, advance_leaf_rotation, rotate_leaf,
};
use crate::mesh_rpc::serve::serve_tls_listener_with_shutdown;

fn open(dir: &Path, clock: &Arc<ManualClock>) -> OnDaemon<Host> {
    let host = DaemonHost::new();
    let opened = Host::open_on(&host.host, dir, clock);
    host.attach(opened)
}

/// Connects over pinned TLS and returns the stream and the SPKI the listener presented.
async fn connect(
    addr: std::net::SocketAddr,
    policy: Arc<tls::RotationPolicy>,
) -> Result<(tokio_rustls::client::TlsStream<TcpStream>, [u8; 32]), std::io::Error> {
    let config = tls::pinned_client_config(policy, &[tls::ALPN_H2]).expect("config");
    let name = rustls::pki_types::ServerName::try_from(TLS_SERVER_NAME).expect("name");
    let tcp = TcpStream::connect(addr).await?;
    let stream = TlsConnector::from(config).connect(name, tcp).await?;
    let cert = stream.get_ref().1.peer_certificates().expect("cert")[0].clone();
    let spki = tls::spki_sha256(&cert).expect("spki");
    Ok((stream, spki))
}

async fn call(sender: &mut hyper::client::conn::http2::SendRequest<Empty<Bytes>>) -> bool {
    let request = http::Request::post("http://akortd/akort.v1.Nope/Nope")
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .body(Empty::new())
        .expect("request");
    sender.send_request(request).await.is_ok()
}

#[tokio::test]
async fn leaf_rotation_announce_switch_finalize_against_a_live_listener() {
    let dir = tempdir("rotate");
    let t0 = real_now_ms() - 3 * HOUR;
    let (nnb, fin) = (t0 + HOUR, t0 + 4 * HOUR);
    let clock = Arc::new(ManualClock::new(
        DateTime::from_timestamp_millis(t0 as i64).expect("t0"),
    ));
    let host = open(&dir, &clock);
    let a = host.keys().tls_leaf.spki_sha256;
    let genesis = host.record().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(serve_tls_listener_with_shutdown(
        host.daemon.clone(),
        listener,
        std::future::pending(),
    ));

    let stale = host.policy();
    install(&stale, &genesis);
    let (early, served) = connect(addr, stale.clone()).await.expect("pre-rotation");
    assert_eq!(served, a);
    let (mut early, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(early))
            .await
            .expect("h2");
    tokio::spawn(conn);
    assert!(call(&mut early).await);

    let phase = rotate_leaf(&host.daemon, nnb, fin).await.expect("announce");
    let LeafPhase::Announced { next_spki: b, .. } = phase else {
        panic!("announced: {phase:?}");
    };
    let announce = host.record().await;
    assert_eq!(announce.rotation_seq, genesis.rotation_seq + 1);
    assert_eq!(announce.current_spki, a.to_vec());
    assert_eq!(announce.next_spki.as_deref(), Some(b.as_slice()));
    assert_eq!(announce.current_not_after_ms, fin);
    assert_eq!(connect(addr, stale.clone()).await.expect("still A").1, a);
    let pinned = host.policy();
    install(&pinned, &announce);
    assert!(
        pinned.accepts(&b, real_now_ms()),
        "next accepted once announced"
    );

    host.at(nnb);
    assert!(matches!(
        advance_leaf_rotation(&host.daemon).await.expect("switch"),
        LeafPhase::Switched { .. }
    ));
    assert_eq!(host.record().await, announce, "Switch writes no record");
    assert_eq!(
        connect(addr, pinned.clone()).await.expect("B via next").1,
        b
    );
    assert!(
        connect(addr, stale.clone()).await.is_err(),
        "a pre-announce pin rejects B"
    );
    assert!(call(&mut early).await, "a pre-Switch connection survives");

    host.at(fin);
    assert_eq!(
        advance_leaf_rotation(&host.daemon).await.expect("finalize"),
        LeafPhase::Stable
    );
    let finalized = host.record().await;
    assert_eq!(finalized.rotation_seq, genesis.rotation_seq + 2);
    assert_eq!(finalized.current_spki, b.to_vec());
    assert_eq!(finalized.next_spki, None);
    assert_eq!(
        HostKeys::load_or_create(&dir).expect("file").leaf_phase(),
        LeafPhase::Stable
    );
    assert!(call(&mut early).await, "and survives Finalize");

    assert!(
        !pinned.accepts(&a, fin),
        "missed Finalize: A retires at current_not_after"
    );
    assert!(
        !pinned.accepts(&b, fin),
        "missed Finalize: must fetch seq+2"
    );
    install(&pinned, &finalized);
    assert!(pinned.accepts(&b, fin));
    assert_eq!(connect(addr, pinned).await.expect("final").1, b);
    host.daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
