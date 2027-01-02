//! S5 forwarding end to end: ingress and destination checks around a relayed command.

use std::sync::Arc;

use akort_mesh::canon;
use ed25519_dalek::SigningKey;
use prost::Message;
use rusqlite::params;
use tonic::{Request, Status};

use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::identity::{Actor, PeerTransport};
use crate::mesh::clock::FakeBootClock;
use crate::mesh::forward::test_support::signed_message;
use crate::mesh::forward::{
    MAX_PAYLOAD_BYTES, MAX_TTL_MS, check_gateway_ingress, gateway_ingress_check,
};
use crate::mesh::policy::{self, Rpc, Verdict};
use crate::mesh::{
    ChannelBinding, ConnCtx, DeviceGrant, Locality, MeshPeer, MeshRuntime, PeerPin, Scope,
    ScopeSet, Transport, insert_device_key, pin_peer, revoke_device_key,
};
use crate::mesh_rpc::forward::{
    WAVE4_COMMAND_FORWARDING, dispatch, forward_signed_command, method_path,
};
use crate::test_support::TempDir;
use crate::v1;

const T0: i64 = 1_800_000_000_000;
const R1: &str = "01890a5d-ac96-774b-bcce-b302099a8057";
const R2: &str = "01890a5d-ac96-774b-bcce-b302099a8058";
const GW_NOISE: [u8; 32] = [5; 32];
const DEVICE_X25519: [u8; 32] = [9; 32];

fn device_key() -> SigningKey {
    SigningKey::from_bytes(&[3; 32])
}

fn grant(scopes: &[Scope]) -> DeviceGrant {
    DeviceGrant {
        device_id: "phone".into(),
        principal_id: "owner".into(),
        ed25519_pub: device_key().verifying_key().to_bytes(),
        x25519_pub: DEVICE_X25519,
        scopes: ScopeSet::of(scopes),
        revoked: false,
    }
}

fn pin(env_id: &str, noise: [u8; 32]) -> PeerPin {
    PeerPin {
        env_id: env_id.into(),
        ed25519_pub: [8; 32],
        noise_x25519_pub: noise,
        sealing_x25519_pub: [0; 32],
        revoked: false,
    }
}

/// A daemon serving `env` that issued the device a cert with `scopes` and pins `peer`.
async fn open(dir: &TempDir, env: &str, scopes: &[Scope], peer: PeerPin) -> Arc<AkortDaemon> {
    let clock = Arc::new(FakeBootClock::new(T0));
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&dir.0)
            .with_environment(env, env)
            .with_mesh_clock(clock),
    )
    .expect("open daemon");
    let grant = grant(scopes);
    daemon
        .host(move |tx| {
            insert_device_key(tx, &grant, b"cert", 0)?;
            pin_peer(tx, &peer, 0)
        })
        .await
        .expect("host")
        .expect("seed");
    daemon
}

fn archive(target_env: &str, request_id: &str) -> v1::ArchiveMissionRequest {
    v1::ArchiveMissionRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: request_id.into(),
            target: Some(v1::Target {
                environment_id: target_env.into(),
                mission_id: Some("m-unknown".into()),
                ..Default::default()
            }),
            device_id: "phone".into(),
            ..Default::default()
        }),
        archived: true,
    }
}

fn sign_with(
    mut envelope: v1::ForwardedCommandEnvelope,
    key: &SigningKey,
) -> v1::ForwardedCommandEnvelope {
    let message = signed_message(&envelope).expect("canonical");
    envelope.device_ed25519_sig = canon::sign(key, &message).to_vec();
    envelope
}

fn envelope(target_env: &str, request: &v1::ArchiveMissionRequest) -> v1::ForwardedCommandEnvelope {
    let payload = request.encode_to_vec();
    let unsigned = v1::ForwardedCommandEnvelope {
        meta: request.meta.clone(),
        device_id: "phone".into(),
        principal_id: "owner".into(),
        target_env_id: target_env.into(),
        client_request_id: request.meta.as_ref().unwrap().client_request_id.clone(),
        owner_epoch: request
            .meta
            .as_ref()
            .and_then(|meta| meta.target.as_ref())
            .map_or(0, |target| target.owner_epoch),
        operation_scope: "write".into(),
        canonical_command_sha256: canon::sha256(&payload).to_vec(),
        device_ed25519_sig: Vec::new(),
        command_payload: payload,
        method: method_path("ArchiveMissionRequest").unwrap().into(),
        dispatch_fence: 0,
        expires_at: canon::timestamp_from_ms(T0 as u64 + 60_000).ok(),
    };
    sign_with(unsigned, &device_key())
}

