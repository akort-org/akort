//! Peer sessions, messages and relayed reads between two served daemons.

use std::sync::Arc;

use akort_mesh::canon;
use ed25519_dalek::SigningKey;
use prost::Message;
use tokio::net::TcpListener;
use tonic::Status;

use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::mesh::peer_router::test_support::*;
use crate::mesh::peer_router::{GET_RECEIPT_METHOD, peer_client, read_scope};
use crate::mesh::{ConnCtx, MeshPeer, Scope, clock, read_auth};
use crate::test_support::TempDir;
use crate::v1;

mod messages;
mod reads;
mod sessions;
mod subscriptions;

fn open(dir: &TempDir, env: &str) -> Arc<AkortDaemon> {
    AkortDaemon::open(DaemonConfig::new(&dir.0).with_environment(env, env)).expect("open daemon")
}

fn open_clocked(dir: &TempDir, env: &str, clock: &Arc<clock::FakeBootClock>) -> Arc<AkortDaemon> {
    AkortDaemon::open(
        DaemonConfig::new(&dir.0)
            .with_environment(env, env)
            .with_mesh_clock(clock.clone()),
    )
    .expect("open daemon")
}

async fn serve(daemon: &Arc<AkortDaemon>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let daemon = daemon.clone();
    tokio::spawn(crate::mesh_rpc::serve::serve_tls_listener_with_shutdown(
        daemon,
        listener,
        std::future::pending(),
    ));
    addr.to_string()
}

async fn served_pair() -> (TempDir, TempDir, Arc<AkortDaemon>, Arc<AkortDaemon>) {
    let (dir_a, dir_b) = (TempDir::new("peer-router"), TempDir::new("peer-router"));
    let (a, b) = (open(&dir_a, "env-a"), open(&dir_b, "env-b"));
    let address = serve(&b).await;
    link(&b, &a, None).await;
    link(&a, &b, Some(address)).await;
    (dir_a, dir_b, a, b)
}

fn device(id: &str, seed: u8) -> (SigningKey, crate::mesh::DeviceGrant) {
    let key = SigningKey::from_bytes(&[seed; 32]);
    let grant = crate::mesh::DeviceGrant {
        device_id: id.into(),
        principal_id: "owner".into(),
        ed25519_pub: key.verifying_key().to_bytes(),
        x25519_pub: [seed.wrapping_add(100); 32],
        scopes: crate::mesh::ScopeSet::of(&[Scope::Read, Scope::Forward]),
        revoked: false,
    };
    (key, grant)
}

async fn register(daemon: &AkortDaemon, grant: &crate::mesh::DeviceGrant) {
    let grant = grant.clone();
    daemon
        .host(move |tx| crate::mesh::insert_device_key(tx, &grant, b"cert", 0).map(|_| ()))
        .await
        .expect("host")
        .expect("register");
}

fn read_proof(
    key: &SigningKey,
    grant: &crate::mesh::DeviceGrant,
    now: u64,
    binding: [u8; 32],
    nonce: &[u8],
    payload: &[u8],
) -> v1::DeviceReadProof {
    let interest = read_scope(GET_RECEIPT_METHOD, payload).expect("receipt scope");
    let request_sha256 = canon::sha256(payload);
    let message = canon::device_read_proof(&canon::DeviceReadProofFields {
        device_id: &grant.device_id,
        principal_id: &grant.principal_id,
        destination_env_id: "env-b",
        method: GET_RECEIPT_METHOD,
        request_sha256: &request_sha256,
        subscription_id: None,
        interest_scope_digest: &interest,
        channel_binding_hash: &binding,
        read_nonce: nonce,
        issued_at_ms: now,
        expires_at_ms: now + 60_000,
    });
    v1::DeviceReadProof {
        device_id: grant.device_id.clone(),
        principal_id: grant.principal_id.clone(),
        destination_env_id: "env-b".into(),
        subscription_id: None,
        interest_scope_digest: interest.to_vec(),
        channel_binding_hash: binding.to_vec(),
        read_nonce: nonce.to_vec(),
        issued_at: canon::timestamp_from_ms(now).ok(),
        expires_at: canon::timestamp_from_ms(now + 60_000).ok(),
        device_ed25519_sig: canon::sign(key, &message).to_vec(),
        method: GET_RECEIPT_METHOD.into(),
        request_sha256: request_sha256.to_vec(),
    }
}

struct Forwarded {
    request: v1::ForwardSignedReadRequest,
    device_hop: ConnCtx,
    challenge: Vec<u8>,
}

/// A device read of `receipt_device`'s receipt on `b`: a fresh `b` challenge and an `h_cg` hop `hop` to `a`.
async fn forwarded(
    a: &Arc<AkortDaemon>,
    b: &Arc<AkortDaemon>,
    key: &SigningKey,
    grant: &crate::mesh::DeviceGrant,
    receipt_device: &str,
    hop: u8,
    now: u64,
) -> Forwarded {
    let gateway_relay = ConnCtx {
        locality: crate::mesh::Locality::Remote,
        transport: crate::mesh::Transport::MeshNoise,
        binding: crate::mesh::ChannelBinding::Noise([6; 32]),
        mesh_peer: Some(MeshPeer {
            env_id: "env-a".into(),
            noise_static: a.mesh().host_keys().expect("keys").noise.public,
        }),
        device_static: None,
    };
    let challenge = read_auth::issue_read_challenge(
        b,
        &gateway_relay,
        v1::IssueReadChallengeRequest {
            device_id: grant.device_id.clone(),
            destination_env_id: "env-b".into(),
        },
    )
    .await
    .expect("challenge")
    .challenge
    .expect("challenge body")
    .nonce;
    build_forwarded(key, grant, receipt_device, hop, now, challenge)
}

