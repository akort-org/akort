//! Ledger metadata, schema version and the legacy credential scrub.

use std::path::Path;

use akort_proto::v1;
use prost::Message;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use super::receipts::{RECEIPT_FORMAT_VERSION, command_digest};
use super::tx::Tx;
use crate::clock::digest_hex;
use crate::error::{DaemonError, issue};

pub const CREDENTIAL_VERIFIER_VERSION: u32 = 1;

pub const CREDENTIAL_SCRUB_PENDING_KEY: &str = "credential_scrub_pending";

#[doc(hidden)]
pub fn read_meta(conn: &Connection, key: &str) -> Result<Option<String>, DaemonError> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |row| row.get(0),
    )
    .optional()
    .map_err(DaemonError::from)
}

#[doc(hidden)]
pub fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<(), DaemonError> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

pub(crate) fn compact_after_scrub_conn(conn: &Connection) -> Result<(), DaemonError> {
    conn.execute_batch("VACUUM;")?;
    checkpoint_truncate(conn)?;
    set_meta(conn, CREDENTIAL_SCRUB_PENDING_KEY, "0")?;
    Ok(())
}

/// Folds the whole WAL into the main file and truncates it, failing unless every frame was checkpointed.
pub(super) fn checkpoint_truncate(conn: &Connection) -> Result<(), DaemonError> {
    let (busy, log, checkpointed): (i64, i64, i64) =
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    if !wal_truncated(busy, log, checkpointed) {
        return Err(DaemonError::Invalid(format!(
            "wal_checkpoint(TRUNCATE) incomplete (busy={busy}, log={log}, checkpointed={checkpointed})"
        )));
    }
    Ok(())
}

/// A TRUNCATE checkpoint only succeeded when nothing blocked it and the WAL it reports is empty.
pub(super) fn wal_truncated(busy: i64, log: i64, checkpointed: i64) -> bool {
    busy == 0 && log == 0 && checkpointed == 0
}

/// The highest applied migration in the database at `db_path`, or 0 when it has no `schema_migrations` table.
pub fn schema_version(db_path: &Path) -> Result<u32, DaemonError> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    schema_version_conn(&conn)
}

#[doc(hidden)]
pub fn schema_version_conn(conn: &Connection) -> Result<u32, DaemonError> {
    let has_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(0);
    }
    let version: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |row| row.get(0),
    )?;
    u32::try_from(version)
        .map_err(|_| DaemonError::Invalid(format!("schema version {version} is out of range")))
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn redacted_verifier_hex(public_key: &str) -> Option<&str> {
    public_key
        .strip_prefix("sha256:")
        .filter(|hex| is_sha256_hex(hex))
}

