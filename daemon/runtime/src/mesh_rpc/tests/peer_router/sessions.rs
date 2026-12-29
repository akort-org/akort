//! `peer_session` against a served daemon: the pinned dial, the rotation bootstrap and the connected hook.

use akort_rpc::v1::environment_service_client::EnvironmentServiceClient;

use super::*;
use crate::identity::PeerTransport;
use crate::mesh::pairing;
use crate::mesh::peer_router::{
    dial_target, on_peer_connected, peer_session, relay_forward, send_peer_message,
};

#[tokio::test]
async fn peer_session_reaches_a_real_daemon_over_tls_and_ik() {
    let (dir_a, dir_b) = (TempDir::new("peer-router"), TempDir::new("peer-router"));
    let (a, b) = (open(&dir_a, "env-a"), open(&dir_b, "env-b"));
    let address = serve(&b).await;
    link(&b, &a, None).await;
    link(&a, &b, Some(address)).await;

    let session = peer_session(&a, "env-b").await.expect("session");
    let pins = EnvironmentServiceClient::new(session.channel.clone())
        .get_host_pins(v1::GetHostPinsRequest {})
        .await
        .expect("relayed rpc")
        .into_inner()
        .pins
        .expect("pins");
    assert_eq!(pins.env_id, "env-b");
    let again = peer_session(&a, "env-b").await.expect("cached");
    assert_eq!(again.ctx.binding, session.ctx.binding);
}

#[tokio::test]
async fn relayed_forward_reaches_the_destination_checks() {
    let (_da, _db, a, _b) = served_pair().await;
    let envelope = v1::ForwardedCommandEnvelope {
        target_env_id: "env-b".into(),
        ..Default::default()
    };
    let err = relay_forward(&a, envelope).await.unwrap_err();
    assert_ne!(
        err.code(),
        tonic::Code::Unavailable,
        "relayed to env-b: {err}"
    );
    assert!(peer_session(&a, "env-b").await.is_ok());
}

#[tokio::test]
async fn a_route_pinned_dial_stores_the_peers_signed_rotation_record() {
    let (_da, _db, a, _b) = served_pair().await;
    assert_eq!(stored_rotation(&a).await, (0, None));
    peer_session(&a, "env-b").await.expect("session");
    let (seq, record) = stored_rotation(&a).await;
    assert!(seq >= 1 && record.is_some());
    dial_target(&a, "env-b")
        .await
        .expect("rotation-policy target");
}

#[tokio::test]
async fn a_rotated_leaf_recovers_through_the_signed_rotation_record() {
    let (dir_a, dir_b) = (TempDir::new("peer-router"), TempDir::new("peer-router"));
    let (a, b) = (open(&dir_a, "env-a"), open(&dir_b, "env-b"));
    let address = serve(&b).await;
    link(&b, &a, None).await;
    link_pinned(&a, &b, Some(address), [9; 32]).await;

    let session = peer_session(&a, "env-b")
        .await
        .expect("recovered through the record");
    EnvironmentServiceClient::new(session.channel)
        .get_host_pins(v1::GetHostPinsRequest {})
        .await
        .expect("pinned session works");
    assert!(stored_rotation(&a).await.0 >= 1);
}

fn resigned(b: &AkortDaemon, mut pins: v1::HostPins, seq: u64) -> v1::HostPins {
    let keys = b.mesh().host_keys().expect("keys");
    let record = pins.spki_rotation.as_mut().expect("record");
    record.rotation_seq = seq;
    record.origin_ed25519_sig =
        canon::sign(&keys.ed25519, &pairing::rotation_message(record)).to_vec();
    let message = pairing::host_pins_message(&pins).expect("message");
    pins.origin_ed25519_sig = canon::sign(&keys.ed25519, &message).to_vec();
    pins
}

#[tokio::test]
async fn forged_or_stale_host_pins_leave_the_pin_unchanged() {
    let (_da, _db, a, b) = served_pair().await;
    let ctx = ConnCtx::from_peer_transport(PeerTransport::InProcess);
    let pins = pairing::get_host_pins(&b, &ctx, v1::GetHostPinsRequest {})
        .await
        .expect("pins")
        .pins
        .expect("pins body");
    assert_eq!(
        store_host_pins(&a, "env-b", &resigned(&b, pins.clone(), 5))
            .await
            .expect("store"),
        5
    );
    let stored = stored_rotation(&a).await;

    let mut forged = resigned(&b, pins.clone(), 6);
    if let Some(record) = forged.spki_rotation.as_mut() {
        record.current_spki[0] ^= 1;
    }
    assert_eq!(
        store_host_pins(&a, "env-b", &forged)
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    let mut other_signer = resigned(&b, pins.clone(), 7);
    other_signer.origin_ed25519_sig = canon::sign(
        &a.mesh().host_keys().expect("keys").ed25519,
        &pairing::host_pins_message(&other_signer).expect("message"),
    )
    .to_vec();
    assert!(store_host_pins(&a, "env-b", &other_signer).await.is_err());
    let replayed = resigned(&b, pins.clone(), 5);
    assert_eq!(
        store_host_pins(&a, "env-b", &replayed)
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );
    let stale = resigned(&b, pins, 3);
    assert_eq!(
        store_host_pins(&a, "env-b", &stale)
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );
    assert_eq!(stored_rotation(&a).await, stored);
}

fn connected_events(daemon: &Arc<AkortDaemon>) -> tokio::sync::mpsc::UnboundedReceiver<String> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    on_peer_connected(
        daemon,
        Box::new(move |_, env_id| {
            let _ = tx.send(env_id.to_owned());
        }),
    );
    rx
}

#[tokio::test]
async fn dialed_and_accepted_sessions_fire_once_and_a_cache_hit_does_not() {
    let (_da, _db, a, b) = served_pair().await;
    on_peer_connected(&a, Box::new(|_, _| panic!("a panicking hook")));
    let mut dialed = connected_events(&a);
    let mut accepted = connected_events(&b);

    peer_session(&a, "env-b").await.expect("session");
    assert_eq!(dialed.recv().await.as_deref(), Some("env-b"));
    assert_eq!(accepted.recv().await.as_deref(), Some("env-a"));

    peer_session(&a, "env-b").await.expect("cache hit");
    tokio::task::yield_now().await;
    assert!(dialed.try_recv().is_err(), "a cache hit fires nothing");
    assert!(accepted.try_recv().is_err());

    send_peer_message(&a, "env-b", "cancel_ack:hook:1", v1::PeerPayload::default())
        .await
        .expect("the session survives a panicking hook");
}
