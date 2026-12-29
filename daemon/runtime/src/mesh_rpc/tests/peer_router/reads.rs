//! `ForwardSignedRead` through the gateway and at the destination.

use super::*;
use crate::identity::Actor;
use crate::mesh::peer_router::execute_read;
use crate::mesh::read_auth::{GatewayRead, GatewayReadRequest, ReadAuthorized, ReadRequest};

#[tokio::test]
async fn gateway_route_denies_missing_rebound_replayed_and_revoked_proofs() {
    let (_da, _db, a, b, key, phone) = reader_pair().await;
    let denied = |result: Result<v1::ForwardSignedReadResponse, Status>| result.unwrap_err().code();

    let f = forwarded(&a, &b, &key, &phone, "phone", 31, now(&a)).await;
    let missing = v1::ForwardSignedReadRequest {
        gateway_read_proof: None,
        ..f.request.clone()
    };
    assert_eq!(
        denied(via_gateway(&a, f.device_hop.clone(), missing).await),
        tonic::Code::Unauthenticated
    );
    let other_connection = ConnCtx {
        binding: crate::mesh::ChannelBinding::Noise([32; 32]),
        ..f.device_hop.clone()
    };
    assert_eq!(
        denied(via_gateway(&a, other_connection, f.request.clone()).await),
        tonic::Code::PermissionDenied
    );
    let mut dest_bound = f.request.clone();
    dest_bound.gateway_read_proof = dest_bound.read_proof.clone();
    assert_eq!(
        denied(via_gateway(&a, f.device_hop.clone(), dest_bound).await),
        tonic::Code::PermissionDenied
    );

    via_gateway(&a, f.device_hop.clone(), f.request.clone())
        .await
        .expect("first use");
    let again = forwarded(&a, &b, &key, &phone, "phone", 31, now(&a)).await;
    let err = via_gateway(&a, again.device_hop, again.request)
        .await
        .unwrap_err();
    assert_eq!(err.message(), "read nonce already used");

    a.host(|tx| crate::mesh::revoke_device_key(tx, "phone"))
        .await
        .expect("host")
        .expect("revoke");
    let revoked = forwarded(&a, &b, &key, &phone, "phone", 33, now(&a)).await;
    let err = via_gateway(&a, revoked.device_hop, revoked.request)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err.code(),
            tonic::Code::PermissionDenied | tonic::Code::Unauthenticated
        ),
        "{err}"
    );
}

#[tokio::test]
async fn destination_route_denies_missing_rebound_replayed_expired_and_revoked_proofs() {
    let (_da, _db, a, b, key, phone) = reader_pair().await;
    let denied = |result: Result<v1::ForwardSignedReadResponse, Status>| result.unwrap_err().code();

    let f = forwarded(&a, &b, &key, &phone, "phone", 41, now(&a)).await;
    let missing = v1::ForwardSignedReadRequest {
        read_proof: None,
        ..f.request.clone()
    };
    assert_eq!(
        denied(via_destination(&a, missing).await),
        tonic::Code::Unauthenticated
    );

    let payload = f.request.request_payload.clone();
    let mut rebound = f.request.clone();
    let foreign = canon::h_cd(canon::DestinationBinding::NoiseHandshake(&[6; 32]));
    rebound.read_proof = Some(read_proof(
        &key,
        &phone,
        now(&a),
        foreign,
        &f.challenge,
        &payload,
    ));
    assert_eq!(
        denied(via_destination(&a, rebound).await),
        tonic::Code::PermissionDenied
    );

    via_destination(&a, f.request.clone())
        .await
        .expect("first use");
    let err = via_destination(&a, f.request).await.unwrap_err();
    assert_eq!(err.message(), "read challenge is unknown, used or expired");

    let stale = forwarded(&a, &b, &key, &phone, "phone", 42, now(&a) - 120_000).await;
    assert_eq!(
        denied(via_destination(&a, stale.request).await),
        tonic::Code::PermissionDenied
    );

    let live = forwarded(&a, &b, &key, &phone, "phone", 43, now(&a)).await;
    b.host(|tx| crate::mesh::revoke_device_key(tx, "phone"))
        .await
        .expect("host")
        .expect("revoke");
    assert_eq!(
        denied(via_destination(&a, live.request).await),
        tonic::Code::PermissionDenied
    );
}

