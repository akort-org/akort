use super::*;

const PEER_ENV: &str = "env-peer";

const PEER: &str = "peer:env-peer";

struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn legacy_transfer_receipt(tx: &mut Tx, id: &str, message_id: &str) {
    let receipt = v1::HostReceipt {
        r#ref: Some(tx.make_ref("host_receipts", id, 1)),
        origin_environment_id: PEER_ENV.into(),
        message_id: message_id.into(),
        payload_sha256: Vec::new(),
        receipt: Some(v1::Receipt {
            client_request_id: message_id.into(),
            phase: Some(v1::ReceiptPhase::Completed as i32),
            revision: 1,
            ..Default::default()
        }),
    };
    tx.put(receipt);
}

fn signed_delivery(
    key: &ed25519_dalek::SigningKey,
    here: &str,
    message_id: &str,
    payload: Vec<u8>,
) -> v1::DeliverPeerMessageRequest {
    let sent_at_ms = 1_700_000_000_000;
    let signature = akort_mesh::canon::sign(
        key,
        &akort_mesh::canon::peer_envelope(&akort_mesh::canon::PeerEnvelopeFields {
            origin_env_id: PEER_ENV,
            destination_env_id: here,
            message_id,
            sent_at_ms,
            payload: &payload,
        }),
    );
    v1::DeliverPeerMessageRequest {
        origin_id: PEER_ENV.into(),
        message_id: message_id.into(),
        payload_ref: Some(v1::Ref {
            kind: "peer_payloads".into(),
            id: message_id.into(),
            ..Default::default()
        }),
        envelope: Some(v1::PeerEnvelope {
            origin_env_id: PEER_ENV.into(),
            destination_env_id: here.into(),
            message_id: message_id.into(),
            sent_at: akort_mesh::canon::timestamp_from_ms(sent_at_ms).ok(),
            payload,
            origin_ed25519_sig: signature.to_vec(),
        }),
        ..Default::default()
    }
}

fn peer_pin(key: &ed25519_dalek::SigningKey) -> crate::mesh::PeerPin {
    crate::mesh::PeerPin {
        env_id: PEER_ENV.into(),
        ed25519_pub: key.verifying_key().to_bytes(),
        noise_x25519_pub: [5; 32],
        sealing_x25519_pub: [6; 32],
        revoked: false,
    }
}

fn cancel_ack(dispatch_id: &str) -> Vec<u8> {
    prost::Message::encode_to_vec(&v1::PeerPayload {
        kind: Some(v1::peer_payload::Kind::CancelAck(v1::CancelAck {
            dispatch_id: dispatch_id.into(),
            dispatch_fence: 1,
            exit_proven: true,
            owner_epoch: 1,
            ..Default::default()
        })),
    })
}

fn dispatch_state(tx: &Tx, dispatch_id: &str) -> String {
    tx.sql()
        .query_row(
            "SELECT state FROM remote_dispatches WHERE dispatch_id = ?1",
            params![dispatch_id],
            |row| row.get(0),
        )
        .expect("dispatch row")
}

