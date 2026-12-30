//! The append-only schema migrations and the connection pragmas.

use akort_proto::v1;
use chrono::Utc;
use prost::Message;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::event_usage;
use super::receipts::{canonical_legacy_target, encode_owner_epoch_columns, request_owner_epoch};
use crate::clock::digest_hex;
use crate::error::DaemonError;
use crate::mesh::quarantine;
use crate::transcript::backfill::{self, FreeBytes};

/// Append-only migrations: never rewrite a shipped entry, add a new numbered file instead.
const MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("../../migrations/0001_initial.sql")),
    (2, include_str!("../../migrations/0002_staged_chunks.sql")),
    (
        3,
        include_str!("../../migrations/0003_outbox_targets_event_scope.sql"),
    ),
    (
        4,
        include_str!("../../migrations/0004_receipt_format_and_scrub.sql"),
    ),
    (
        5,
        include_str!("../../migrations/0005_mcp_gateway_and_handoff.sql"),
    ),
    (
        6,
        include_str!("../../migrations/0006_mesh_dispatch_and_creds.sql"),
    ),
    (
        7,
        include_str!("../../migrations/0007_usage_and_roi_telemetry.sql"),
    ),
    (
        8,
        include_str!("../../migrations/0008_lead_scope_and_project_docs.sql"),
    ),
    (9, include_str!("../../migrations/0009_mesh_runtime.sql")),
    (
        10,
        include_str!("../../migrations/0010_credential_fences.sql"),
    ),
    (11, include_str!("../../migrations/0011_peer_lane.sql")),
    (
        12,
        include_str!("../../migrations/0012_wave4_v1_completion.sql"),
    ),
    (
        13,
        include_str!("../../migrations/0013_wave4_hardening.sql"),
    ),
    (
        14,
        include_str!("../../migrations/0014_rowid_sentinel_legacy.sql"),
    ),
    (15, include_str!("../../migrations/0015_remediation_v1.sql")),
    (
        16,
        include_str!("../../migrations/0016_scheduled_tasks.sql"),
    ),
    (
        17,
        include_str!("../../migrations/0017_project_settings_and_multirepo.sql"),
    ),
    (
        18,
        include_str!("../../migrations/0018_commit_dag_outcomes.sql"),
    ),
    (
        19,
        include_str!("../../migrations/0019_speculative_pipelining.sql"),
    ),
    (
        20,
        include_str!("../../migrations/0020_transcript_items_and_retention.sql"),
    ),
    (
        21,
        include_str!("../../migrations/0021_windows_repo_root_paths.sql"),
    ),
    (22, include_str!("../../migrations/0022_body_codec.sql")),
];

/// The newest schema version this binary ships; a database recording anything newer fails closed.
pub const LATEST_SCHEMA_VERSION: i64 = MIGRATIONS[MIGRATIONS.len() - 1].0;

/// Above the distinct statements a connection cycles through, so hot ones are never prepared again.
pub(super) const STATEMENT_CACHE: usize = 128;

pub(super) fn configure(conn: &Connection) -> Result<(), DaemonError> {
    conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
    let mode: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(DaemonError::Invalid(format!(
            "SQLite refused WAL journal mode ({mode})"
        )));
    }
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(())
}

fn migrate_receipts_v6(tx: &rusqlite::Transaction<'_>) -> Result<(), DaemonError> {
    {
        let mut select = tx.prepare(
            "SELECT actor, environment_id, client_request_id, device_id, method, digest, request, receipt, committed_cursor, format_version
             FROM receipts
             ORDER BY rowid ASC",
        )?;
        let mut insert = tx.prepare(
            "INSERT INTO receipts_v6 (
                actor, environment_id, client_request_id, device_id, method, digest, request, receipt,
                committed_cursor, format_version, owner_epoch, owner_epoch_raw, command_digest, legacy_target_id,
                is_legacy_pre_0006, legacy_epoch_unset, provenance_unknown
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, NULL, ?13, 1, ?14, ?15)",
        )?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            let actor: String = row.get(0)?;
            let environment_id: String = row.get(1)?;
            let client_request_id: String = row.get(2)?;
            let raw_device_id: String = row.get(3)?;
            let method: String = row.get(4)?;
            let digest: String = row.get(5)?;
            let request: Vec<u8> = row.get(6)?;
            let receipt: Vec<u8> = row.get(7)?;
            let committed_cursor: i64 = row.get(8)?;
            let format_version: i64 = row.get(9)?;

            let decoded = v1::Receipt::decode(receipt.as_slice())?;
            let (device_id, provenance_unknown): (String, i64) = if raw_device_id.is_empty() {
                (String::new(), 1)
            } else {
                (raw_device_id, 0)
            };
            let stored_epoch = request_owner_epoch(decoded.target.as_ref());
            let (owner_epoch, owner_epoch_raw) = encode_owner_epoch_columns(stored_epoch);
            let legacy_epoch_unset = i64::from(stored_epoch == 0);
            let legacy_target_id = canonical_legacy_target(decoded.target.as_ref());
            insert.execute(params![
                actor,
                environment_id,
                client_request_id,
                device_id,
                method,
                digest,
                request,
                receipt,
                committed_cursor,
                format_version,
                owner_epoch,
                owner_epoch_raw,
                legacy_target_id,
                legacy_epoch_unset,
                provenance_unknown,
            ])?;
        }
    }

    tx.execute_batch(
        "DROP TABLE receipts;
         ALTER TABLE receipts_v6 RENAME TO receipts;
         CREATE INDEX receipts_unknown_prov_idx ON receipts (actor, environment_id, client_request_id) WHERE provenance_unknown = 1;",
    )?;
    Ok(())
}

