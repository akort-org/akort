//! Durable receipts: digests, owner-epoch columns and idempotent replay.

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

pub(super) fn encode_owner_epoch_columns(raw: u64) -> (i64, String) {
    (raw.clamp(1, i64::MAX as u64) as i64, raw.to_string())
}

fn stored_owner_epoch(
    owner_epoch: i64,
    owner_epoch_raw: Option<&str>,
    legacy_epoch_unset: i64,
) -> Result<u64, DaemonError> {
    if let Some(raw) = owner_epoch_raw {
        return raw
            .parse::<u64>()
            .map_err(|_| DaemonError::Invalid(format!("invalid owner_epoch_raw: {raw:?}")));
    }
    if legacy_epoch_unset != 0 {
        return Ok(0);
    }
    u64::try_from(owner_epoch)
        .map_err(|_| DaemonError::Invalid(format!("invalid owner_epoch: {owner_epoch}")))
}

pub fn canonical_legacy_target(target: Option<&v1::Target>) -> String {
    match target {
        None => "none".to_owned(),
        Some(target) => {
            let mut normalized = target.clone();
            normalized.owner_epoch = 0;
            format!("proto:{}", hex::encode(normalized.encode_to_vec()))
        }
    }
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
    let unknown_prov: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM receipts
             WHERE actor = ?1 AND environment_id = ?2 AND client_request_id = ?3 AND provenance_unknown = 1
             LIMIT 1",
            params![envelope.actor, env, envelope.request_id],
            |row| row.get(0),
        )
        .optional()?;
    if unknown_prov.is_some() {
        return Ok(Some(rejected_receipt(
            envelope,
            issue(v1::IssueCode::OwnershipUncertain),
        )));
    }

    struct ReceiptRow {
        method: String,
        digest: String,
        receipt: Vec<u8>,
        owner_epoch: i64,
        owner_epoch_raw: Option<String>,
        command_digest: Option<Vec<u8>>,
        legacy_target_id: Option<String>,
        is_legacy_pre_0006: i64,
        legacy_epoch_unset: i64,
        provenance_unknown: i64,
    }

    let row = conn
        .query_row(
            "SELECT method, digest, receipt, owner_epoch, owner_epoch_raw, command_digest, legacy_target_id, is_legacy_pre_0006, legacy_epoch_unset, provenance_unknown
             FROM receipts
             WHERE actor = ?1 AND device_id = ?2 AND environment_id = ?3 AND client_request_id = ?4",
            params![envelope.actor, envelope.device, env, envelope.request_id],
            |row| {
                Ok(ReceiptRow {
                    method: row.get(0)?,
                    digest: row.get(1)?,
                    receipt: row.get(2)?,
                    owner_epoch: row.get(3)?,
                    owner_epoch_raw: row.get(4)?,
                    command_digest: row.get(5)?,
                    legacy_target_id: row.get(6)?,
                    is_legacy_pre_0006: row.get(7)?,
                    legacy_epoch_unset: row.get(8)?,
                    provenance_unknown: row.get(9)?,
                })
            },
        )
        .optional()?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.provenance_unknown != 0 {
        return Ok(Some(rejected_receipt(
            envelope,
            issue(v1::IssueCode::OwnershipUncertain),
        )));
    }

    let stored_epoch = stored_owner_epoch(
        row.owner_epoch,
        row.owner_epoch_raw.as_deref(),
        row.legacy_epoch_unset,
    )?;
    let raw_req_epoch = request_owner_epoch(envelope.target.as_ref());

    if row.is_legacy_pre_0006 == 0 {
        if raw_req_epoch != stored_epoch {
            return Ok(Some(rejected_receipt(
                envelope,
                crate::error::revision_conflict(stored_epoch),
            )));
        }
        let expected = command_digest(envelope.method, &envelope.request);
        if row.command_digest.as_deref() != Some(expected.as_slice()) {
            return Ok(Some(rejected_receipt(
                envelope,
                issue(v1::IssueCode::IdempotencyConflict),
            )));
        }
        return Ok(Some(v1::Receipt::decode(row.receipt.as_slice())?));
    }

    let epoch_ok = raw_req_epoch == stored_epoch
        || (row.legacy_epoch_unset == 1 && (raw_req_epoch == 0 || raw_req_epoch == 1));
    if !epoch_ok {
        let conflict_epoch = if row.legacy_epoch_unset == 1 {
            1
        } else {
            stored_epoch
        };
        return Ok(Some(rejected_receipt(
            envelope,
            crate::error::revision_conflict(conflict_epoch),
        )));
    }
    let current_target = canonical_legacy_target(envelope.target.as_ref());
    let legacy_digest = crate::clock::digest_hex(&[envelope.method.as_bytes(), &envelope.request]);
    let digest_mismatch =
        !(row.legacy_epoch_unset == 1 && raw_req_epoch == 1) && row.digest != legacy_digest;
    if row.legacy_target_id.as_deref() != Some(current_target.as_str())
        || row.method != envelope.method
        || digest_mismatch
    {
        return Ok(Some(rejected_receipt(
            envelope,
            issue(v1::IssueCode::IdempotencyConflict),
        )));
    }
    Ok(Some(v1::Receipt::decode(row.receipt.as_slice())?))
}

pub const RECEIPT_FORMAT_VERSION: i64 = 1;

pub fn lookup_receipt(
    conn: &Connection,
    actor: &str,
    device_id: &str,
    env: &str,
    request_id: &str,
) -> Result<Option<v1::Receipt>, DaemonError> {
    let body: Option<Vec<u8>> = conn
        .query_row(
            "SELECT receipt FROM receipts WHERE actor = ?1 AND device_id = ?2 AND environment_id = ?3 AND client_request_id = ?4 AND provenance_unknown = 0",
            params![actor, device_id, env, request_id],
            |row| row.get(0),
        )
        .optional()?;
    body.map(|body| v1::Receipt::decode(body.as_slice()).map_err(DaemonError::from))
        .transpose()
}