fn legacy_sha256_hex(raw_key: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(raw_key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Idempotently scrubs unredacted pairing receipts and upgrades or invalidates legacy verifiers.
#[doc(hidden)]
pub fn scrub_legacy_pairing_credentials(tx: &mut Tx) -> Result<bool, crate::error::Rejection> {
    use std::collections::{BTreeMap, BTreeSet};

    struct PairingReceiptRow {
        actor: String,
        row_device_id: String,
        env: String,
        request_id: String,
        method: String,
        request_bytes: Vec<u8>,
        receipt_bytes: Vec<u8>,
        format_version: i64,
        is_legacy_pre_0006: i64,
    }

    let rows: Vec<PairingReceiptRow> = {
        let mut stmt = tx
            .sql
            .prepare(
                "SELECT actor, device_id, environment_id, client_request_id, method, request, receipt, format_version, is_legacy_pre_0006
                 FROM receipts
                 WHERE method IN ('PairDeviceRequest', 'BeginPairingRequest')
                 ORDER BY committed_cursor ASC",
            )
            .map_err(|_| issue(v1::IssueCode::Unsupported))?;
        let mapped = stmt
            .query_map([], |row| {
                Ok(PairingReceiptRow {
                    actor: row.get(0)?,
                    row_device_id: row.get(1)?,
                    env: row.get(2)?,
                    request_id: row.get(3)?,
                    method: row.get(4)?,
                    request_bytes: row.get(5)?,
                    receipt_bytes: row.get(6)?,
                    format_version: row.get(7)?,
                    is_legacy_pre_0006: row.get(8)?,
                })
            })
            .map_err(|_| issue(v1::IssueCode::Unsupported))?;
        mapped
            .collect::<Result<_, _>>()
            .map_err(|_| issue(v1::IssueCode::Unsupported))?
    };

    let mut scrubbed = false;
    let mut recovered: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut confirmed_canonical: BTreeMap<String, String> = BTreeMap::new();

    for PairingReceiptRow {
        actor,
        row_device_id,
        env,
        request_id,
        method,
        request_bytes,
        receipt_bytes,
        format_version,
        is_legacy_pre_0006,
    } in rows
    {
        let accepted = v1::Receipt::decode(receipt_bytes.as_slice())
            .map(|r| r.phase != Some(v1::ReceiptPhase::Rejected as i32))
            .unwrap_or(false);
        if format_version >= RECEIPT_FORMAT_VERSION {
            if method == "PairDeviceRequest"
                && accepted
                && let Ok(req) = v1::PairDeviceRequest::decode(request_bytes.as_slice())
                && let Some(identity) = req.identity.as_ref()
                && let Some(hex) = redacted_verifier_hex(&identity.public_key)
            {
                confirmed_canonical.insert(identity.device_id.clone(), hex.to_owned());
            }
            continue;
        }
        match method.as_str() {
            "PairDeviceRequest" => {
                let mut req = v1::PairDeviceRequest::decode(request_bytes.as_slice())
                    .map_err(|_| crate::error::invalid())?;
                let Some(identity) = req.identity.as_mut().filter(|i| !i.public_key.is_empty())
                else {
                    tx.sql
                        .execute(
                            "UPDATE receipts SET format_version = ?1
                             WHERE actor = ?2 AND device_id = ?3 AND environment_id = ?4 AND client_request_id = ?5",
                            params![
                                RECEIPT_FORMAT_VERSION,
                                actor,
                                row_device_id,
                                env,
                                request_id
                            ],
                        )
                        .map_err(|_| issue(v1::IssueCode::Unsupported))?;
                    continue;
                };
                let raw_key = identity.public_key.clone();
                let device_id = identity.device_id.clone();
                let stored_verifier = tx
                    .internal_ref()
                    .device_credentials
                    .get(&device_id)
                    .cloned();
                if let Some(hex) = redacted_verifier_hex(&raw_key)
                    && stored_verifier.as_deref() == Some(hex)
                {
                    tx.sql
                        .execute(
                            "UPDATE receipts SET format_version = ?1
                             WHERE actor = ?2 AND device_id = ?3 AND environment_id = ?4 AND client_request_id = ?5",
                            params![
                                RECEIPT_FORMAT_VERSION,
                                actor,
                                row_device_id,
                                env,
                                request_id
                            ],
                        )
                        .map_err(|_| issue(v1::IssueCode::Unsupported))?;
                    if accepted {
                        confirmed_canonical.insert(device_id, hex.to_owned());
                    }
                    continue;
                }
                let canonical = crate::daemon::credential_digest(&device_id, &raw_key);
                identity.public_key = format!("sha256:{canonical}");
                let redacted_bytes = req.encode_to_vec();
                let digest = digest_hex(&[method.as_bytes(), &redacted_bytes]);
                let updated_cmd_digest =
                    (is_legacy_pre_0006 == 0).then(|| command_digest(&method, &redacted_bytes));
                tx.sql
                    .execute(
                        "UPDATE receipts SET request = ?1, digest = ?2, format_version = ?3, command_digest = ?4
                         WHERE actor = ?5 AND device_id = ?6 AND environment_id = ?7 AND client_request_id = ?8",
                        params![
                            redacted_bytes,
                            digest,
                            RECEIPT_FORMAT_VERSION,
                            updated_cmd_digest,
                            actor,
                            row_device_id,
                            env,
                            request_id
                        ],
                    )
                    .map_err(|_| issue(v1::IssueCode::Unsupported))?;
                scrubbed = true;
                if accepted {
                    recovered.insert(device_id, (raw_key, canonical));
                }
            }
            "BeginPairingRequest" => {
                let mut req = v1::BeginPairingRequest::decode(request_bytes.as_slice())
                    .map_err(|_| crate::error::invalid())?;
                let Some(identity) = req.identity.as_mut().filter(|i| !i.public_key.is_empty())
                else {
                    tx.sql
                        .execute(
                            "UPDATE receipts SET format_version = ?1
                             WHERE actor = ?2 AND device_id = ?3 AND environment_id = ?4 AND client_request_id = ?5",
                            params![
                                RECEIPT_FORMAT_VERSION,
                                actor,
                                row_device_id,
                                env,
                                request_id
                            ],
                        )
                        .map_err(|_| issue(v1::IssueCode::Unsupported))?;
                    continue;
                };
                let stored_verifier = tx
                    .internal_ref()
                    .device_credentials
                    .get(&identity.device_id)
                    .cloned();
                if let Some(hex) = redacted_verifier_hex(&identity.public_key)
                    && stored_verifier.as_deref() == Some(hex)
                {
                    tx.sql
                        .execute(
                            "UPDATE receipts SET format_version = ?1
                             WHERE actor = ?2 AND device_id = ?3 AND environment_id = ?4 AND client_request_id = ?5",
                            params![
                                RECEIPT_FORMAT_VERSION,
                                actor,
                                row_device_id,
                                env,
                                request_id
                            ],
                        )
                        .map_err(|_| issue(v1::IssueCode::Unsupported))?;
                    continue;
                }
                let canonical =
                    crate::daemon::credential_digest(&identity.device_id, &identity.public_key);
                identity.public_key = format!("sha256:{canonical}");
                let redacted_bytes = req.encode_to_vec();
                let digest = digest_hex(&[method.as_bytes(), &redacted_bytes]);
                let updated_cmd_digest =
                    (is_legacy_pre_0006 == 0).then(|| command_digest(&method, &redacted_bytes));
                tx.sql
                    .execute(
                        "UPDATE receipts SET request = ?1, digest = ?2, format_version = ?3, command_digest = ?4
                         WHERE actor = ?5 AND device_id = ?6 AND environment_id = ?7 AND client_request_id = ?8",
                        params![
                            redacted_bytes,
                            digest,
                            RECEIPT_FORMAT_VERSION,
                            updated_cmd_digest,
                            actor,
                            row_device_id,
                            env,
                            request_id
                        ],
                    )
                    .map_err(|_| issue(v1::IssueCode::Unsupported))?;
                scrubbed = true;
            }
            _ => {}
        }
    }

    let mut upgraded: BTreeSet<String> = BTreeSet::new();
    for (device_id, (raw_key, canonical)) in &recovered {
        let stored = tx.internal_ref().device_credentials.get(device_id).cloned();
        let legacy = legacy_sha256_hex(raw_key);
        let upgrade_needed = match stored.as_deref() {
            Some(existing) if existing == canonical => {
                upgraded.insert(device_id.clone());
                if tx
                    .internal_ref()
                    .devices_requiring_repair
                    .contains(device_id)
                {
                    tx.internal().devices_requiring_repair.remove(device_id);
                }
                false
            }
            Some(existing) if existing == legacy || existing == raw_key => true,
            None => tx.get::<v1::Device>(device_id).is_some(),
            Some(_) => false,
        };
        if upgrade_needed {
            let internal = tx.internal();
            internal
                .device_credentials
                .insert(device_id.clone(), canonical.clone());
            internal.devices_requiring_repair.remove(device_id);
            upgraded.insert(device_id.clone());
            scrubbed = true;
        }
    }

    let legacy_schema = tx.internal_ref().credential_verifier_version < CREDENTIAL_VERIFIER_VERSION;
    let seeded_atlas = tx.internal_ref().seeded_atlas;
    let unrecoverable: Vec<String> = tx
        .internal_ref()
        .device_credentials
        .iter()
        .filter_map(|(device_id, stored)| {
            if upgraded.contains(device_id) {
                return None;
            }
            if !is_sha256_hex(stored) {
                return Some(device_id.clone());
            }
            if !legacy_schema {
                return None;
            }
            let confirmed_by_receipt = confirmed_canonical
                .get(device_id)
                .is_some_and(|hex| hex == stored);
            let confirmed_atlas = seeded_atlas
                && stored
                    == &crate::daemon::credential_digest(
                        device_id,
                        &format!("atlas-credential-{device_id}"),
                    );
            (!confirmed_by_receipt && !confirmed_atlas).then(|| device_id.clone())
        })
        .collect();

    for device_id in unrecoverable {
        let active_device = tx
            .get::<v1::Device>(&device_id)
            .is_some_and(|device| !device.revoked);
        let internal = tx.internal();
        internal.device_credentials.remove(&device_id);
        if active_device {
            internal.devices_requiring_repair.insert(device_id);
        }
        scrubbed = true;
    }

    if legacy_schema {
        let missing_creds: Vec<String> = tx
            .rows::<v1::Device>()
            .iter()
            .filter(|(id, device)| {
                !device.revoked && !tx.internal_ref().device_credentials.contains_key(*id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        let internal = tx.internal();
        for device_id in missing_creds {
            internal.devices_requiring_repair.insert(device_id);
        }
        internal.credential_verifier_version = CREDENTIAL_VERIFIER_VERSION;
    }

    if scrubbed {
        set_meta(tx.sql, CREDENTIAL_SCRUB_PENDING_KEY, "1")
            .map_err(|_| issue(v1::IssueCode::Unsupported))?;
    }

    Ok(scrubbed)
}