/// F423: a sentinel-guarded table whose highest rowid is below -1 would allocate -1 next, so its top row moves to 0.
fn lift_legacy_negative_rowids(tx: &rusqlite::Transaction<'_>) -> Result<(), DaemonError> {
    let tables: Vec<String> = tx
        .prepare("SELECT tbl_name FROM sqlite_master WHERE type = 'trigger' AND name = tbl_name || '_rowid_not_sentinel' ORDER BY tbl_name")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    for table in tables {
        let top: Option<i64> = tx.query_row(
            &format!("SELECT max(_rowid_) FROM \"{table}\""),
            [],
            |row| row.get(0),
        )?;
        if !top.is_some_and(|top| top < -1) {
            continue;
        }
        let triggers: Vec<(String, String)> = tx
            .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND tbl_name = ?1 ORDER BY rowid")?
            .query_map(params![table], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (name, _) in &triggers {
            tx.execute_batch(&format!("DROP TRIGGER \"{name}\""))?;
        }
        tx.execute(
            &format!("UPDATE \"{table}\" SET _rowid_ = 0 WHERE _rowid_ = ?1"),
            params![top],
        )?;
        for (_, sql) in &triggers {
            tx.execute_batch(sql)?;
        }
    }
    Ok(())
}

pub(super) fn migrate(conn: &mut Connection) -> Result<(), DaemonError> {
    migrate_through(conn, i64::MAX)
}

/// Applies the shipped migrations up to `last_version`, so upgrade tests can build a real older database.
#[doc(hidden)]
pub fn migrate_through(conn: &mut Connection, last_version: i64) -> Result<(), DaemonError> {
    migrate_probed(conn, last_version, &quarantine::free_bytes)
}

/// [`migrate_through`] with the free-space probe the 0020 row move asks.
pub(crate) fn migrate_probed(
    conn: &mut Connection,
    last_version: i64,
    free_bytes: FreeBytes<'_>,
) -> Result<(), DaemonError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, checksum TEXT NOT NULL, applied_at TEXT NOT NULL)",
    )?;
    let newest_recorded: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |row| row.get(0),
    )?;
    if newest_recorded > LATEST_SCHEMA_VERSION {
        return Err(DaemonError::Invalid(format!(
            "database schema version {newest_recorded} is newer than this akortd supports ({LATEST_SCHEMA_VERSION}); refusing to open a forward-migrated database"
        )));
    }
    for (version, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= last_version) {
        let shipped = digest_hex(&[sql.as_bytes()]);
        let recorded: Option<String> = conn
            .query_row(
                "SELECT checksum FROM schema_migrations WHERE version = ?1",
                params![version],
                |row| row.get(0),
            )
            .optional()?;
        match recorded {
            Some(recorded) if recorded != shipped => {
                return Err(DaemonError::MigrationChecksum {
                    version: *version,
                    recorded,
                    shipped,
                });
            }
            Some(_) => {}
            None => {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute_batch(sql)?;
                if *version == 6 {
                    migrate_receipts_v6(&tx)?;
                }
                if *version == 14 {
                    lift_legacy_negative_rowids(&tx)?;
                }
                if *version == 20 {
                    backfill::run(&tx, free_bytes)?;
                    event_usage::start(&tx, Utc::now().timestamp_millis())?;
                }
                tx.execute(
                    "INSERT INTO schema_migrations (version, checksum, applied_at) VALUES (?1, ?2, ?3)",
                    params![version, shipped, Utc::now().to_rfc3339()],
                )?;
                tx.commit()?;
            }
        }
    }
    Ok(())
}
