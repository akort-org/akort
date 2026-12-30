use akort_daemon::clock::digest_hex;
use akort_daemon::{AkortDaemon, v1};
use rusqlite::{Connection, params};

pub(crate) const ENV: &str = "env-upgrade";

pub(crate) const STUDIO: &str = "env-studio";

pub(crate) const STREAM_EPOCH: &str = "epoch-0004-fixture";

pub(crate) const MISSION_ID: &str = "mission-000001";

pub(crate) const PROJECT_ID: &str = "project-000001";

pub(crate) const AGENT_ROOT: &str = "agent-000001";

pub(crate) const AGENT_WORKER: &str = "agent-000002";

pub(crate) const PRINCIPAL_SHARED: &str = "principal-shared";

pub(crate) const DEVICE_A: &str = "device-a";

pub(crate) const DEVICE_B: &str = "device-b";

pub(crate) const MIGRATION_SQLS: &[(i64, &str)] = &[
    (
        1,
        include_str!("../../../kernel/migrations/0001_initial.sql"),
    ),
    (
        2,
        include_str!("../../../kernel/migrations/0002_staged_chunks.sql"),
    ),
    (
        3,
        include_str!("../../../kernel/migrations/0003_outbox_targets_event_scope.sql"),
    ),
    (
        4,
        include_str!("../../../kernel/migrations/0004_receipt_format_and_scrub.sql"),
    ),
    (
        5,
        include_str!("../../../kernel/migrations/0005_mcp_gateway_and_handoff.sql"),
    ),
    (
        6,
        include_str!("../../../kernel/migrations/0006_mesh_dispatch_and_creds.sql"),
    ),
    (
        7,
        include_str!("../../../kernel/migrations/0007_usage_and_roi_telemetry.sql"),
    ),
    (
        8,
        include_str!("../../../kernel/migrations/0008_lead_scope_and_project_docs.sql"),
    ),
    (
        9,
        include_str!("../../../kernel/migrations/0009_mesh_runtime.sql"),
    ),
    (
        10,
        include_str!("../../../kernel/migrations/0010_credential_fences.sql"),
    ),
    (
        11,
        include_str!("../../../kernel/migrations/0011_peer_lane.sql"),
    ),
    (
        12,
        include_str!("../../../kernel/migrations/0012_wave4_v1_completion.sql"),
    ),
    (
        13,
        include_str!("../../../kernel/migrations/0013_wave4_hardening.sql"),
    ),
    (
        14,
        include_str!("../../../kernel/migrations/0014_rowid_sentinel_legacy.sql"),
    ),
    (
        15,
        include_str!("../../../kernel/migrations/0015_remediation_v1.sql"),
    ),
    (
        16,
        include_str!("../../../kernel/migrations/0016_scheduled_tasks.sql"),
    ),
    (
        17,
        include_str!("../../../kernel/migrations/0017_project_settings_and_multirepo.sql"),
    ),
    (
        18,
        include_str!("../../../kernel/migrations/0018_commit_dag_outcomes.sql"),
    ),
    (
        19,
        include_str!("../../../kernel/migrations/0019_speculative_pipelining.sql"),
    ),
    (
        20,
        include_str!("../../../kernel/migrations/0020_transcript_items_and_retention.sql"),
    ),
    (
        21,
        include_str!("../../../kernel/migrations/0021_windows_repo_root_paths.sql"),
    ),
    (
        22,
        include_str!("../../../kernel/migrations/0022_body_codec.sql"),
    ),
];

pub(crate) fn queue_request(
    request_id: &str,
    device_id: &str,
    target: v1::Target,
    message_id: &str,
) -> v1::QueueRequest {
    v1::QueueRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: request_id.to_owned(),
            target: Some(target),
            expected_revision: 0,
            device_id: device_id.to_owned(),
        }),
        message_ref: Some(v1::Ref {
            kind: "messages".into(),
            id: message_id.to_owned(),
            ..Default::default()
        }),
    }
}

