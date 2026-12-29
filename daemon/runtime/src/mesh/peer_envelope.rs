//! Signed peer envelopes and the inbox rows they settle.

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{OptionalExtension, params};

use crate::error::{issue, not_found};
use crate::storage::{Accepted, Decision, Tx};

/// The full writer check: addressed to this host, plus [`verify_peer_envelope_signature`].
pub fn verify_peer_envelope(
    tx: &Tx,
    caller: &str,
    request: &v1::DeliverPeerMessageRequest,
) -> Result<(), crate::error::Rejection> {
    let addressed_here = request
        .envelope
        .as_ref()
        .is_some_and(|envelope| envelope.destination_env_id == tx.env);
    if !addressed_here {
        return Err(issue(IssueCode::PermissionDenied));
    }
    verify_peer_envelope_signature(tx.sql, caller, request)
}

/// `caller` is `peer:<origin>` and the envelope is signed by its live pin; policy runs this before receipt replay.
pub fn verify_peer_envelope_signature(
    sql: &rusqlite::Connection,
    caller: &str,
    request: &v1::DeliverPeerMessageRequest,
) -> Result<(), crate::error::Rejection> {
    let denied = || issue(IssueCode::PermissionDenied);
    let envelope = request.envelope.as_ref().ok_or_else(denied)?;
    let peer = format!(
        "{}{}",
        crate::mesh::PEER_DEVICE_PREFIX,
        envelope.origin_env_id
    );
    if caller != peer
        || envelope.origin_env_id != request.origin_id
        || envelope.message_id != request.message_id
    {
        return Err(denied());
    }
    let pinned: Vec<u8> = sql
        .query_row(
            "SELECT ed25519_pub FROM mesh_peer_pins WHERE env_id = ?1 AND revoked = 0",
            params![envelope.origin_env_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?
        .ok_or_else(denied)?;
    let sent_at_ms = envelope
        .sent_at
        .as_ref()
        .and_then(|sent_at| akort_mesh::canon::timestamp_ms(sent_at).ok())
        .ok_or_else(denied)?;
    let message = akort_mesh::canon::peer_envelope(&akort_mesh::canon::PeerEnvelopeFields {
        origin_env_id: &envelope.origin_env_id,
        destination_env_id: &envelope.destination_env_id,
        message_id: &envelope.message_id,
        sent_at_ms,
        payload: &envelope.payload,
    });
    akort_mesh::canon::verify(&pinned, &message, &envelope.origin_ed25519_sig).map_err(|_| denied())
}

/// The inbox key of `(origin_env_id, message_id)`: hex SHA-256 over the length-prefixed pair, so no two pairs collide.
pub fn peer_message_key(origin_env_id: &str, message_id: &str) -> String {
    let mut framed = Vec::with_capacity(16 + origin_env_id.len() + message_id.len());
    for part in [origin_env_id, message_id] {
        framed.extend_from_slice(&(part.len() as u64).to_le_bytes());
        framed.extend_from_slice(part.as_bytes());
    }
    hex::encode(akort_mesh::canon::sha256(&framed))
}

#[doc(hidden)]
pub fn peer_message_settled(receipt: &v1::HostReceipt) -> bool {
    receipt.receipt.as_ref().and_then(|inner| inner.phase)
        == Some(v1::ReceiptPhase::Completed as i32)
}

/// Marks an applied inbox row Completed under its original ref; idempotent once completed.
pub fn complete_peer_message(tx: &mut Tx, origin_env_id: &str, message_id: &str) -> Decision {
    let id = peer_message_key(origin_env_id, message_id);
    let mut receipt = tx
        .get::<v1::HostReceipt>(&id)
        .cloned()
        .ok_or_else(not_found)?;
    let result = receipt.r#ref.clone();
    if !peer_message_settled(&receipt) {
        if let Some(inner) = receipt.receipt.as_mut() {
            inner.phase = Some(v1::ReceiptPhase::Completed as i32);
        }
        tx.put(receipt);
    }
    Ok(Accepted::completed(1, result))
}