fn on_lane(request_id: &str, lane: &str, owner_epoch: u64) -> v1::ArchiveMissionRequest {
    let mut request = archive("dest", request_id);
    let target = request.meta.as_mut().unwrap().target.as_mut().unwrap();
    target.node_id = Some(lane.into());
    target.owner_epoch = owner_epoch;
    request
}

fn fenced(request: &v1::ArchiveMissionRequest, fence: u64) -> v1::ForwardedCommandEnvelope {
    let mut envelope = envelope("dest", request);
    envelope.dispatch_fence = fence;
    sign_with(envelope, &device_key())
}

async fn dispatch_lane(daemon: &Arc<AkortDaemon>, lane: &str, fence: u64, state: &str) {
    let (lane, state) = (lane.to_owned(), state.to_owned());
    daemon
        .host(move |tx| {
            tx.sql()
                .execute(
                    "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id,
                       peer_env_id, owner_epoch, dispatch_fence, base_sha, dispatched_sha,
                       lease_expires_at, state, updated_cursor)
                     VALUES (?1, 'm-unknown', ?2, 'agent', 'peer', 1, ?3, 'b', 'd', 0, ?4, 0)",
                    params![format!("d-{lane}"), lane, fence as i64, state],
                )
                .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("dispatch row");
}

fn device_tls() -> ConnCtx {
    ConnCtx {
        locality: Locality::Remote,
        transport: Transport::Tls,
        binding: ChannelBinding::TlsExporter([1; 32]),
        mesh_peer: None,
        device_static: None,
    }
}

fn relay_ctx(noise: [u8; 32]) -> ConnCtx {
    ConnCtx {
        transport: Transport::MeshNoise,
        binding: ChannelBinding::Noise([6; 32]),
        mesh_peer: Some(MeshPeer {
            env_id: "gw".into(),
            noise_static: noise,
        }),
        ..device_tls()
    }
}

fn with_ctx<T>(ctx: ConnCtx, body: T) -> Request<T> {
    let mut request = Request::new(body);
    request.extensions_mut().insert(ctx);
    request
}

async fn relay(
    dest: &Arc<AkortDaemon>,
    envelope: v1::ForwardedCommandEnvelope,
) -> Result<v1::Receipt, Status> {
    forward_signed_command(dest, with_ctx(relay_ctx(GW_NOISE), envelope)).await
}

fn phone() -> Actor {
    Actor::device("owner", "phone")
}

#[tokio::test]
async fn wave4_command_forwarding_table() {
    assert_eq!(WAVE4_COMMAND_FORWARDING.len(), 16);
    let mut local_methods = Vec::new();
    for (method, expected) in WAVE4_COMMAND_FORWARDING {
        assert_eq!(method_path(method), *expected, "{method}");
        if expected.is_none() {
            local_methods.push(*method);
        }
    }
    local_methods.sort_unstable();
    let mut expected_local = vec![
        "ApproveDesignRequest",
        "ReviseDesignRequest",
        "WaiveDesignGateRequest",
        "CreateThreadReadGrantRequest",
        "RevokeThreadReadGrantRequest",
        "SetModelApprovalPolicyRequest",
        "ApproveModelRequest",
        "DenyModelRequest",
        "AddAccountSourceRequest",
        "UpdateAccountSourceRequest",
        "RemoveAccountSourceRequest",
        "ReorderAccountSourcesRequest",
        "BindTabRequest",
        "UnbindTabRequest",
    ];
    expected_local.sort_unstable();
    assert_eq!(local_methods, expected_local);
    let dir = TempDir::new("forward");
    let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
    let signed = envelope("dest", &archive("dest", R1));
    for path in [
        "/akort.v1.PlanService/ApproveDesign",
        "/akort.v1.PlanService/ReviseDesign",
        "/akort.v1.PlanService/WaiveDesignGate",
        "/akort.v1.MissionService/CreateThreadReadGrant",
        "/akort.v1.MissionService/RevokeThreadReadGrant",
        "/akort.v1.RoutingService/SetModelApprovalPolicy",
        "/akort.v1.RoutingService/ApproveModel",
        "/akort.v1.RoutingService/DenyModel",
        "/akort.v1.RoutingService/AddAccountSource",
        "/akort.v1.RoutingService/UpdateAccountSource",
        "/akort.v1.RoutingService/RemoveAccountSource",
        "/akort.v1.RoutingService/ReorderAccountSources",
        "/akort.v1.BrowserService/BindTab",
        "/akort.v1.BrowserService/UnbindTab",
    ] {
        let mut probe = signed.clone();
        probe.method = path.into();
        let err = dispatch(
            &dest,
            MeshPeer {
                env_id: "gw".into(),
                noise_static: GW_NOISE,
            },
            probe,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{path}: {err}");
        assert!(
            err.message()
                .contains("forwarded method is not a forwardable command"),
            "{path}: {err}"
        );
    }
}

#[tokio::test]
async fn gateway_ingress_requires_forward_scope_and_a_valid_filter() {
    let dir = TempDir::new("forward");
    let gw = open(
        &dir,
        "gw",
        &[Scope::Read, Scope::Write, Scope::Forward],
        pin("dest", [7; 32]),
    )
    .await;
    let good = envelope("dest", &archive("dest", R1));
    gateway_ingress_check(&gw, &phone(), &device_tls(), &good)
        .await
        .expect("forward-scoped device passes ingress");

    let other = TempDir::new("forward");
    let no_forward = open(
        &other,
        "gw",
        &[Scope::Read, Scope::Write],
        pin("dest", [7; 32]),
    )
    .await;
    let err = gateway_ingress_check(&no_forward, &phone(), &device_tls(), &good)
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err}");

    let mut impostor = good.clone();
    impostor.device_id = "tablet".into();
    let unlinked = envelope("nowhere", &archive("nowhere", R1));
    let mut stale = good.clone();
    stale.expires_at = canon::timestamp_from_ms(T0 as u64 + MAX_TTL_MS + 1).ok();
    let stale = sign_with(stale, &device_key());
    let mut tampered = good.clone();
    tampered.method = method_path("SendRequest").unwrap().into();
    for (name, bad) in [
        ("other device", impostor),
        ("unlinked target", unlinked),
        ("expiry beyond 5min", stale),
        ("method swapped after signing", tampered),
    ] {
        let err = gateway_ingress_check(&gw, &phone(), &device_tls(), &bad)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{name}: {err}");
    }
}

#[tokio::test]
async fn gateway_rejects_oversized_payload_and_handler_admits_a_forward_scoped_device() {
    let dir = TempDir::new("forward");
    let gw = open(
        &dir,
        "gw",
        &[Scope::Write, Scope::Forward],
        pin("dest", [7; 32]),
    )
    .await;
    let mut big = envelope("dest", &archive("dest", R1));
    big.command_payload = vec![0; MAX_PAYLOAD_BYTES + 1];
    big.canonical_command_sha256 = canon::sha256(&big.command_payload).to_vec();
    let big = sign_with(big, &device_key());
    let err = gateway_ingress_check(&gw, &phone(), &device_tls(), &big)
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument);

    let device_over_coord = ConnCtx {
        transport: Transport::CoordNoise,
        binding: ChannelBinding::Noise([2; 32]),
        device_static: Some(DEVICE_X25519),
        ..device_tls()
    };
    let err = forward_signed_command(
        &gw,
        with_ctx(device_over_coord, envelope("dest", &archive("dest", R1))),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err.code(),
        tonic::Code::Unavailable,
        "ingress passed, no relay route: {err}"
    );
}

