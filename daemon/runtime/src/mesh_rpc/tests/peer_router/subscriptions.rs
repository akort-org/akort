//! Relayed read challenges and the subscriptions they admit.

use akort_rpc::v1::environment_service_client::EnvironmentServiceClient;

use super::*;
use crate::identity::Actor;
use crate::mesh::peer_router::peer_session;

#[tokio::test]
async fn a_relayed_challenge_admits_one_read_and_is_then_spent() {
    let (_da, _db, a, _b, key, phone) = reader_pair().await;
    let challenge = relayed_challenge(&a, device_hop(&phone, 51), "phone", "env-b")
        .await
        .expect("relayed challenge");
    let first = build_forwarded(&key, &phone, "phone", 51, now(&a), challenge.clone());
    via_gateway(&a, first.device_hop, first.request)
        .await
        .expect("admitted once");
    let second = build_forwarded(&key, &phone, "phone", 52, now(&a), challenge);
    let err = via_gateway(&a, second.device_hop, second.request)
        .await
        .unwrap_err();
    assert_eq!(err.message(), "read challenge is unknown, used or expired");
}

#[tokio::test]
async fn relayed_challenges_deny_other_devices_unknown_revoked_foreign_and_unpinned_callers() {
    let (_da, _db, a, b, _key, phone) = reader_pair().await;
    let (_, tablet) = device("tablet", 13);
    register(&a, &tablet).await;
    let code = |result: Result<Vec<u8>, Status>| result.unwrap_err().code();

    assert_eq!(
        code(relayed_challenge(&a, device_hop(&phone, 61), "tablet", "env-b").await),
        tonic::Code::PermissionDenied,
        "a device asks only for its own challenge"
    );
    assert_eq!(
        code(relayed_challenge(&a, device_hop(&tablet, 62), "tablet", "env-b").await),
        tonic::Code::PermissionDenied,
        "unknown at the destination"
    );
    assert_eq!(
        code(relayed_challenge(&a, device_hop(&phone, 63), "phone", "env-unlinked").await),
        tonic::Code::PermissionDenied,
        "not a linked peer"
    );
    let mut relay =
        EnvironmentServiceClient::new(peer_session(&a, "env-b").await.expect("session").channel);
    let foreign = relay
        .issue_read_challenge(v1::IssueReadChallengeRequest {
            device_id: "phone".into(),
            destination_env_id: "env-c".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(foreign.code(), tonic::Code::PermissionDenied, "{foreign}");

    let unpinned = ConnCtx {
        transport: crate::mesh::Transport::MeshNoise,
        binding: crate::mesh::ChannelBinding::Noise([6; 32]),
        mesh_peer: Some(MeshPeer {
            env_id: "env-x".into(),
            noise_static: [5; 32],
        }),
        device_static: None,
        ..device_hop(&phone, 64)
    };
    assert!(
        relayed_challenge(&b, unpinned, "phone", "env-b")
            .await
            .is_err()
    );

    b.host(|tx| crate::mesh::revoke_device_key(tx, "phone"))
        .await
        .expect("host")
        .expect("revoke");
    assert_eq!(
        code(relayed_challenge(&a, device_hop(&phone, 65), "phone", "env-b").await),
        tonic::Code::PermissionDenied,
        "revoked at the destination"
    );
}

#[tokio::test]
async fn a_relayed_challenge_expires_after_its_ttl() {
    let clock = Arc::new(clock::FakeBootClock::new(
        i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time")
                .as_millis(),
        )
        .expect("ms"),
    ));
    let (dir_a, dir_b) = (TempDir::new("peer-router"), TempDir::new("peer-router"));
    let (a, b) = (
        open_clocked(&dir_a, "env-a", &clock),
        open_clocked(&dir_b, "env-b", &clock),
    );
    let address = serve(&b).await;
    link(&b, &a, None).await;
    link(&a, &b, Some(address)).await;
    let (key, phone) = device("phone", 3);
    register(&a, &phone).await;
    register(&b, &phone).await;

    let challenge = relayed_challenge(&a, device_hop(&phone, 71), "phone", "env-b")
        .await
        .expect("challenge");
    clock.advance(std::time::Duration::from_millis(
        read_auth::CHALLENGE_TTL_MS + 1,
    ));
    let late = build_forwarded(&key, &phone, "phone", 71, now(&a), challenge);
    let err = via_gateway(&a, late.device_hop, late.request)
        .await
        .unwrap_err();
    assert_eq!(err.message(), "read challenge is unknown, used or expired");
}

#[tokio::test]
async fn a_challenge_issued_through_one_gateway_is_not_redeemable_through_another() {
    let (_da, _db, g, b, key, phone) = reader_pair().await;
    let dir_g2 = TempDir::new("peer-router");
    let g2 = open(&dir_g2, "env-c");
    let address = b_address(&g).await;
    link(&b, &g2, None).await;
    link(&g2, &b, Some(address)).await;
    register(&g2, &phone).await;

    let challenge = relayed_challenge(&g, device_hop(&phone, 81), "phone", "env-b")
        .await
        .expect("challenge via G");
    let elsewhere = build_forwarded(&key, &phone, "phone", 82, now(&g2), challenge.clone());
    let err = via_gateway(&g2, elsewhere.device_hop, elsewhere.request)
        .await
        .unwrap_err();
    assert_eq!(
        err.message(),
        "read challenge was issued to another channel"
    );
    let home = build_forwarded(&key, &phone, "phone", 83, now(&g), challenge);
    via_gateway(&g, home.device_hop, home.request)
        .await
        .expect("still redeemable through G");
}

fn subscription(env: &str) -> v1::SubscribeRequest {
    v1::SubscribeRequest {
        interest_id: "i".into(),
        generation: 1,
        target: Some(v1::Target {
            environment_id: env.into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn subscribe_proof(
    key: &SigningKey,
    grant: &crate::mesh::DeviceGrant,
    destination: &str,
    now: u64,
    binding: [u8; 32],
    nonce: &[u8],
    request: &v1::SubscribeRequest,
) -> v1::DeviceReadProof {
    let target = request.target.as_ref().map(|t| canon::TargetFields {
        environment_id: &t.environment_id,
        project_id: t.project_id.as_deref(),
        mission_id: t.mission_id.as_deref(),
        node_id: t.node_id.as_deref(),
        thread_id: t.thread_id.as_deref(),
        turn_id: t.turn_id.as_deref(),
        entity_id: t.entity_id.as_deref(),
        owner_epoch: t.owner_epoch,
    });
    let request_sha256 = canon::subscribe_request_sha256(&canon::SubscribeRequestFields {
        interest_id: &request.interest_id,
        generation: request.generation,
        target,
        collection: &request.collection,
        filter: &request.filter,
        after_cursor: request.after_cursor,
        stream_epoch: request.stream_epoch.as_deref(),
    });
    let scope = read_auth::subscribe_request_scope_digest(request);
    let message = canon::device_read_proof(&canon::DeviceReadProofFields {
        device_id: &grant.device_id,
        principal_id: &grant.principal_id,
        destination_env_id: destination,
        method: canon::SYNC_EVENTS_METHOD,
        request_sha256: &request_sha256,
        subscription_id: Some(&request.interest_id),
        interest_scope_digest: &scope,
        channel_binding_hash: &binding,
        read_nonce: nonce,
        issued_at_ms: now,
        expires_at_ms: now + 60_000,
    });
    v1::DeviceReadProof {
        device_id: grant.device_id.clone(),
        principal_id: grant.principal_id.clone(),
        destination_env_id: destination.into(),
        subscription_id: Some(request.interest_id.clone()),
        interest_scope_digest: scope.to_vec(),
        channel_binding_hash: binding.to_vec(),
        read_nonce: nonce.to_vec(),
        issued_at: canon::timestamp_from_ms(now).ok(),
        expires_at: canon::timestamp_from_ms(now + 60_000).ok(),
        device_ed25519_sig: canon::sign(key, &message).to_vec(),
        method: canon::SYNC_EVENTS_METHOD.into(),
        request_sha256: request_sha256.to_vec(),
    }
}

/// The real route: the subscribe goes over `relay`'s pinned TLS + IK session to `env-b`'s server.
async fn relayed_subscribe(
    relay: &Arc<AkortDaemon>,
    request: v1::SubscribeRequest,
) -> Result<v1::ServerFrame, Status> {
    use akort_rpc::v1::event_stream_service_client::EventStreamServiceClient;
    let session = peer_session(relay, "env-b").await?;
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    tx.send(v1::ClientFrame {
        frame: Some(v1::client_frame::Frame::Subscribe(request)),
    })
    .await
    .expect("queue subscribe");
    let mut frames = EventStreamServiceClient::new(session.channel)
        .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await?
        .into_inner();
    let first = frames.message().await;
    drop(tx);
    first?.ok_or_else(|| Status::internal("stream ended"))
}

#[tokio::test]
async fn a_relayed_subscription_is_admitted_once_and_denies_other_devices_and_unpinned_relays() {
    let (_da, _db, a, b, key, phone) = reader_pair().await;
    let (tablet_key, tablet) = device("tablet", 13);
    register(&a, &tablet).await;
    register(&b, &tablet).await;

    let challenge = relayed_challenge(&a, device_hop(&phone, 91), "phone", "env-b")
        .await
        .expect("challenge");
    let mut request = subscription("env-b");
    let binding = canon::h_cd(canon::DestinationBinding::DestChallenge(&challenge));
    request.read_proof = Some(subscribe_proof(
        &key,
        &phone,
        "env-b",
        now(&a),
        binding,
        &challenge,
        &request,
    ));
    relayed_subscribe(&a, request.clone())
        .await
        .expect("valid relayed subscription");
    assert!(
        relayed_subscribe(&a, request).await.is_err(),
        "the challenge is spent"
    );

    let challenge = relayed_challenge(&a, device_hop(&phone, 92), "phone", "env-b")
        .await
        .expect("challenge");
    let mut stolen = subscription("env-b");
    let binding = canon::h_cd(canon::DestinationBinding::DestChallenge(&challenge));
    stolen.read_proof = Some(subscribe_proof(
        &tablet_key,
        &tablet,
        "env-b",
        now(&a),
        binding,
        &challenge,
        &stolen,
    ));
    assert!(
        relayed_subscribe(&a, stolen).await.is_err(),
        "phone's challenge is not tablet's"
    );

    let dir_c = TempDir::new("peer-router");
    let c = open(&dir_c, "env-c");
    let address = b_address(&a).await;
    link(&c, &b, Some(address)).await;
    assert!(
        relayed_subscribe(&c, subscription("env-b")).await.is_err(),
        "b never pinned c"
    );
}

#[tokio::test]
async fn a_direct_tls_device_subscribes_to_its_own_host_only_on_its_connection() {
    use tokio_stream::StreamExt;
    let dir = TempDir::new("peer-router");
    let b = open(&dir, "env-b");
    let (key, phone) = device("phone", 3);
    register(&b, &phone).await;
    register(&b, &device("tablet", 13).1).await;
    let tls = |exporter: u8| ConnCtx {
        locality: crate::mesh::Locality::Remote,
        transport: crate::mesh::Transport::Tls,
        binding: crate::mesh::ChannelBinding::TlsExporter([exporter; 32]),
        mesh_peer: None,
        device_static: None,
    };
    let subscribe = |ctx: ConnCtx, caller: Actor, request: v1::SubscribeRequest| {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(Ok(v1::ClientFrame {
            frame: Some(v1::client_frame::Frame::Subscribe(request)),
        }))
        .expect("queue");
        let frames = crate::stream::sync_events(
            b.clone(),
            caller,
            ctx,
            tokio_stream::wrappers::ReceiverStream::new(rx),
        );
        (tx, frames)
    };
    let phone_actor = Actor::device("owner", "phone");
    let h_cg = |exporter: u8| canon::h_cg(canon::GatewayBinding::TlsExporter(&[exporter; 32]));

    let mut request = subscription("env-b");
    request.read_proof = Some(subscribe_proof(
        &key,
        &phone,
        "env-b",
        now(&b),
        h_cg(1),
        &[1; 16],
        &request,
    ));
    let (_tx, mut frames) = subscribe(tls(1), phone_actor.clone(), request.clone());
    frames
        .next()
        .await
        .expect("frame")
        .expect("admitted on its own connection");

    let mut moved = subscription("env-b");
    moved.read_proof = Some(subscribe_proof(
        &key,
        &phone,
        "env-b",
        now(&b),
        h_cg(1),
        &[2; 16],
        &moved,
    ));
    let (_tx, mut frames) = subscribe(tls(2), phone_actor, moved.clone());
    assert!(
        frames.next().await.expect("frame").is_err(),
        "another connection"
    );
    let (_tx, mut frames) = subscribe(tls(1), Actor::device("owner", "tablet"), moved);
    assert!(
        frames.next().await.expect("frame").is_err(),
        "bearer X with device Y's proof"
    );
}
