//! The state database a released predecessor leaves behind, and what a later or older release makes of it.

use akort_daemon_kernel::clock::digest_hex;
use prost::Message;
use rusqlite::types::Value;

use super::*;

const STREAM_EPOCH: &str = "epoch-predecessor";
pub(super) const CHECKSUMS: &str =
    "SELECT version, checksum FROM schema_migrations ORDER BY version";
pub(super) const SCHEMA: &str =
    "SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name";
pub(super) const ENTITIES: &str = "SELECT * FROM entities ORDER BY kind, id";

/// The schema a release after this one ships.
pub(super) const LATER_SCHEMA_VERSION: i64 = LATEST_SCHEMA_VERSION + 1;
pub(super) const LATER_TABLE: &str = "later_release_rows";

const FIRST_MIGRATION: &str = include_str!("../../../kernel/migrations/0001_init.sql");

pub(super) fn has_table(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        params![name],
        |row| row.get(0),
    )
    .expect("sqlite_master")
}

/// A database of the shipped schema holding receipts, a mission, an agent, live sessions and an earlier update.
pub(super) fn seed_predecessor(db: &Path, update_id: &str) -> Vec<Rows> {
    let mut conn = raw(db);
    conn.pragma_update(None, "journal_mode", "WAL")
        .expect("wal");
    migrate_schema(&mut conn).expect("migrate");
    let target = v1::Target {
        environment_id: ENV.into(),
        mission_id: Some(MISSION_ID.into()),
        entity_id: Some(AGENT_1.into()),
        owner_epoch: 1,
        ..Default::default()
    };
    for (n, device) in ["device-a", "device-b"].into_iter().enumerate() {
        let request_id = format!("req-predecessor-{n}");
        let request = v1::SendRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: request_id.clone(),
                target: Some(target.clone()),
                expected_revision: 0,
                device_id: device.into(),
            }),
            message_ref: Some(v1::Ref {
                kind: "staged_batch".into(),
                id: format!("message-{n}"),
                ..Default::default()
            }),
            delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
            ..Default::default()
        }
        .encode_to_vec();
        let receipt = v1::Receipt {
            client_request_id: request_id.clone(),
            target: Some(target.clone()),
            phase: Some(v1::ReceiptPhase::Completed as i32),
            revision: 1,
            committed_at: Some(v1::Cursor {
                environment_id: ENV.into(),
                stream_epoch: STREAM_EPOCH.into(),
                cursor: n as u64 + 1,
            }),
            result: None,
            issue: None,
        }
        .encode_to_vec();
        conn.execute(
            "INSERT INTO receipts (actor, device_id, environment_id, client_request_id, method,
               request, receipt, committed_cursor, owner_epoch, command_digest)
             VALUES ('principal-shared', ?1, ?2, ?3, 'SendRequest', ?4, ?5, ?6, '1', ?7)",
            params![
                device,
                ENV,
                request_id,
                request,
                receipt,
                n as i64 + 1,
                storage::command_digest("SendRequest", &request),
            ],
        )
        .expect("receipt");
    }
    conn.execute(
        "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at) VALUES (1, ?1, ?2, ?3)",
        params![ENV, STREAM_EPOCH, "2026-11-01T00:00:00Z"],
    )
    .expect("environment");
    let entity_ref = |kind: &str, id: &str| {
        Some(v1::Ref {
            kind: kind.into(),
            id: id.into(),
            revision: 1,
            environment_id: ENV.into(),
        })
    };
    let mission = v1::Mission {
        r#ref: entity_ref("missions", MISSION_ID),
        ..Default::default()
    };
    let agent = v1::Agent {
        r#ref: entity_ref("agents", AGENT_1),
        ..Default::default()
    };
    for (kind, id, body) in [
        ("missions", MISSION_ID, mission.encode_to_vec()),
        ("agents", AGENT_1, agent.encode_to_vec()),
    ] {
        conn.execute(
            "INSERT INTO entities (kind, id, body, updated_cursor) VALUES (?1, ?2, ?3, 1)",
            params![kind, id, body],
        )
        .expect("entity");
    }
    conn.execute(
        "INSERT INTO update_activations (update_id, listed_at_ms) VALUES ('upd-earlier', 1)",
        [],
    )
    .expect("earlier update");
    drop(conn);
    seed_live_sessions(db);
    put_meta(
        db,
        UPDATER_STATE_KEY,
        &updater_state_json(Some(update_id), v1::UpdatePhase::Draining),
    );
    let conn = read_only(db);
    assert_eq!(schema_of(db), LATEST_SCHEMA_VERSION);
    assert_eq!(
        all_rows(&conn, CHECKSUMS)[0],
        vec![
            Value::Integer(1),
            Value::Text(digest_hex(&[FIRST_MIGRATION.as_bytes()])),
        ],
        "the checksum of the shipped file"
    );
    assert!(!has_table(&conn, LATER_TABLE));
    predecessor_rows(&conn)
}