#[tokio::test]
async fn destination_executes_then_replays_and_revocation_wins_before_replay() {
    let dir = TempDir::new("forward");
    let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
    let signed = envelope("dest", &archive("dest", R1));
    let first = relay(&dest, signed.clone()).await.expect("first forward");
    assert_eq!(first.client_request_id, R1);
    let replay = relay(&dest, signed.clone()).await.expect("replay");
    assert_eq!(replay, first);

    dest.host(|tx| revoke_device_key(tx, "phone"))
        .await
        .expect("host")
        .expect("revoke");
    let err = relay(&dest, signed).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err}");
    assert!(err.message().contains("revoked"), "{err}");
}

#[tokio::test]
async fn destination_rejects_method_digest_meta_and_forgeries() {
    let dir = TempDir::new("forward");
    let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
    let good = envelope("dest", &archive("dest", R1));

    let mut wrong_method = good.clone();
    wrong_method.method = method_path("SendRequest").unwrap().into();
    let wrong_method = sign_with(wrong_method, &device_key());

    let mut wrong_digest = good.clone();
    wrong_digest.command_payload = archive("dest", R2).encode_to_vec();

    let mut meta_mismatch = envelope("dest", &archive("dest", R2));
    meta_mismatch.client_request_id = R1.into();
    let meta_mismatch = sign_with(meta_mismatch, &device_key());

    let gateway_key = SigningKey::from_bytes(&[11; 32]);
    let forged = sign_with(good.clone(), &gateway_key);

    let other_env = envelope("elsewhere", &archive("elsewhere", R1));

    let mut expired = good.clone();
    expired.expires_at = canon::timestamp_from_ms(T0 as u64).ok();
    let expired = sign_with(expired, &device_key());

    let mut overscoped = good.clone();
    overscoped.operation_scope = "answer".into();
    let overscoped = sign_with(overscoped, &device_key());

    let mut unfenced = good.clone();
    unfenced.dispatch_fence = 3;
    let unfenced = sign_with(unfenced, &device_key());

    for (name, bad) in [
        ("method mismatch", wrong_method),
        ("digest mismatch", wrong_digest),
        ("meta mismatch", meta_mismatch),
        ("gateway forgery", forged),
        ("other target env", other_env),
        ("expired", expired),
        ("scope mismatch", overscoped),
        ("stale dispatch fence", unfenced),
    ] {
        let err = relay(&dest, bad).await.unwrap_err();
        assert_ne!(err.code(), tonic::Code::Ok, "{name}");
        assert!(
            matches!(
                err.code(),
                tonic::Code::PermissionDenied | tonic::Code::NotFound
            ),
            "{name}: {err}"
        );
    }
    relay(&dest, good)
        .await
        .expect("the untouched envelope still executes");
}

