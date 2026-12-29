//! `DeliverPeerMessage`: one application per message, over TLS and over the relay.

use super::*;
use crate::mesh::failpoint::Point;
use crate::mesh::peer_router::{deliver, peer_session, send_peer_message, signed_delivery};
use crate::mesh::{MeshEffect, credentials};
use crate::mesh_rpc::coord_test_support::{RelayPair, relay_pair};

fn host_receipts(daemon: &AkortDaemon) -> usize {
    daemon.read(|state| state.rows::<v1::HostReceipt>().len())
}

/// Delivery-mechanics payload with no effect: a dispatch kind would need a seeded dispatch,
/// since `remote::deliver_peer_message` now applies it in the inbox tx.
fn payload() -> v1::PeerPayload {
    v1::PeerPayload::default()
}

/// `b` tracks account `acct` owned by `a` at epoch 1; the message moves it to `env-c` at epoch 2.
async fn owner_changed(a: &AkortDaemon, b: &AkortDaemon) -> v1::PeerPayload {
    b.mesh()
        .install_credentials(Arc::new(credentials::LeaseStore::new(None)))
        .ok();
    b.host(|tx| {
        tx.sql()
            .execute(
                "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, updated_at_ms)
                 VALUES ('acct', 'env-a', 1, 0)",
                [],
            )
            .expect("account");
        Ok(())
    })
    .await
    .expect("host")
    .expect("account");
    let digest = [0; 32];
    let fields = canon::PurgeProofFields {
        version: 1,
        transfer_id: "t1",
        account: "acct",
        old_owner_env: "env-a",
        successor_env: "env-c",
        old_epoch: 1,
        new_epoch: 2,
        purged_at_ms: 0,
        tombstone_digest: &digest,
    };
    let signed = canon::purge_proof(&fields).expect("canonical");
    let keys = a.mesh().host_keys().expect("keys");
    let proof = v1::PurgeProof {
        version: 1,
        transfer_id: "t1".into(),
        account: "acct".into(),
        old_owner_env: "env-a".into(),
        successor_env: "env-c".into(),
        old_epoch: 1,
        new_epoch: 2,
        purged_at_ms: 0,
        tombstone_digest: digest.to_vec(),
        signature: canon::sign(&keys.ed25519, &signed).to_vec(),
    };
    v1::PeerPayload {
        kind: Some(v1::peer_payload::Kind::OwnerChanged(
            v1::CredentialOwnerChanged {
                account: "acct".into(),
                new_epoch: 2,
                new_owner_env: "env-c".into(),
                proof: Some(proof),
            },
        )),
    }
}

async fn owner_epoch(daemon: &AkortDaemon) -> i64 {
    daemon
        .query_ledger(|sql| {
            Ok(
                sql.query_row("SELECT owner_epoch FROM credential_accounts", [], |row| {
                    row.get(0)
                })?,
            )
        })
        .await
        .expect("epoch")
}