pub(super) fn schema_of(db: &Path) -> i64 {
    storage::schema_version(db).expect("schema").into()
}

/// The schema recorded in the main database file alone, ignoring any WAL.
pub(super) fn main_file_schema(db: &Path) -> i64 {
    Connection::open_with_flags(
        format!("file:{}?immutable=1", db.display()),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .expect("open the main file")
    .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
        row.get(0)
    })
    .expect("version")
}

/// The whole schema, its recorded migrations and every seeded row.
pub(super) fn predecessor_rows(conn: &Connection) -> Vec<Rows> {
    [
        SCHEMA,
        "SELECT * FROM schema_migrations ORDER BY version",
        "SELECT * FROM environment",
        "SELECT * FROM receipts ORDER BY actor, device_id, environment_id, client_request_id",
        ENTITIES,
        "SELECT * FROM session_handles ORDER BY agent_id",
        "SELECT * FROM update_activations ORDER BY update_id",
    ]
    .into_iter()
    .map(|sql| all_rows(conn, sql))
    .collect()
}

pub(super) fn assert_predecessor_restored(fx: &Fixture, before: &[Rows]) {
    let conn = read_only(&fx.db());
    assert_eq!(schema_of(&fx.db()), LATEST_SCHEMA_VERSION);
    assert!(
        !has_table(&conn, LATER_TABLE),
        "no table of the later release survives"
    );
    assert_eq!(
        predecessor_rows(&conn),
        before,
        "the exact schema, checksums and rows are back"
    );
    assert_eq!(
        meta(&fx.db(), CANDIDATE_WRITE_KEY),
        None,
        "candidate writes are gone"
    );
}

/// Migrates as the release after this one would: a new table, a new column, a changed row and its recorded version.
pub(super) fn apply_later_migration(conn: &Connection) -> Result<(), DaemonError> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(&format!(
        "CREATE TABLE {LATER_TABLE} (id INTEGER PRIMARY KEY, note TEXT NOT NULL);
         INSERT INTO {LATER_TABLE} (id, note) VALUES (1, 'later');
         ALTER TABLE session_handles ADD COLUMN later_note TEXT;"
    ))?;
    let changed = tx.execute(
        "UPDATE session_handles SET state = 'closed', later_note = 'later' WHERE agent_id = 'agent-parked'",
        [],
    )?;
    assert_eq!(changed, 1, "the migration rewrites a predecessor row");
    tx.execute(
        "INSERT INTO schema_migrations (version, checksum, applied_at) VALUES (?1, 'later-release', '2027-01-01T00:00:00Z')",
        params![LATER_SCHEMA_VERSION],
    )?;
    tx.commit()?;
    Ok(())
}

/// Records the migrations a pre-release akortd did: another version 1 and the 21 files that followed it.
pub(super) fn record_pre_release_migrations(db: &Path) {
    let conn = raw(db);
    conn.execute("DELETE FROM schema_migrations", [])
        .expect("forget the shipped schema");
    for version in 1..=22_i64 {
        let checksum = match version {
            1 => "c1082fecc47670fc".to_owned(),
            later => format!("{later:016x}"),
        };
        conn.execute(
            "INSERT INTO schema_migrations (version, checksum, applied_at) VALUES (?1, ?2, '2026-11-01T00:00:00Z')",
            params![version, checksum],
        )
        .expect("pre-release migration");
    }
}