#[tokio::test]
async fn destination_requires_the_live_pin_and_its_own_cert() {
    let dir = TempDir::new("forward");
    let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
    let signed = envelope("dest", &archive("dest", R1));
    let err = forward_signed_command(&dest, with_ctx(relay_ctx([1; 32]), signed.clone()))
        .await
        .unwrap_err();
    assert_ne!(err.code(), tonic::Code::Ok);

    let mut unknown_device = signed;
    unknown_device.device_id = "tablet".into();
    let err = relay(&dest, sign_with(unknown_device, &device_key()))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
}

#[test]
fn local_agent_and_legacy_device_authz_is_unchanged() {
    let uds = ConnCtx::from_peer_transport(PeerTransport::UnixSocket);
    let legacy = Actor::device("owner", "desktop-local");
    assert_eq!(
        policy::check(Rpc::ExistingCommand, &legacy, &uds, None),
        Verdict::Delegate
    );
    assert_eq!(
        policy::check(Rpc::ForwardSignedCommand, &legacy, &uds, None),
        Verdict::Deny
    );
    let runtime = MeshRuntime::default();
    let err = check_gateway_ingress(
        &runtime,
        &legacy,
        &uds,
        "gw",
        true,
        &envelope("dest", &archive("dest", R1)),
    )
    .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
}

#[tokio::test]
async fn fence_follows_the_lanes_active_dispatch() {
    let dir = TempDir::new("forward");
    let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
    dispatch_lane(&dest, "lane-a", 3, "running").await;
    dispatch_lane(&dest, "lane-done", 9, "completed").await;
    for (name, bad) in [
        ("stale fence", fenced(&on_lane(R1, "lane-a", 1), 2)),
        (
            "zero fence on a dispatched lane",
            fenced(&on_lane(R1, "lane-a", 1), 0),
        ),
        ("stale owner_epoch", fenced(&on_lane(R1, "lane-a", 2), 3)),
        (
            "fence on an undispatched lane",
            fenced(&on_lane(R1, "lane-b", 1), 3),
        ),
        (
            "fence on a settled lane",
            fenced(&on_lane(R1, "lane-done", 1), 9),
        ),
        (
            "fence on a laneless command",
            fenced(&archive("dest", R1), 1),
        ),
    ] {
        let err = relay(&dest, bad).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{name}: {err}");
        assert!(err.message().contains("dispatch_fence"), "{name}: {err}");
    }
    relay(&dest, fenced(&on_lane(R1, "lane-a", 1), 3))
        .await
        .expect("current fence on the dispatched lane");
    relay(&dest, fenced(&on_lane(R2, "lane-b", 1), 0))
        .await
        .expect("zero fence on an undispatched lane");
}

