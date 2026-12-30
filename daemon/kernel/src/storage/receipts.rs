//! Durable receipts: command digests, exact owner epochs and idempotent replay.

use akort_proto::v1;
use prost::Message;
use rusqlite::{Connection, OptionalExtension, params};

use super::writer::CommandEnvelope;
use crate::error::{DaemonError, issue};

pub fn command_digest(method: &str, request: &[u8]) -> Vec<u8> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(method.as_bytes());
    hasher.update([0x00]);
    hasher.update(request);
    hasher.finalize().to_vec()
}

pub(super) fn request_owner_epoch(target: Option<&v1::Target>) -> u64 {
    target.map(|t| t.owner_epoch).unwrap_or(0)
}

fn stored_owner_epoch(owner_epoch: &str) -> Result<u64, DaemonError> {
    owner_epoch
        .parse::<u64>()
        .map_err(|_| DaemonError::Invalid(format!("invalid owner_epoch: {owner_epoch:?}")))
}

fn rejected_receipt(envelope: &CommandEnvelope, rejection: crate::error::Rejection) -> v1::Receipt {
    let revision = rejection.issue().current_revision.unwrap_or_default();
    v1::Receipt {
        client_request_id: envelope.request_id.clone(),
        target: envelope.target.clone(),
        phase: Some(v1::ReceiptPhase::Rejected as i32),
        revision,
        issue: Some(rejection.into_issue()),
        ..Default::default()
    }
}

pub(super) fn replay_receipt(
    conn: &Connection,
    env: &str,
    envelope: &CommandEnvelope,
) -> Result<Option<v1::Receipt>, DaemonError> {
    let row: Option<(Vec<u8>, String, Vec<u8>)> = conn
        .query_row(
            "SELECT receipt, owner_epoch, command_digest FROM receipts
             WHERE actor = ?1 AND device_id = ?2 AND environment_id = ?3 AND client_request_id = ?4",
            params![envelope.actor, envelope.device, env, envelope.request_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((receipt, owner_epoch, stored_digest)) = row else {
        return Ok(None);
    };
    let stored_epoch = stored_owner_epoch(&owner_epoch)?;
    if request_owner_epoch(envelope.target.as_ref()) != stored_epoch {
        return Ok(Some(rejected_receipt(
            envelope,
            crate::error::revision_conflict(stored_epoch),
        )));
    }
    if stored_digest != command_digest(envelope.method, &envelope.request) {
        return Ok(Some(rejected_receipt(
            envelope,
            issue(v1::IssueCode::IdempotencyConflict),
        )));
    }
    Ok(Some(v1::Receipt::decode(receipt.as_slice())?))
}

pub fn lookup_receipt(
    conn: &Connection,
    actor: &str,
    device_id: &str,
    env: &str,
    request_id: &str,
) -> Result<Option<v1::Receipt>, DaemonError> {
    let body: Option<Vec<u8>> = conn
        .query_row(
            "SELECT receipt FROM receipts WHERE actor = ?1 AND device_id = ?2 AND environment_id = ?3 AND client_request_id = ?4",
            params![actor, device_id, env, request_id],
            |row| row.get(0),
        )
        .optional()?;
    body.map(|body| v1::Receipt::decode(body.as_slice()).map_err(DaemonError::from))
        .transpose()
}