/// CancelAck applies inside the inbox writer tx: once on first delivery, never on replay,
/// and a failed apply leaves no receipt behind.
#[tokio::test]
async fn a_delivered_cancel_ack_applies_once_and_a_failed_apply_writes_no_receipt() {
    let dir = TempDir(
        std::env::temp_dir().join(format!("akort-remote-cancel-ack-{}", std::process::id())),
    );
    let daemon = crate::AkortDaemon::open(crate::DaemonConfig::new(&dir.0)).expect("open");
    let key = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
    let here = daemon.environment_id().to_owned();
    let pin = peer_pin(&key);
    daemon
        .host(move |tx| {
            crate::mesh::pin_peer(tx, &pin, 0)?;
            tx.sql()
                .execute(
                    "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id,
                           peer_env_id, owner_epoch, dispatch_fence, base_sha, dispatched_sha,
                           lease_expires_at, state, cancel_requested, updated_cursor)
                         VALUES ('d1', 'm1', 'l1', 'a1', ?1, 1, 1, 'base', 'tip', 0,
                           'running', 0, 0)",
                    params![PEER_ENV],
                )
                .map_err(|_| invalid())?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed");

    let deliver = |request: v1::DeliverPeerMessageRequest| {
        daemon.host(move |tx| {
            tx.actor = PEER;
            tx.device = PEER;
            deliver_peer_message(tx, &request)?;
            Ok(dispatch_state(tx, "d1"))
        })
    };
    let ack = signed_delivery(&key, &here, "m-ack", cancel_ack("d1"));
    let state = deliver(ack.clone()).await.expect("host").expect("deliver");
    assert_eq!(
        state, "failed",
        "an exit-proven ack on an uncancelled running dispatch fails it, in the inbox tx"
    );
    let state = deliver(ack.clone()).await.expect("host").expect("replay");
    assert_eq!(state, "failed", "a replay leaves the state unchanged");

    // Undo the effect by hand: a replay that re-applied would move it again.
    daemon
        .host(|tx| {
            tx.sql()
                .execute(
                    "UPDATE remote_dispatches SET state = 'running' WHERE dispatch_id = 'd1'",
                    [],
                )
                .map_err(|_| invalid())?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("reset");
    let state = deliver(ack).await.expect("host").expect("replay");
    assert_eq!(state, "running", "a replay never re-applies");

    let orphan = signed_delivery(&key, &here, "m-orphan", cancel_ack("d-missing"));
    let failed = deliver(orphan).await.expect("host");
    assert_eq!(failed, Err(issue(IssueCode::NotFound)));
    let key_id = peer_message_key(PEER_ENV, "m-orphan");
    let written = daemon
        .host(move |tx| Ok(tx.get::<v1::HostReceipt>(&key_id).is_some()))
        .await
        .expect("host")
        .expect("read");
    assert!(!written, "a failed apply rolls the receipt back");
    daemon.shutdown();
}

/// A pre-seam delivery row, exactly as HEAD^ wrote it: colon key, Completed, no digest.
#[tokio::test]
async fn a_pre_seam_colon_keyed_delivery_is_a_conflict_never_a_replay() {
    let dir =
        TempDir(std::env::temp_dir().join(format!("akort-remote-preseam-{}", std::process::id())));
    let daemon = crate::AkortDaemon::open(crate::DaemonConfig::new(&dir.0)).expect("open");
    let key = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
    let here = daemon.environment_id().to_owned();
    let message_id = "m-legacy";
    let request = signed_delivery(
        &key,
        &here,
        message_id,
        prost::Message::encode_to_vec(&v1::PeerPayload::default()),
    );
    let pin = peer_pin(&key);
    let hashed = peer_message_key(PEER_ENV, message_id);
    let (outcome, legacy_after, hashed_written) = daemon
        .host(move |tx| {
            crate::mesh::pin_peer(tx, &pin, 0)?;
            let id = format!("{PEER_ENV}:{message_id}");
            let legacy = v1::HostReceipt {
                r#ref: Some(tx.make_ref("host_receipts", &id, 1)),
                origin_environment_id: PEER_ENV.into(),
                message_id: message_id.into(),
                receipt: Some(v1::Receipt {
                    client_request_id: message_id.into(),
                    phase: Some(v1::ReceiptPhase::Completed as i32),
                    revision: 1,
                    result: request.payload_ref.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            tx.put(legacy.clone());
            tx.actor = PEER;
            tx.device = PEER;
            let outcome = deliver_peer_message(tx, &request).map(|_| ());
            Ok((
                outcome,
                tx.get::<v1::HostReceipt>(&id).cloned() == Some(legacy),
                tx.get::<v1::HostReceipt>(&hashed).is_some(),
            ))
        })
        .await
        .expect("host")
        .expect("tx");
    assert_eq!(outcome, Err(issue(IssueCode::IdempotencyConflict)));
    assert!(legacy_after, "the legacy row is left untouched");
    assert!(!hashed_written, "no new receipt, so nothing is re-applied");
    daemon.shutdown();
}

/// Dismissal proof for the legacy-transfer collision: a legacy `transfer:` HostReceipt has an
/// empty digest and a `:`-delimited id, while peer keys are hex; even a planted empty-digest row
/// at the peer key is a conflict, never a replay.
#[tokio::test]
async fn peer_delivery_never_replays_a_legacy_transfer_receipt() {
    let dir =
        TempDir(std::env::temp_dir().join(format!("akort-remote-legacy-{}", std::process::id())));
    let daemon = crate::AkortDaemon::open(crate::DaemonConfig::new(&dir.0)).expect("open");
    let key = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
    let here = daemon.environment_id().to_owned();
    let message_id = "transfer:h1";
    let legacy_id = format!("{PEER_ENV}:transfer:h1");
    let peer_key = peer_message_key(PEER_ENV, message_id);
    assert_ne!(peer_key, legacy_id);
    assert!(
        peer_key.bytes().all(|b| b.is_ascii_hexdigit()),
        "peer keys are hex, so no `:`-delimited legacy id can equal one"
    );

    let payload = prost::Message::encode_to_vec(&v1::PeerPayload::default());
    let sent_at_ms = 1_700_000_000_000;
    let signature = akort_mesh::canon::sign(
        &key,
        &akort_mesh::canon::peer_envelope(&akort_mesh::canon::PeerEnvelopeFields {
            origin_env_id: PEER_ENV,
            destination_env_id: &here,
            message_id,
            sent_at_ms,
            payload: &payload,
        }),
    );
    let request = v1::DeliverPeerMessageRequest {
        origin_id: PEER_ENV.into(),
        message_id: message_id.into(),
        payload_ref: Some(v1::Ref {
            kind: "peer_payloads".into(),
            id: message_id.into(),
            ..Default::default()
        }),
        envelope: Some(v1::PeerEnvelope {
            origin_env_id: PEER_ENV.into(),
            destination_env_id: here,
            message_id: message_id.into(),
            sent_at: akort_mesh::canon::timestamp_from_ms(sent_at_ms).ok(),
            payload,
            origin_ed25519_sig: signature.to_vec(),
        }),
        ..Default::default()
    };
    let pin = crate::mesh::PeerPin {
        env_id: PEER_ENV.into(),
        ed25519_pub: key.verifying_key().to_bytes(),
        noise_x25519_pub: [5; 32],
        sealing_x25519_pub: [6; 32],
        revoked: false,
    };
    let outcome = daemon
        .host(move |tx| {
            crate::mesh::pin_peer(tx, &pin, 0)?;
            legacy_transfer_receipt(tx, &legacy_id, message_id);
            tx.actor = PEER;
            tx.device = PEER;
            let beside_legacy = deliver_peer_message(tx, &request).map(|_| ());
            let no_new_row = tx.get::<v1::HostReceipt>(&peer_key).is_none();
            legacy_transfer_receipt(tx, &peer_key, message_id);
            let on_planted = deliver_peer_message(tx, &request).map(|_| ());
            Ok((beside_legacy, on_planted, no_new_row))
        })
        .await
        .expect("host")
        .expect("tx");
    assert_eq!(
        outcome.0,
        Err(issue(IssueCode::IdempotencyConflict)),
        "a legacy colon-keyed row is a conflict, never a replay"
    );
    assert_eq!(
        outcome.1,
        Err(issue(IssueCode::IdempotencyConflict)),
        "an empty-digest row at the peer key is a conflict, not a replay"
    );
    assert!(
        outcome.2,
        "the conflicting legacy retry wrote no new receipt"
    );
    daemon.shutdown();
}

/// A signed payload that is not a `PeerPayload` is refused before the inbox write, so no row is stuck Accepted.
#[tokio::test]
async fn a_signed_undecodable_payload_is_refused_without_an_inbox_row() {
    let dir =
        TempDir(std::env::temp_dir().join(format!("akort-remote-garbage-{}", std::process::id())));
    let daemon = crate::AkortDaemon::open(crate::DaemonConfig::new(&dir.0)).expect("open");
    let key = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
    let here = daemon.environment_id().to_owned();
    let message_id = "m-garbage";
    let payload = b"peer-payload".to_vec();
    assert!(<v1::PeerPayload as prost::Message>::decode(payload.as_slice()).is_err());
    let sent_at_ms = 1_700_000_000_000;
    let signature = akort_mesh::canon::sign(
        &key,
        &akort_mesh::canon::peer_envelope(&akort_mesh::canon::PeerEnvelopeFields {
            origin_env_id: PEER_ENV,
            destination_env_id: &here,
            message_id,
            sent_at_ms,
            payload: &payload,
        }),
    );
    let request = v1::DeliverPeerMessageRequest {
        origin_id: PEER_ENV.into(),
        message_id: message_id.into(),
        payload_ref: Some(v1::Ref {
            kind: "peer_payloads".into(),
            id: message_id.into(),
            ..Default::default()
        }),
        envelope: Some(v1::PeerEnvelope {
            origin_env_id: PEER_ENV.into(),
            destination_env_id: here,
            message_id: message_id.into(),
            sent_at: akort_mesh::canon::timestamp_from_ms(sent_at_ms).ok(),
            payload,
            origin_ed25519_sig: signature.to_vec(),
        }),
        ..Default::default()
    };
    let pin = crate::mesh::PeerPin {
        env_id: PEER_ENV.into(),
        ed25519_pub: key.verifying_key().to_bytes(),
        noise_x25519_pub: [5; 32],
        sealing_x25519_pub: [6; 32],
        revoked: false,
    };
    let key_id = peer_message_key(PEER_ENV, message_id);
    let (outcome, row) = daemon
        .host(move |tx| {
            crate::mesh::pin_peer(tx, &pin, 0)?;
            tx.actor = PEER;
            tx.device = PEER;
            let outcome = deliver_peer_message(tx, &request).map(|_| ());
            Ok((outcome, tx.get::<v1::HostReceipt>(&key_id).is_some()))
        })
        .await
        .expect("host")
        .expect("tx");
    assert_eq!(outcome, Err(invalid()));
    assert!(!row, "no inbox row for an undecodable payload");
    daemon.shutdown();
}