/// A device read whose `h_cd` proof is bound to `challenge`, sent over the `h_cg` hop `hop`.
fn build_forwarded(
    key: &SigningKey,
    grant: &crate::mesh::DeviceGrant,
    receipt_device: &str,
    hop: u8,
    now: u64,
    challenge: Vec<u8>,
) -> Forwarded {
    let payload = v1::ReceiptQuery {
        environment_id: "env-b".into(),
        device_id: receipt_device.into(),
        client_request_id: "r1".into(),
    }
    .encode_to_vec();
    let dest_binding = canon::h_cd(canon::DestinationBinding::DestChallenge(&challenge));
    let gw_binding = canon::h_cg(canon::GatewayBinding::NoiseHandshake(&[hop; 32]));
    Forwarded {
        request: v1::ForwardSignedReadRequest {
            read_proof: Some(read_proof(
                key,
                grant,
                now,
                dest_binding,
                &challenge,
                &payload,
            )),
            service_method: GET_RECEIPT_METHOD.into(),
            request_payload: payload.clone(),
            gateway_read_proof: Some(read_proof(
                key, grant, now, gw_binding, &[hop; 16], &payload,
            )),
        },
        device_hop: ConnCtx {
            locality: crate::mesh::Locality::Remote,
            transport: crate::mesh::Transport::CoordNoise,
            binding: crate::mesh::ChannelBinding::Noise([hop; 32]),
            mesh_peer: None,
            device_static: Some(grant.x25519_pub),
        },
        challenge,
    }
}

fn now(daemon: &AkortDaemon) -> u64 {
    u64::try_from(daemon.mesh().clock().now_ms()).expect("now")
}

/// The real gateway route: `AkortService` policy, then the handler.
async fn via_gateway(
    a: &Arc<AkortDaemon>,
    ctx: ConnCtx,
    request: v1::ForwardSignedReadRequest,
) -> Result<v1::ForwardSignedReadResponse, Status> {
    use akort_rpc::v1::peer_mesh_service_server::PeerMeshService;
    let mut request = tonic::Request::new(request);
    request.extensions_mut().insert(ctx);
    crate::server::AkortService::new(a.clone())
        .forward_signed_read(request)
        .await
        .map(tonic::Response::into_inner)
}

/// The real destination route: `a` relays over its pinned TLS + IK session to `b`'s server.
async fn via_destination(
    a: &Arc<AkortDaemon>,
    request: v1::ForwardSignedReadRequest,
) -> Result<v1::ForwardSignedReadResponse, Status> {
    let relayed = v1::ForwardSignedReadRequest {
        gateway_read_proof: None,
        ..request
    };
    peer_client(a, "env-b")
        .await?
        .forward_signed_read(relayed)
        .await
        .map(tonic::Response::into_inner)
}

async fn forwarded_get_receipt(
    a: &Arc<AkortDaemon>,
    b: &Arc<AkortDaemon>,
    key: &SigningKey,
    grant: &crate::mesh::DeviceGrant,
    receipt_device: &str,
    hop: u8,
) -> Result<v1::ForwardSignedReadResponse, Status> {
    let forwarded = forwarded(a, b, key, grant, receipt_device, hop, now(a)).await;
    via_gateway(a, forwarded.device_hop, forwarded.request).await
}

async fn reader_pair() -> (
    TempDir,
    TempDir,
    Arc<AkortDaemon>,
    Arc<AkortDaemon>,
    SigningKey,
    crate::mesh::DeviceGrant,
) {
    let (da, db, a, b) = served_pair().await;
    let (key, phone) = device("phone", 3);
    register(&a, &phone).await;
    register(&b, &phone).await;
    (da, db, a, b, key, phone)
}

fn device_hop(grant: &crate::mesh::DeviceGrant, hop: u8) -> ConnCtx {
    ConnCtx {
        locality: crate::mesh::Locality::Remote,
        transport: crate::mesh::Transport::CoordNoise,
        binding: crate::mesh::ChannelBinding::Noise([hop; 32]),
        mesh_peer: None,
        device_static: Some(grant.x25519_pub),
    }
}

/// The real route: the device asks gateway `gateway`, which relays over its peer session.
async fn relayed_challenge(
    gateway: &Arc<AkortDaemon>,
    ctx: ConnCtx,
    device_id: &str,
    destination: &str,
) -> Result<Vec<u8>, Status> {
    use akort_rpc::v1::environment_service_server::EnvironmentService;
    let mut request = tonic::Request::new(v1::IssueReadChallengeRequest {
        device_id: device_id.into(),
        destination_env_id: destination.into(),
    });
    request.extensions_mut().insert(ctx);
    let challenge = crate::server::AkortService::new(gateway.clone())
        .issue_read_challenge(request)
        .await?
        .into_inner()
        .challenge
        .ok_or_else(|| Status::internal("no challenge"))?;
    assert_eq!(challenge.device_id, device_id);
    Ok(challenge.nonce)
}

/// The route address `g` already dials for `env-b`.
async fn b_address(g: &AkortDaemon) -> String {
    g.read(|state| {
        state
            .rows::<v1::ConnectionRoute>()
            .values()
            .find(|route| route.environment_id == "env-b")
            .map(|route| route.address.clone())
    })
    .expect("route to env-b")
}
