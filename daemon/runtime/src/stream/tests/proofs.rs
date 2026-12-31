use std::time::Duration;

use akort_mesh::canon::DestinationBinding;
use ed25519_dalek::SigningKey;

use super::super::*;
use super::*;
use crate::mesh::clock::FakeBootClock;
use crate::mesh::{ChannelBinding, DeviceGrant, Locality, ScopeSet, Transport, insert_device_key};

#[tokio::test]
async fn a_proof_scoped_by_the_shared_helper_is_admitted() {
    let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
    let daemon = open(&dir, &clock).await;
    let mut request = subscribe("env-a", 1);
    request.collection = "missions".into();
    request.filter = "open".into();
    let target = request.target.as_mut().expect("target");
    target.mission_id = Some("m-1".into());
    target.node_id = Some("n-1".into());
    let scope = subscribe_request_scope_digest(&request);
    let subscription = request.interest_id.clone();
    let request = proved_as(request, 1, 60_000, scope, Some(&subscription));
    let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), request);
    let first = next(&mut frames).await.expect("ready").expect("admitted");
    assert!(matches!(first.frame, Some(Frame::Ready(_))));
}

#[tokio::test]
async fn a_paired_device_needs_a_fresh_proof_on_every_subscribe() {
    let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
    let daemon = open(&dir, &clock).await;

    let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), subscribe("env-a", 1));
    let missing = first_error(&mut frames).await;
    assert_eq!(missing.code(), tonic::Code::Unauthenticated);

    let request = proved(subscribe("env-a", 1), 1, 60_000);
    let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), request.clone());
    let first = next(&mut frames).await.expect("ready").expect("ok");
    assert!(matches!(first.frame, Some(Frame::Ready(_))));

    let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), request);
    let replayed = first_error(&mut frames).await;
    assert_eq!(replayed.message(), "read nonce already used");

    let mut other = proved(subscribe("env-a", 1), 2, 60_000);
    other.after_cursor = Some(0);
    let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), other);
    let swapped = first_error(&mut frames).await;
    assert_eq!(
        swapped.code(),
        tonic::Code::PermissionDenied,
        "proof covers another request"
    );
}

#[tokio::test]
async fn a_proof_names_this_interest_and_collection_on_every_resubscribe() {
    let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
    let daemon = open(&dir, &clock).await;
    let mut request = subscribe("env-a", 1);
    request.collection = "plan".into();

    let wrong = [
        proved_as(
            request.clone(),
            1,
            60_000,
            subscribe_request_scope_digest(&subscribe("env-a", 1)),
            Some("i"),
        ),
        proved_as(
            request.clone(),
            2,
            60_000,
            subscribe_request_scope_digest(&request),
            Some("other"),
        ),
        proved_as(
            request.clone(),
            3,
            60_000,
            subscribe_request_scope_digest(&request),
            None,
        ),
    ];
    for bad in wrong {
        let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), bad);
        let denied = first_error(&mut frames).await;
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        assert!(denied.message().starts_with("read proof "), "{denied:?}");
    }

    let (tx, mut frames) = open_stream(
        &daemon,
        phone(),
        direct(),
        proved(request.clone(), 4, 60_000),
    );
    assert!(matches!(
        next(&mut frames).await.expect("ready").expect("ok").frame,
        Some(Frame::Ready(_))
    ));
    let mut resubscribe = request;
    resubscribe.generation = 2;
    resubscribe.after_cursor = Some(0);
    let stale = proved(resubscribe.clone(), 5, 60_000);
    let mut stolen = stale.clone();
    stolen.interest_id = "j".into();
    tx.send(Ok(v1::ClientFrame {
        frame: Some(ClientFrame::Subscribe(stolen)),
    }))
    .await
    .expect("resubscribe");
    assert_eq!(
        first_error(&mut frames).await.code(),
        tonic::Code::PermissionDenied
    );
}

