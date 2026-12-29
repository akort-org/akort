//! The daemon's authentication behind the mesh listener.

use std::sync::Arc;

use akort_mesh::tls;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;

use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::mesh::transport::ALPN_H2;
use crate::mesh::transport::test_support::FixedSpki;
use crate::mesh_rpc::serve::serve_tls_listener_with_shutdown;

/// Over a real TLS h2 connection the owner token is judged remote: no `InProcess` fallback.
#[tokio::test]
async fn an_owner_token_over_tls_h2_is_refused_like_a_remote_owner() {
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use prost::Message;

    let dir = std::env::temp_dir().join(format!(
        "akort-tls-owner-{}",
        &uuid::Uuid::now_v7().simple().to_string()[..12]
    ));
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open");
    let keys = daemon.mesh().host_keys().expect("host keys");
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(serve_tls_listener_with_shutdown(
        daemon.clone(),
        listener,
        std::future::pending(),
    ));
    let policy = Arc::new(FixedSpki(keys.tls_leaf.spki_sha256));
    let config = tls::pinned_client_config(policy, &[ALPN_H2]).expect("client config");
    let name = rustls::pki_types::ServerName::try_from("akortd").expect("name");
    let tcp = TcpStream::connect(addr).await.expect("tcp");
    let stream = TlsConnector::from(config)
        .connect(name, tcp)
        .await
        .expect("tls");
    let (mut sender, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .expect("h2");
    tokio::spawn(conn);

    let message = crate::v1::ListMissionsRequest::default().encode_to_vec();
    let mut frame = vec![0u8];
    frame.extend_from_slice(&(message.len() as u32).to_be_bytes());
    frame.extend_from_slice(&message);
    let request = http::Request::post("http://akortd/akort.v1.MissionService/ListMissions")
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .header(
            crate::server::CREDENTIAL_HEADER,
            daemon.owner_session_token(),
        )
        .body(Full::new(Bytes::from(frame)))
        .expect("request");
    let response = sender.send_request(request).await.expect("response");
    let header_status = response.headers().get("grpc-status").cloned();
    let trailers = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .trailers()
        .cloned();
    let status = header_status
        .or_else(|| trailers.and_then(|t| t.get("grpc-status").cloned()))
        .expect("grpc-status");
    let code = tonic::Code::from_bytes(status.as_bytes());
    assert_eq!(
        code,
        tonic::Code::Unauthenticated,
        "a delegated read must not accept the owner token over TLS"
    );
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
