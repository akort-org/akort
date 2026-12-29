//! `SyncEvents` through a real tonic server, so the S3 gate runs before `stream.rs` admission.

use akort_mesh::canon::{DestinationBinding, GatewayBinding, SYNC_EVENTS_METHOD};
use akort_proto::v1::{client_frame, server_frame};
use akort_rpc::v1::event_stream_service_client::EventStreamServiceClient;
use akort_rpc::v1::event_stream_service_server::EventStreamServiceServer;
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};

use super::*;
use crate::server::AkortService;

const NOISE: [u8; 32] = [4; 32];

fn direct(handshake: [u8; 32]) -> ConnCtx {
    ConnCtx {
        locality: Locality::Remote,
        transport: Transport::CoordNoise,
        binding: ChannelBinding::Noise(handshake),
        mesh_peer: None,
        device_static: Some(DEVICE_X25519),
    }
}

async fn serve(
    daemon: &Arc<AkortDaemon>,
    ctx: ConnCtx,
) -> EventStreamServiceClient<tonic::transport::Channel> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let service = EventStreamServiceServer::with_interceptor(
        AkortService::new(daemon.clone()),
        move |mut request: Request<()>| {
            request.extensions_mut().insert(ctx.clone());
            Ok(request)
        },
    );
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(service)
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    EventStreamServiceClient::connect(format!("http://{addr}"))
        .await
        .expect("connect")
}