#[tokio::test]
async fn a_proof_signed_for_a_narrow_scope_cannot_subscribe_wider() {
    let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
    let daemon = open(&dir, &clock).await;
    let mut narrow = subscribe("env-a", 1);
    narrow.collection = "plan".into();
    narrow.filter = "a".into();
    if let Some(target) = narrow.target.as_mut() {
        target.mission_id = Some("m1".into());
    }
    let signed = proved(narrow.clone(), 1, 60_000);

    let widen: [fn(&mut v1::SubscribeRequest); 5] = [
        |r| r.filter.clear(),
        |r| r.collection = "*".into(),
        |r| r.target.as_mut().expect("target").mission_id = None,
        |r| r.target.as_mut().expect("target").entity_id = Some("e".into()),
        |r| r.target.as_mut().expect("target").thread_id = Some("t".into()),
    ];
    for (i, widen) in widen.into_iter().enumerate() {
        let mut wide = narrow.clone();
        widen(&mut wide);
        assert_ne!(
            subscribe_request_scope_digest(&wide),
            subscribe_request_scope_digest(&narrow)
        );

        // The narrow proof attached to the wider request.
        let mut stolen = wide.clone();
        stolen.read_proof = signed.read_proof.clone();
        // A proof that signs the wider request but only the narrow scope.
        let nonce = 10 + i as u8;
        let understated = proved_as(
            wide,
            nonce,
            60_000,
            subscribe_request_scope_digest(&narrow),
            Some("i"),
        );
        for request in [stolen, understated] {
            let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), request);
            let denied = first_error(&mut frames).await;
            assert_eq!(denied.code(), tonic::Code::PermissionDenied);
            assert_eq!(
                denied.message(),
                "read proof interest scope is not the subscribed scope"
            );
        }
    }

    let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), signed);
    assert!(matches!(
        next(&mut frames).await.expect("ready").expect("ok").frame,
        Some(Frame::Ready(_))
    ));
}

#[tokio::test]
async fn the_stream_ends_when_the_proof_expires_or_access_is_revoked() {
    let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
    let daemon = open(&dir, &clock).await;

    let request = proved(subscribe("env-a", 1), 1, 60_000);
    let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), request);
    assert!(matches!(
        next(&mut frames).await.expect("ready").expect("ok").frame,
        Some(Frame::Ready(_))
    ));
    clock.advance(Duration::from_secs(61));
    let expired = first_error(&mut frames).await;
    assert_eq!(expired.code(), tonic::Code::PermissionDenied);
    assert!(
        ["read proof expired", "read access changed or expired"].contains(&expired.message()),
        "either the idle-stream timer or the emission check ends it: {}",
        expired.message()
    );
    assert!(next(&mut frames).await.is_none());

    clock.set_realtime(T0);
    let request = proved(subscribe("env-a", 1), 3, 60_000);
    let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), request);
    assert!(matches!(
        next(&mut frames).await.expect("ready").expect("ok").frame,
        Some(Frame::Ready(_))
    ));
    daemon.mesh().bump_authz_epoch("phone");
    let revoked = first_error(&mut frames).await;
    assert_eq!(revoked.code(), tonic::Code::PermissionDenied);
}

#[tokio::test]
async fn environments_route_to_self_a_peer_gateway_or_not_found() {
    let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
    let daemon = open(&dir, &clock).await;

    let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), subscribe("env-zzz", 1));
    let unknown = first_error(&mut frames).await;
    assert_eq!(unknown.code(), tonic::Code::NotFound);
    assert_eq!(unknown.message(), NOT_SERVED);

    let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), subscribe("env-b", 1));
    let no_gateway_proof = first_error(&mut frames).await;
    assert_eq!(no_gateway_proof.code(), tonic::Code::Unauthenticated);

    let local = ConnCtx::from_peer_transport(crate::PeerTransport::InProcess);
    let (_tx, mut frames) = open_stream(&daemon, Actor::owner(), local, subscribe("env-b", 1));
    let owner_to_peer = first_error(&mut frames).await;
    assert_eq!(
        owner_to_peer.code(),
        tonic::Code::NotFound,
        "local callers stay on this host"
    );
}

async fn collect_until_caught_up(frames: &mut Outbound) -> Vec<v1::TranscriptItem> {
    let mut items = Vec::new();
    loop {
        match next(frames).await.expect("frame").expect("ok").frame {
            Some(Frame::Delta(delta)) => {
                if let Some(v1::event::Change::TranscriptItem(item)) =
                    delta.event.and_then(|e| e.change)
                {
                    items.push(item);
                }
            }
            Some(Frame::CaughtUp(_)) => return items,
            Some(Frame::Ready(_)) => {}
            other => panic!("unexpected frame: {other:?}"),
        }
    }
}