#[tokio::test]
async fn fence_keys_on_mission_and_lane() {
    let dir = TempDir::new("forward");
    let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
    dispatch_lane(&dest, "lane-a", 3, "running").await;
    let in_mission = |request_id: &str, mission: &str| {
        let mut request = on_lane(request_id, "lane-a", 1);
        let target = request.meta.as_mut().unwrap().target.as_mut().unwrap();
        target.mission_id = Some(mission.into());
        request
    };
    let err = relay(&dest, fenced(&in_mission(R1, "m-other"), 3))
        .await
        .unwrap_err();
    assert!(err.message().contains("dispatch_fence"), "{err}");
    relay(&dest, fenced(&in_mission(R1, "m-other"), 0))
        .await
        .expect("same lane id in an undispatched mission carries 0");
    let err = relay(&dest, fenced(&in_mission(R2, "m-unknown"), 0))
        .await
        .unwrap_err();
    assert!(err.message().contains("dispatch_fence"), "{err}");
    relay(&dest, fenced(&in_mission(R2, "m-unknown"), 3))
        .await
        .expect("the dispatched mission's lane carries its fence");
}

fn preview(request_id: &str, source: &str) -> v1::PreviewImportRequest {
    v1::PreviewImportRequest {
        meta: archive("dest", request_id).meta,
        source_ref: Some(v1::Ref {
            kind: "repo".into(),
            id: source.into(),
            ..Default::default()
        }),
    }
}

fn preview_envelope(request_id: &str, source: &str) -> v1::ForwardedCommandEnvelope {
    let request = preview(request_id, source);
    let payload = request.encode_to_vec();
    let mut unsigned = envelope("dest", &archive("dest", request_id));
    unsigned.canonical_command_sha256 = canon::sha256(&payload).to_vec();
    unsigned.command_payload = payload;
    unsigned.method = method_path("PreviewImportRequest").unwrap().into();
    sign_with(unsigned, &device_key())
}

#[tokio::test]
async fn an_unauthorized_forwarded_preview_never_touches_the_host_filesystem() {
    let dir = TempDir::new("forward");
    let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
    let refused_before_its_level = |result: Result<v1::Receipt, Status>| {
        let err = result.unwrap_err();
        assert!(!err.message().contains("owner-only"), "{err}");
    };
    let probe = |label: &str| {
        format!(
            "/nonexistent/akort-forward-{label}-{}",
            uuid::Uuid::now_v7()
        )
    };

    let forged = probe("forged");
    let bad_sig = sign_with(
        preview_envelope(R1, &forged),
        &SigningKey::from_bytes(&[4; 32]),
    );
    refused_before_its_level(relay(&dest, bad_sig).await);
    assert!(
        !akort_daemon_import::import::hooks::scanned(&forged),
        "scan before signature check"
    );

    let unscoped = probe("unscoped");
    let mut wrong_scope = preview_envelope(R1, &unscoped);
    wrong_scope.operation_scope = "answer".into();
    refused_before_its_level(relay(&dest, sign_with(wrong_scope, &device_key())).await);
    assert!(
        !akort_daemon_import::import::hooks::scanned(&unscoped),
        "scan before scope check"
    );

    let revoked = probe("revoked");
    dest.host(|tx| revoke_device_key(tx, "phone"))
        .await
        .expect("host")
        .expect("revoke");
    refused_before_its_level(relay(&dest, preview_envelope(R2, &revoked)).await);
    assert!(
        !akort_daemon_import::import::hooks::scanned(&revoked),
        "scan for a revoked device"
    );
}

#[tokio::test]
async fn a_forwarded_phone_preview_is_refused_and_scans_nothing() {
    let dir = TempDir::new("forward");
    let dest = open(&dir, "dest", &Scope::ALL, pin("gw", GW_NOISE)).await;
    let source = format!("/nonexistent/akort-forward-phone-{}", uuid::Uuid::now_v7());
    let err = relay(&dest, preview_envelope(R1, &source))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err}");
    assert!(
        err.message()
            .contains("owner-only command PreviewImportRequest"),
        "{err}"
    );
    assert!(
        !akort_daemon_import::import::hooks::scanned(&source),
        "scan for a phone"
    );
    relay(&dest, envelope("dest", &archive("dest", R1)))
        .await
        .expect("the refusal left no receipt under this request id");
}