pub(crate) fn make_receipt(
    request_id: &str,
    target: v1::Target,
    queue_id: &str,
    cursor: u64,
) -> v1::Receipt {
    v1::Receipt {
        client_request_id: request_id.to_owned(),
        target: Some(target),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        revision: 1,
        committed_at: Some(v1::Cursor {
            environment_id: ENV.into(),
            stream_epoch: STREAM_EPOCH.into(),
            cursor,
        }),
        result: Some(v1::Ref {
            kind: "queue".into(),
            id: queue_id.to_owned(),
            revision: 1,
            environment_id: ENV.into(),
        }),
        issue: None,
    }
}

pub(crate) fn seed_0004_schema(conn: &Connection) {
    conn.pragma_update(None, "journal_mode", "WAL")
        .expect("wal");
    conn.pragma_update(None, "synchronous", "FULL")
        .expect("synchronous");
    conn.pragma_update(None, "foreign_keys", "ON")
        .expect("foreign_keys");
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, checksum TEXT NOT NULL, applied_at TEXT NOT NULL)",
    )
    .expect("schema_migrations");
    for (version, sql) in &MIGRATION_SQLS[..4] {
        conn.execute_batch(sql).expect("apply 0001..=0004");
        conn.execute(
            "INSERT INTO schema_migrations (version, checksum, applied_at) VALUES (?1, ?2, ?3)",
            params![
                version,
                digest_hex(&[sql.as_bytes()]),
                "2026-11-01T00:00:00Z"
            ],
        )
        .expect("record 0001..=0004 checksum");
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn insert_0004_receipt(
    conn: &Connection,
    actor: &str,
    device_id: &str,
    request_id: &str,
    method: &str,
    request_bytes: &[u8],
    receipt_bytes: &[u8],
    cursor: i64,
    format_version: i64,
) {
    conn.execute(
        "INSERT INTO receipts (actor, environment_id, client_request_id, device_id, method, digest, request, receipt, committed_cursor, format_version)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            actor,
            ENV,
            request_id,
            device_id,
            method,
            digest_hex(&[method.as_bytes(), request_bytes]),
            request_bytes,
            receipt_bytes,
            cursor,
            format_version,
        ],
    )
    .expect("insert 0004 receipt");
}

pub(crate) struct ReceiptMetaRow {
    pub(crate) device_id: String,
    pub(crate) receipt: Vec<u8>,
    pub(crate) owner_epoch: i64,
    pub(crate) owner_epoch_raw: Option<String>,
    pub(crate) command_digest: Option<Vec<u8>>,
    pub(crate) legacy_target_id: Option<String>,
    pub(crate) is_legacy_pre_0006: i64,
    pub(crate) legacy_epoch_unset: i64,
    pub(crate) provenance_unknown: i64,
}

pub(crate) fn read_receipt_row(
    daemon: &AkortDaemon,
    actor: &str,
    device_id: &str,
    request_id: &str,
) -> ReceiptMetaRow {
    let conn = Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open readonly");
    conn.query_row(
        "SELECT device_id, receipt, owner_epoch, owner_epoch_raw, command_digest, legacy_target_id, is_legacy_pre_0006, legacy_epoch_unset, provenance_unknown
         FROM receipts
         WHERE actor = ?1 AND device_id = ?2 AND environment_id = ?3 AND client_request_id = ?4",
        params![actor, device_id, ENV, request_id],
        |row| {
            Ok(ReceiptMetaRow {
                device_id: row.get(0)?,
                receipt: row.get(1)?,
                owner_epoch: row.get(2)?,
                owner_epoch_raw: row.get(3)?,
                command_digest: row.get(4)?,
                legacy_target_id: row.get(5)?,
                is_legacy_pre_0006: row.get(6)?,
                legacy_epoch_unset: row.get(7)?,
                provenance_unknown: row.get(8)?,
            })
        },
    )
    .expect("receipt row")
}