fn imported_item(
    tx: &mut crate::storage::Tx,
    id: &str,
    thread_id: &str,
    author_id: String,
    text: &str,
) {
    tx.put(v1::TranscriptItem {
        r#ref: Some(tx.make_ref("transcript", id, 1)),
        thread_id: thread_id.into(),
        turn_id: format!("turn-{thread_id}"),
        ordinal: 1,
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            author_id,
            text: text.into(),
            ..Default::default()
        })),
        ..Default::default()
    });
}

#[tokio::test]
async fn sync_events_enforces_import_visibility_on_live_replay_and_relayed_reads() {
    let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
    let daemon = open(&dir, &clock).await;

    let bob_key = SigningKey::from_bytes(&[9; 32]);
    let bob_grant = DeviceGrant {
        device_id: "bob-phone".into(),
        principal_id: "principal-bob".into(),
        ed25519_pub: bob_key.verifying_key().to_bytes(),
        x25519_pub: [8; 32],
        scopes: ScopeSet::of(&[Scope::Read]),
        revoked: false,
    };
    daemon
        .host(move |tx| insert_device_key(tx, &bob_grant, b"bob-cert", 0))
        .await
        .expect("host")
        .expect("insert bob");

    let alice_author = akort_daemon_import::import::encode_imported_author(
        &akort_daemon_import::import::ImportedThreadScope {
            import_id: "imp-alice".into(),
            creator: "principal-alice".into(),
            mission_id: None,
            scrubbed: true,
        },
    );
    let phone_author = akort_daemon_import::import::encode_imported_author(
        &akort_daemon_import::import::ImportedThreadScope {
            import_id: "imp-phone".into(),
            creator: "owner".into(),
            mission_id: None,
            scrubbed: true,
        },
    );
    let bob_author = akort_daemon_import::import::encode_imported_author(
        &akort_daemon_import::import::ImportedThreadScope {
            import_id: "imp-bob".into(),
            creator: "principal-bob".into(),
            mission_id: None,
            scrubbed: true,
        },
    );

    // 1. Live delivery to direct paired device `phone` (principal="owner").
    let mut live_req = subscribe("env-a", 1);
    live_req.collection = "transcript".into();
    let (_live_tx, mut live_frames) =
        open_stream(&daemon, phone(), direct(), proved(live_req, 10, 60_000));
    assert!(collect_until_caught_up(&mut live_frames).await.is_empty());

    let (a_auth, p_auth, b_auth) = (
        alice_author.clone(),
        phone_author.clone(),
        bob_author.clone(),
    );
    daemon
        .host(move |tx| {
            imported_item(tx, "tx-alice", "import-imp-alice", a_auth, "alice secret");
            imported_item(
                tx,
                "tx-legacy",
                "import-legacy",
                "import:legacy".into(),
                "legacy unscrubbed",
            );
            imported_item(tx, "tx-phone", "import-imp-phone", p_auth, "phone own");
            imported_item(tx, "tx-bob", "import-imp-bob", b_auth, "bob own");
            imported_item(tx, "tx-normal", "thread-1", "agent-1".into(), "normal");
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed transcript events");

    let live_threads: Vec<String> = collect_until_caught_up(&mut live_frames)
        .await
        .into_iter()
        .map(|item| item.thread_id)
        .collect();
    assert_eq!(
        live_threads,
        vec!["import-imp-phone".to_owned(), "thread-1".to_owned()],
        "paired device live stream must hide foreign and legacy unscrubbed imports"
    );

    // 2. Replay from cursor 0 for direct paired device `phone`.
    let mut replay_req = subscribe("env-a", 1);
    replay_req.collection = "transcript".into();
    replay_req.after_cursor = Some(0);
    let (_replay_tx, mut replay_frames) =
        open_stream(&daemon, phone(), direct(), proved(replay_req, 11, 60_000));
    let replay_threads: Vec<String> = collect_until_caught_up(&mut replay_frames)
        .await
        .into_iter()
        .map(|item| item.thread_id)
        .collect();
    assert_eq!(
        replay_threads,
        vec!["import-imp-phone".to_owned(), "thread-1".to_owned()],
        "paired device replay must hide foreign and legacy unscrubbed imports"
    );

    // 3. Replay from cursor 0 for local Owner: sees scrubbed imports, NEVER legacy unscrubbed.
    let mut owner_req = subscribe("env-a", 1);
    owner_req.collection = "transcript".into();
    owner_req.after_cursor = Some(0);
    let local = ConnCtx::from_peer_transport(crate::PeerTransport::InProcess);
    let (_owner_tx, mut owner_frames) = open_stream(&daemon, Actor::owner(), local, owner_req);
    let owner_threads: Vec<String> = collect_until_caught_up(&mut owner_frames)
        .await
        .into_iter()
        .map(|item| item.thread_id)
        .collect();
    assert!(
        owner_threads.iter().all(|t| t != "import-legacy"),
        "owner replay must never emit unscrubbed legacy import rows: {owner_threads:?}"
    );
    assert!(owner_threads.iter().any(|t| t == "import-imp-alice"));
    assert!(owner_threads.iter().any(|t| t == "import-imp-phone"));

    // 4. Relayed read: transport actor is unrelated, verified proof carries principal-bob.
    let relayed_ctx = ConnCtx {
        locality: Locality::Remote,
        transport: Transport::CoordNoise,
        binding: ChannelBinding::Noise([7; 32]),
        mesh_peer: Some(crate::mesh::MeshPeer {
            env_id: "env-b".into(),
            noise_static: [7; 32],
        }),
        device_static: None,
    };
    let challenge = crate::mesh::read_auth::issue_read_challenge(
        &daemon,
        &relayed_ctx,
        v1::IssueReadChallengeRequest {
            device_id: "bob-phone".into(),
            destination_env_id: "env-a".into(),
        },
    )
    .await
    .expect("issue relayed challenge")
    .challenge
    .expect("challenge body");
    let nonce = challenge.nonce;
    let mut relayed_req = subscribe("env-a", 1);
    relayed_req.collection = "transcript".into();
    relayed_req.after_cursor = Some(0);
    let sha256 = subscribe_sha256(&relayed_req);
    let scope = subscribe_request_scope_digest(&relayed_req);
    let binding = canon::h_cd(DestinationBinding::DestChallenge(&nonce));
    let (issued_at_ms, expires_at_ms) = (T0 as u64, T0 as u64 + 60_000);
    let message = canon::device_read_proof(&canon::DeviceReadProofFields {
        device_id: "bob-phone",
        principal_id: "principal-bob",
        destination_env_id: "env-a",
        method: SYNC_EVENTS_METHOD,
        request_sha256: &sha256,
        subscription_id: Some("i"),
        interest_scope_digest: &scope,
        channel_binding_hash: &binding,
        read_nonce: &nonce,
        issued_at_ms,
        expires_at_ms,
    });
    relayed_req.read_proof = Some(v1::DeviceReadProof {
        device_id: "bob-phone".into(),
        principal_id: "principal-bob".into(),
        destination_env_id: "env-a".into(),
        subscription_id: Some("i".into()),
        interest_scope_digest: scope.to_vec(),
        channel_binding_hash: binding.to_vec(),
        read_nonce: nonce,
        issued_at: canon::timestamp_from_ms(issued_at_ms).ok(),
        expires_at: canon::timestamp_from_ms(expires_at_ms).ok(),
        device_ed25519_sig: canon::sign(&bob_key, &message).to_vec(),
        method: SYNC_EVENTS_METHOD.into(),
        request_sha256: sha256.to_vec(),
    });
    let (_relayed_tx, mut relayed_frames) = open_stream(
        &daemon,
        Actor::device("owner", "relay-gateway"),
        relayed_ctx,
        relayed_req,
    );
    let relayed_threads: Vec<String> = collect_until_caught_up(&mut relayed_frames)
        .await
        .into_iter()
        .map(|item| item.thread_id)
        .collect();
    assert_eq!(
        relayed_threads,
        vec!["import-imp-bob".to_owned(), "thread-1".to_owned()],
        "relayed SyncEvents must enforce visibility using the verified proof principal"
    );
}