#[tokio::test]
async fn the_owners_own_preview_scans() {
    let dir = TempDir::new("forward");
    let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
    let source = format!("/nonexistent/akort-forward-owner-{}", uuid::Uuid::now_v7());
    let owner = Actor::owner();
    let mut request = preview(R1, &source);
    request.meta.as_mut().expect("meta").device_id = owner.device.clone();
    dest.submit(&owner, request)
        .await
        .expect("the Owner is not refused");
    assert!(
        akort_daemon_import::import::hooks::scanned(&source),
        "the probe can observe a scan"
    );
}

mod route {
    use akort_rpc::v1::peer_mesh_service_server::PeerMeshService;

    use super::*;
    use crate::server::AkortService;

    async fn call(
        daemon: &Arc<AkortDaemon>,
        ctx: ConnCtx,
        envelope: v1::ForwardedCommandEnvelope,
    ) -> Result<v1::Receipt, Status> {
        AkortService::new(daemon.clone())
            .forward_signed_command(with_ctx(ctx, envelope))
            .await
            .map(tonic::Response::into_inner)
    }

    fn device_coord() -> ConnCtx {
        ConnCtx {
            transport: Transport::CoordNoise,
            binding: ChannelBinding::Noise([2; 32]),
            device_static: Some(DEVICE_X25519),
            ..device_tls()
        }
    }

    fn denied_code(err: &Status) -> bool {
        matches!(
            err.code(),
            tonic::Code::PermissionDenied | tonic::Code::Unauthenticated
        )
    }

    #[tokio::test]
    async fn gateway_route_denies_a_missing_or_invalid_proof() {
        let dir = TempDir::new("forward");
        let gw = open(
            &dir,
            "gw",
            &[Scope::Write, Scope::Forward],
            pin("dest", [7; 32]),
        )
        .await;
        let good = envelope("dest", &archive("dest", R1));
        let err = call(&gw, device_coord(), good.clone()).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unavailable, "admitted: {err}");

        let mut unsigned = good.clone();
        unsigned.device_ed25519_sig.clear();
        let forged = sign_with(good.clone(), &SigningKey::from_bytes(&[11; 32]));
        for (name, bad) in [("missing proof", unsigned), ("invalid proof", forged)] {
            let err = call(&gw, device_coord(), bad).await.unwrap_err();
            assert_eq!(err.code(), tonic::Code::PermissionDenied, "{name}: {err}");
        }

        let other = TempDir::new("forward");
        let no_forward = open(&other, "gw", &[Scope::Write], pin("dest", [7; 32])).await;
        let err = call(&no_forward, device_coord(), good).await.unwrap_err();
        assert_eq!(
            err.code(),
            tonic::Code::PermissionDenied,
            "no forward scope: {err}"
        );
    }

    #[tokio::test]
    async fn destination_route_denies_an_unpinned_relay() {
        let dir = TempDir::new("forward");
        let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
        let good = envelope("dest", &archive("dest", R1));
        let wrong_static = relay_ctx([1; 32]);
        let mut unpinned_env = relay_ctx(GW_NOISE);
        unpinned_env.mesh_peer.as_mut().unwrap().env_id = "gw2".into();
        for (name, ctx) in [
            ("wrong static", wrong_static),
            ("unpinned env", unpinned_env),
        ] {
            let err = call(&dest, ctx, good.clone()).await.unwrap_err();
            assert!(denied_code(&err), "{name}: {err}");
        }
        call(&dest, relay_ctx(GW_NOISE), good)
            .await
            .expect("the pinned gateway relays");
    }

    #[tokio::test]
    async fn destination_route_denies_expired_and_revoked_devices() {
        let dir = TempDir::new("forward");
        let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
        let mut expired = envelope("dest", &archive("dest", R1));
        expired.expires_at = canon::timestamp_from_ms(T0 as u64).ok();
        let err = call(
            &dest,
            relay_ctx(GW_NOISE),
            sign_with(expired, &device_key()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "expired: {err}");

        let good = envelope("dest", &archive("dest", R2));
        call(&dest, relay_ctx(GW_NOISE), good.clone())
            .await
            .expect("live device");
        dest.host(|tx| revoke_device_key(tx, "phone"))
            .await
            .expect("host")
            .expect("revoke");
        let err = call(&dest, relay_ctx(GW_NOISE), good).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "revoked: {err}");
    }
}

mod owner_words;
mod read_route;