#[tokio::test]
async fn relayed_read_runs_as_the_proving_device_and_enforces_receipt_ownership() {
    let (_da, _db, a, b) = served_pair().await;
    let (phone_key, phone) = device("phone", 3);
    let (tablet_key, tablet) = device("tablet", 13);
    for daemon in [&a, &b] {
        register(daemon, &phone).await;
        register(daemon, &tablet).await;
    }

    let response = forwarded_get_receipt(&a, &b, &phone_key, &phone, "phone", 21)
        .await
        .expect("relayed read");
    let lookup = v1::ReceiptLookup::decode(response.response_payload.as_slice()).expect("lookup");
    assert!(matches!(
        lookup.lookup,
        Some(v1::receipt_lookup::Lookup::Absent(_))
    ));
    let grant = response.cache_grant.expect("grant");
    assert_eq!(
        (grant.device_id.as_str(), grant.principal_id.as_str()),
        ("phone", "owner")
    );

    let err = forwarded_get_receipt(&a, &b, &tablet_key, &tablet, "phone", 22)
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err}");

    let forged = forwarded_get_receipt(&a, &b, &tablet_key, &phone, "phone", 23)
        .await
        .unwrap_err();
    assert_eq!(forged.code(), tonic::Code::PermissionDenied);
}

#[tokio::test]
async fn non_allowlisted_reads_fail_closed_at_the_destination() {
    let (_da, _db, _a, b) = served_pair().await;
    let (_, phone) = device("phone", 3);
    register(&b, &phone).await;
    let authorized = ReadAuthorized {
        device_id: "phone".into(),
        principal_id: "owner".into(),
        destination_env_id: "env-b".into(),
        interest_scope_digest: [0; 32],
        expires_at_ms: 0,
        authz_epoch: 0,
    };
    let err = execute_read(
        &authorized,
        "/akort.v1.MissionService/ListMissions",
        &[],
        |_, _| async { unreachable!("a refused method reads no receipt") },
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
}

async fn cached_rows(daemon: &AkortDaemon) -> i64 {
    daemon
        .query_ledger(|sql| {
            Ok(
                sql.query_row("SELECT COUNT(*) FROM peer_snapshot_cache", [], |row| {
                    row.get(0)
                })?,
            )
        })
        .await
        .expect("count")
}

/// A cache-only gateway read (no upstream proof) of `phone`'s receipt on `env-b`.
async fn cached_read(
    gateway: &Arc<AkortDaemon>,
    key: &SigningKey,
    phone: &crate::mesh::DeviceGrant,
    hop: u8,
) -> Result<GatewayRead, Status> {
    let query = v1::ReceiptQuery {
        environment_id: "env-b".into(),
        device_id: "phone".into(),
        client_request_id: "r1".into(),
    };
    let payload = query.encode_to_vec();
    let sha = canon::sha256(&payload);
    let scope = read_auth::receipt_scope_digest(&query);
    let binding = canon::h_cg(canon::GatewayBinding::NoiseHandshake(&[hop; 32]));
    let proof = read_proof(key, phone, now(gateway), binding, &[hop; 16], &payload);
    let request = GatewayReadRequest {
        gateway_read_proof: Some(&proof),
        read_proof: None,
        read: ReadRequest {
            method: GET_RECEIPT_METHOD,
            request_sha256: &sha,
            scope: Scope::Read,
            scope_digest: &scope,
        },
        live_tail: false,
    };
    read_auth::authorize_gateway_read(
        gateway,
        &device_hop(phone, hop),
        &Actor::device("owner", "phone"),
        request,
    )
    .await
}

#[tokio::test]
async fn a_relayed_read_caches_its_grant_which_is_reverified_after_restart_and_evicted_on_revoke() {
    let (dir_a, _db, a, b, key, phone) = reader_pair().await;
    assert_eq!(cached_rows(&a).await, 0);
    forwarded_get_receipt(&a, &b, &key, &phone, "phone", 101)
        .await
        .expect("relayed read");
    assert_eq!(cached_rows(&a).await, 1, "the verified grant is stored");

    a.shutdown();
    drop(a);
    let a = open(&dir_a, "env-a");
    let hit = cached_read(&a, &key, &phone, 102).await.expect("cache hit");
    let GatewayRead::Hit { grant, .. } = hit else {
        panic!("expected a hit after restart, got {hit:?}");
    };
    assert_eq!(
        (grant.device_id.as_str(), grant.principal_id.as_str()),
        ("phone", "owner")
    );

    a.host(|tx| {
        tx.sql()
            .execute(
                "UPDATE peer_snapshot_cache SET grant_signature = zeroblob(64)",
                [],
            )
            .expect("tamper");
        Ok(())
    })
    .await
    .expect("host")
    .expect("tamper");
    assert!(
        cached_read(&a, &key, &phone, 103).await.is_err(),
        "re-verified: a forged row is no hit"
    );

    forwarded_get_receipt(&a, &b, &key, &phone, "phone", 104)
        .await
        .expect("relayed read after restart");
    assert_eq!(cached_rows(&a).await, 1);
    a.host(|tx| crate::mesh::revoke_device_key(tx, "phone"))
        .await
        .expect("host")
        .expect("revoke");
    assert_eq!(cached_rows(&a).await, 0, "revoke evicts the cached grant");
}
