//! Leaf rotation against the daemon's own listener, and its recovery by the daemon's own boot.

use std::path::Path;
use std::sync::Arc;

use akort_mesh::tls::{self, SpkiPolicy};
use bytes::Bytes;
use chrono::{DateTime, Utc};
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

impl OnDaemon<Host> {
    fn reopen(self) -> Self {
        self.reopen_by(Host::reopen)
    }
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

#[tokio::test]
async fn a_crash_after_each_rotation_phase_converges_on_reopen() {
    let dir = tempdir("rotate-crash");
    let t0 = real_now_ms();
    let (nnb, fin) = (t0 + HOUR, t0 + 2 * HOUR);
    let clock = Arc::new(ManualClock::new(
        DateTime::from_timestamp_millis(t0 as i64).expect("t0"),
    ));
    let host = open(&dir, &clock);
    let genesis = host.record().await;

    let b = host.announce_in_file_only(nnb, fin);
    let host = host.reopen();
    let record = host.record().await;
    assert_eq!(
        record.rotation_seq,
        genesis.rotation_seq + 1,
        "boot resumes Announce"
    );
    assert_eq!(record.next_spki.as_deref(), Some(b.as_slice()));

    host.at(nnb);
    host.switch_in_file_only(fin);
    let host = host.reopen();
    assert_eq!(host.keys().tls_leaf.spki_sha256, b, "reopen serves B");
    assert_eq!(host.record().await, record, "no record for Switch");

    host.at(fin);
    host.finalize_in_record_only().await;
    let finalized = host.record().await;
    assert_eq!(finalized.rotation_seq, genesis.rotation_seq + 2);
    let host = host.reopen();
    assert_eq!(
        host.record().await,
        finalized,
        "reopen does not re-finalize"
    );
    assert_eq!(
        advance_leaf_rotation(&host.daemon).await.expect("drop A"),
        LeafPhase::Stable
    );
    assert_eq!(host.record().await, finalized);
    assert_eq!(
        HostKeys::load_or_create(&dir).expect("file").leaf_phase(),
        LeafPhase::Stable
    );
    host.daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn first_boot_and_a_lost_record_tx_converge_on_reopen() {
    let dir = tempdir("rotation");
    let clock = Arc::new(ManualClock::new(Utc::now()));
    let first = HostKeys::load_or_create(&dir).expect("key file written, boot tx never ran");
    let host = open(&dir, &clock);
    let record = host.record().await;
    assert_eq!(
        record.rotation_seq, 1,
        "first boot publishes the initial record"
    );
    assert_eq!(record.current_spki, first.tls_leaf.spki_sha256.to_vec());
    let host = host.reopen();
    assert_eq!(
        host.record().await,
        record,
        "an unchanged leaf is not re-announced"
    );

    let replaced = replace_leaf_in_file_only(&dir, &first);
    let host = host.reopen();
    let converged = host.record().await;
    assert_eq!(converged.rotation_seq, 2, "strictly monotonic");
    assert_eq!(
        converged.current_spki,
        replaced.tls_leaf.spki_sha256.to_vec()
    );
    let policy = host.policy();
    install(&policy, &converged);
    assert!(policy.accepts(&replaced.tls_leaf.spki_sha256, real_now_ms()));
    assert!(!policy.accepts(&first.tls_leaf.spki_sha256, real_now_ms()));
    host.daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_restart_past_the_deadline_converges_forward_to_the_announced_leaf() {
    let dir = tempdir("rotate-late");
    let t0 = real_now_ms();
    let (nnb, fin) = (t0 + HOUR, t0 + 2 * HOUR);
    let clock = Arc::new(ManualClock::new(
        DateTime::from_timestamp_millis(t0 as i64).expect("t0"),
    ));
    let host = open(&dir, &clock);
    let a = host.keys().tls_leaf.spki_sha256;
    let LeafPhase::Announced { next_spki: b, .. } =
        rotate_leaf(&host.daemon, nnb, fin).await.expect("announce")
    else {
        panic!("announced");
    };
    let announce = host.record().await;
    host.at(fin + HOUR);
    let host = host.reopen();
    assert_eq!(
        host.keys().tls_leaf.spki_sha256,
        b,
        "boot serves B, not a renewed A"
    );
    assert_eq!(host.keys().leaf_phase(), LeafPhase::Stable);
    let finalized = host.record().await;
    assert_eq!(finalized.rotation_seq, announce.rotation_seq + 1);
    assert_eq!(finalized.current_spki, b.to_vec());
    assert_eq!(finalized.next_spki, None);
    assert_ne!(finalized.current_spki, a.to_vec());
    assert_eq!(
        HostKeys::load_or_create(&dir)
            .expect("file")
            .tls_leaf
            .spki_sha256,
        b
    );
    let host = host.reopen();
    assert_eq!(host.record().await, finalized, "convergence is idempotent");
    host.daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_restart_past_a_capped_signed_deadline_converges_forward() {
    let dir = tempdir("rotate-capped");
    let t0 = real_now_ms();
    let clock = Arc::new(ManualClock::new(
        DateTime::from_timestamp_millis(t0 as i64).expect("t0"),
    ));
    let host = open(&dir, &clock);
    let a = host.keys().tls_leaf.spki_sha256;
    let signed = host.record().await.current_not_after_ms;
    let (nnb, fin) = (signed - HOUR, signed + 2 * HOUR);
    let LeafPhase::Announced { next_spki: b, .. } =
        rotate_leaf(&host.daemon, nnb, fin).await.expect("announce")
    else {
        panic!("announced");
    };
    let announce = host.record().await;
    assert_eq!(
        announce.current_not_after_ms, signed,
        "signed deadline capped below the file's"
    );
    host.at(signed + HOUR);
    let host = host.reopen();
    assert_eq!(
        host.keys().tls_leaf.spki_sha256,
        b,
        "boot between the deadlines serves B, not a renewed A"
    );
    assert_eq!(host.keys().leaf_phase(), LeafPhase::Stable);
    let finalized = host.record().await;
    assert_eq!(finalized.rotation_seq, announce.rotation_seq + 1);
    assert_eq!(finalized.current_spki, b.to_vec());
    assert_ne!(finalized.current_spki, a.to_vec());
    host.daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