#[tokio::test]
async fn owner_changed_applies_once_and_a_crash_after_the_inbox_heals_on_retry() {
    let (_da, _db, a, b) = served_pair().await;
    let change = owner_changed(&a, &b).await;
    let id = "owner_changed:acct:2";
    let signed = signed_delivery(&a, "env-b", id, &change).expect("sign");
    b.mesh().failpoints().crash(Point::PeerMessageAfterInbox);
    let crashed = deliver(&a, "env-b", signed.clone()).await;
    assert!(crashed.is_err(), "no receipt before the apply");
    let pending = host_receipt(&b, id).expect("inbox row committed");
    assert_eq!(phase(&pending), v1::ReceiptPhase::Accepted);
    assert_eq!((host_receipts(&b), owner_epoch(&b).await), (1, 1));

    let same_bytes = deliver(&a, "env-b", signed.clone())
        .await
        .expect("byte-identical retry applies");
    assert_eq!(owner_epoch(&b).await, 2);
    let inbox = host_receipt(&b, id).expect("completed row");
    assert_eq!(phase(&inbox), v1::ReceiptPhase::Completed);
    assert_eq!(inbox.r#ref, pending.r#ref);
    let again = deliver(&a, "env-b", signed)
        .await
        .expect("byte-identical replay");
    let resigned = send_peer_message(&a, "env-b", id, change)
        .await
        .expect("re-signed retry");
    for receipt in [&same_bytes, &again, &resigned] {
        assert_eq!(receipt.result, inbox.r#ref, "the original HostReceipt ref");
    }
    assert_eq!(
        host_receipt(&b, id),
        Some(inbox.clone()),
        "entity untouched"
    );
    assert_eq!(
        (host_receipts(&b), owner_epoch(&b).await),
        (1, 2),
        "one application"
    );

    let conflict = send_peer_message(&a, "env-b", id, payload()).await;
    assert!(is_idempotency_conflict(&conflict), "{conflict:?}");
    assert_eq!(host_receipt(&b, id), Some(inbox));
    assert_eq!(owner_epoch(&b).await, 2);
}

fn host_receipt(daemon: &AkortDaemon, message_id: &str) -> Option<v1::HostReceipt> {
    daemon.read(|state| {
        state
            .rows::<v1::HostReceipt>()
            .values()
            .find(|row| row.origin_environment_id == "env-a" && row.message_id == message_id)
            .cloned()
    })
}

fn phase(row: &v1::HostReceipt) -> v1::ReceiptPhase {
    row.receipt
        .as_ref()
        .map_or(v1::ReceiptPhase::Accepted, |inner| inner.phase())
}

fn is_idempotency_conflict(result: &Result<v1::Receipt, Status>) -> bool {
    let code = v1::IssueCode::IdempotencyConflict;
    match result {
        Ok(receipt) => receipt.issue.as_ref().and_then(|issue| issue.code) == Some(code as i32),
        Err(status) => status.message().contains(code.as_str_name()),
    }
}

#[tokio::test]
async fn a_bad_owner_changed_withholds_the_receipt() {
    let (_da, _db, a, b) = served_pair().await;
    let mut payload = owner_changed(&a, &b).await;
    if let Some(v1::peer_payload::Kind::OwnerChanged(message)) = payload.kind.as_mut() {
        message.new_epoch = 3;
    }
    let err = send_peer_message(&a, "env-b", "owner_changed:acct:3", payload)
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err}");
    assert_eq!(owner_epoch(&b).await, 1);
}

#[tokio::test]
async fn peer_messages_apply_once_and_tampered_or_revoked_leave_no_row() {
    let (_da, _db, a, b) = served_pair().await;
    assert_eq!(
        send_peer_message(&a, "env-b", "", payload())
            .await
            .unwrap_err()
            .code(),
        tonic::Code::InvalidArgument
    );
    let signed = signed_delivery(&a, "env-b", "cancel_ack:d1:1", &payload()).expect("sign");
    let first = deliver(&a, "env-b", signed.clone()).await.expect("deliver");
    let same_bytes = deliver(&a, "env-b", signed)
        .await
        .expect("byte-identical retry");
    assert_eq!(
        first, same_bytes,
        "a byte-identical retry replays the same receipt"
    );
    let resigned = send_peer_message(&a, "env-b", "cancel_ack:d1:1", payload())
        .await
        .expect("re-signed retry");
    assert_eq!(
        first.result, resigned.result,
        "a re-signed retry lands on the same inbox row"
    );
    assert_eq!(host_receipts(&b), 1);

    let mut tampered = signed_delivery(&a, "env-b", "cancel_ack:d1:2", &payload()).expect("sign");
    if let Some(envelope) = tampered.envelope.as_mut() {
        envelope.payload.push(0);
    }
    assert!(deliver(&a, "env-b", tampered).await.is_err());
    assert_eq!(host_receipts(&b), 1);

    b.host(|tx| crate::mesh::revoke_peer_pin(tx, "env-a"))
        .await
        .expect("host")
        .expect("revoke");
    let refused = send_peer_message(&a, "env-b", "cancel_ack:d1:3", payload()).await;
    let refused = match refused {
        Err(status) if status.code() == tonic::Code::Unavailable => {
            send_peer_message(&a, "env-b", "cancel_ack:d1:3", payload()).await
        }
        other => other,
    };
    assert!(refused.is_err());
    assert_eq!(host_receipts(&b), 1);
}

#[tokio::test]
async fn a_crash_after_the_apply_and_before_complete_reapplies_once_and_completes() {
    let (_da, _db, a, b) = served_pair().await;
    let change = owner_changed(&a, &b).await;
    let id = "owner_changed:acct:2";
    b.mesh().failpoints().crash(Point::PeerMessageAfterInbox);
    assert!(
        send_peer_message(&a, "env-b", id, change.clone())
            .await
            .is_err()
    );
    let Some(v1::peer_payload::Kind::OwnerChanged(message)) = change.kind.clone() else {
        panic!("owner change");
    };
    credentials::apply_owner_changed(&b, "env-a", message)
        .await
        .expect("the effect landed before the crash");
    let pending = host_receipt(&b, id).expect("row");
    assert_eq!(
        (phase(&pending), owner_epoch(&b).await),
        (v1::ReceiptPhase::Accepted, 2)
    );

    let receipt = send_peer_message(&a, "env-b", id, change)
        .await
        .expect("retry re-applies (stale) and completes");
    assert_eq!(receipt.phase(), v1::ReceiptPhase::Completed);
    assert_eq!(receipt.result, pending.r#ref);
    let completed = host_receipt(&b, id).expect("row");
    assert_eq!(phase(&completed), v1::ReceiptPhase::Completed);
    assert_eq!((host_receipts(&b), owner_epoch(&b).await), (1, 2));
}

/// Two linked daemons whose only route to each other is the in-process relay.
async fn relayed_pair() -> (
    TempDir,
    TempDir,
    Arc<AkortDaemon>,
    Arc<AkortDaemon>,
    RelayPair,
) {
    let (dir_a, dir_b) = (TempDir::new("peer-router"), TempDir::new("peer-router"));
    let (a, b) = (open(&dir_a, "env-a"), open(&dir_b, "env-b"));
    link(&a, &b, None).await;
    link(&b, &a, None).await;
    let relay = relay_pair(&a, &b).await.expect("relay pair");
    (dir_a, dir_b, a, b, relay)
}

#[tokio::test]
async fn a_peer_message_over_the_relay_persists_and_completes() {
    let (_da, _db, a, b, _relay) = relayed_pair().await;
    let session = peer_session(&a, "env-b").await.expect("relay session");
    assert_eq!(session.ctx.transport, crate::mesh::Transport::CoordNoise);
    let receipt = send_peer_message(&a, "env-b", "cancel_ack:relay:1", payload())
        .await
        .expect("delivered over the relay");
    assert_eq!(receipt.phase(), v1::ReceiptPhase::Completed);
    assert_eq!(host_receipts(&b), 1);
    let again = peer_session(&a, "env-b").await.expect("cached");
    assert_eq!(
        again.ctx.binding, session.ctx.binding,
        "the relay session is cached"
    );
}

#[tokio::test]
async fn a_remotely_revoked_relay_peer_fails_promptly() {
    let refused_promptly = |err: &Status| {
        matches!(
            err.code(),
            tonic::Code::PermissionDenied | tonic::Code::Unavailable
        )
    };
    // B revokes A: A's next message and session fail promptly instead of looking live.
    let (_da, _db, a, b, _relay) = relayed_pair().await;
    send_peer_message(&a, "env-b", "cancel_ack:remote:1", payload())
        .await
        .expect("delivered");
    b.host(|tx| crate::mesh::revoke_peer_pin(tx, "env-a"))
        .await
        .expect("host")
        .expect("revoke");
    let started = std::time::Instant::now();
    let err = send_peer_message(&a, "env-b", "cancel_ack:remote:2", payload())
        .await
        .unwrap_err();
    assert!(refused_promptly(&err), "{err}");
    let err = peer_session(&a, "env-b").await.unwrap_err();
    assert!(refused_promptly(&err), "{err}");
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    assert_eq!(host_receipts(&b), 1);

    // An in-flight request: B's writer is held so its handler cannot answer, then B's pin
    // of A goes dead; B closes the session and A's request fails at once.
    let (_dc, _dd, a, b, _relay) = relayed_pair().await;
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let held = {
        let b = b.clone();
        tokio::spawn(async move {
            let _ = b
                .host(move |_tx| {
                    let _ = started_tx.send(());
                    let _ = release_rx.recv();
                    Ok(())
                })
                .await;
        })
    };
    started_rx.await.expect("writer held");
    let in_flight = {
        let a = a.clone();
        tokio::spawn(async move {
            send_peer_message(&a, "env-b", "cancel_ack:remote:3", payload()).await
        })
    };
    let started = std::time::Instant::now();
    b.mesh()
        .apply_for_test(MeshEffect::PeerRevoked("env-a".into()));
    let err = in_flight.await.expect("join").unwrap_err();
    assert!(refused_promptly(&err), "{err}");
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    let _ = release_tx.send(());
    held.await.expect("writer released");
}

#[tokio::test]
async fn a_locally_revoked_relay_peer_is_refused_before_any_dial() {
    let (_da, _db, a, b, _relay) = relayed_pair().await;
    send_peer_message(&a, "env-b", "cancel_ack:relay:1", payload())
        .await
        .expect("delivered");
    a.host(|tx| crate::mesh::revoke_peer_pin(tx, "env-b"))
        .await
        .expect("host")
        .expect("revoke");
    let err = send_peer_message(&a, "env-b", "cancel_ack:relay:2", payload())
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err}");
    let err = peer_session(&a, "env-b").await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err}");
    assert_eq!(host_receipts(&b), 1);
}