fn subscribe() -> v1::SubscribeRequest {
    v1::SubscribeRequest {
        interest_id: "i".into(),
        generation: 1,
        target: Some(v1::Target {
            environment_id: "dest".into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn proved(binding: [u8; 32], nonce: u8, expires_at_ms: u64) -> v1::SubscribeRequest {
    let mut request = subscribe();
    let target = request.target.as_ref().unwrap();
    let sha256 = canon::subscribe_request_sha256(&canon::SubscribeRequestFields {
        interest_id: &request.interest_id,
        generation: request.generation,
        target: Some(canon::TargetFields {
            environment_id: &target.environment_id,
            project_id: None,
            mission_id: None,
            node_id: None,
            thread_id: None,
            turn_id: None,
            entity_id: None,
            owner_epoch: 0,
        }),
        collection: &request.collection,
        filter: &request.filter,
        after_cursor: request.after_cursor,
        stream_epoch: None,
    });
    let interest = canon::subscribe_scope_digest(&canon::SubscribeScope {
        collection: &request.collection,
        filter: &request.filter,
        environment_id: &target.environment_id,
        project_id: target.project_id.as_deref(),
        mission_id: target.mission_id.as_deref(),
        node_id: target.node_id.as_deref(),
        thread_id: target.thread_id.as_deref(),
        turn_id: target.turn_id.as_deref(),
        entity_id: target.entity_id.as_deref(),
    });
    let message = canon::device_read_proof(&canon::DeviceReadProofFields {
        device_id: "phone",
        principal_id: "owner",
        destination_env_id: "dest",
        method: SYNC_EVENTS_METHOD,
        request_sha256: &sha256,
        subscription_id: Some("i"),
        interest_scope_digest: &interest,
        channel_binding_hash: &binding,
        read_nonce: &[nonce; 16],
        issued_at_ms: T0 as u64,
        expires_at_ms,
    });
    request.read_proof = Some(v1::DeviceReadProof {
        device_id: "phone".into(),
        principal_id: "owner".into(),
        destination_env_id: "dest".into(),
        subscription_id: Some("i".into()),
        interest_scope_digest: interest.to_vec(),
        channel_binding_hash: binding.to_vec(),
        read_nonce: vec![nonce; 16],
        issued_at: canon::timestamp_from_ms(T0 as u64).ok(),
        expires_at: canon::timestamp_from_ms(expires_at_ms).ok(),
        device_ed25519_sig: canon::sign(&device_key(), &message).to_vec(),
        method: SYNC_EVENTS_METHOD.into(),
        request_sha256: sha256.to_vec(),
    });
    request
}

fn h_cd(handshake: [u8; 32]) -> [u8; 32] {
    canon::h_cd(DestinationBinding::NoiseHandshake(&handshake))
}

/// The first server frame, or the status that ended the call or stream.
async fn first(
    daemon: &Arc<AkortDaemon>,
    ctx: ConnCtx,
    request: v1::SubscribeRequest,
) -> Result<v1::ServerFrame, Status> {
    let mut client = serve(daemon, ctx).await;
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    tx.send(v1::ClientFrame {
        frame: Some(client_frame::Frame::Subscribe(request)),
    })
    .await
    .expect("queue subscribe");
    let mut frames = client
        .sync_events(ReceiverStream::new(rx))
        .await?
        .into_inner();
    let frame = tokio::time::timeout(std::time::Duration::from_secs(10), frames.message())
        .await
        .expect("frame within deadline")?;
    drop(tx);
    frame.ok_or_else(|| Status::aborted("stream ended without a frame"))
}

fn is_denied(result: &Result<v1::ServerFrame, Status>) -> bool {
    matches!(
        result.as_ref().map_err(Status::code),
        Err(tonic::Code::PermissionDenied | tonic::Code::Unauthenticated)
    )
}

async fn dest() -> (TempDir, Arc<AkortDaemon>) {
    let dir = TempDir::new("forward");
    let daemon = open(&dir, "dest", &[Scope::Read], pin("gw", GW_NOISE)).await;
    (dir, daemon)
}

const LIVE: u64 = T0 as u64 + 60_000;

#[tokio::test]
async fn read_proof_route_admits_a_fresh_connection_bound_proof() {
    let (_dir, dest) = dest().await;
    let frame = first(&dest, direct(NOISE), proved(h_cd(NOISE), 1, LIVE))
        .await
        .expect("admitted");
    assert!(
        matches!(frame.frame, Some(server_frame::Frame::Ready(_))),
        "{frame:?}"
    );
}

#[tokio::test]
async fn read_proof_route_denies_a_missing_proof() {
    let (_dir, dest) = dest().await;
    let result = first(&dest, direct(NOISE), subscribe()).await;
    assert!(is_denied(&result), "{result:?}");
}

#[tokio::test]
async fn read_proof_route_denies_a_wrong_binding() {
    let (_dir, dest) = dest().await;
    let h_cg = canon::h_cg(GatewayBinding::NoiseHandshake(&NOISE));
    let result = first(&dest, direct(NOISE), proved(h_cg, 1, LIVE)).await;
    assert!(is_denied(&result), "h_cg presented as h_cd: {result:?}");
}

#[tokio::test]
async fn read_proof_route_denies_a_proof_signed_over_another_connection() {
    let (_dir, dest) = dest().await;
    let result = first(&dest, direct([8; 32]), proved(h_cd(NOISE), 1, LIVE)).await;
    assert!(is_denied(&result), "{result:?}");
}

#[tokio::test]
async fn read_proof_route_denies_a_replayed_nonce() {
    let (_dir, dest) = dest().await;
    let request = proved(h_cd(NOISE), 1, LIVE);
    first(&dest, direct(NOISE), request.clone())
        .await
        .expect("first use");
    let result = first(&dest, direct(NOISE), request).await;
    assert!(is_denied(&result), "{result:?}");
}

#[tokio::test]
async fn read_proof_route_denies_an_expired_proof_and_a_revoked_device() {
    let (_dir, dest) = dest().await;
    let result = first(&dest, direct(NOISE), proved(h_cd(NOISE), 1, T0 as u64)).await;
    assert!(is_denied(&result), "expired: {result:?}");

    dest.host(|tx| revoke_device_key(tx, "phone"))
        .await
        .expect("host")
        .expect("revoke");
    let result = first(&dest, direct(NOISE), proved(h_cd(NOISE), 2, LIVE)).await;
    assert!(is_denied(&result), "revoked: {result:?}");
}
