use akort_daemon::clock::digest_hex;
use akort_daemon::state::InternalState;
use akort_daemon::storage::{CREDENTIAL_VERIFIER_VERSION, DATABASE_FILE, RECEIPT_FORMAT_VERSION};
use akort_daemon::{Actor, AkortDaemon, DaemonConfig, DaemonError, v1};
use prost::Message;
use rusqlite::{Connection, params};

use crate::common::*;
use crate::support::{
    AGENT_ROOT, DEVICE_A, ENV, MIGRATION_SQLS, PRINCIPAL_SHARED, STREAM_EPOCH, insert_0004_receipt,
    make_receipt, queue_request, read_receipt_row, seed_0004_schema,
};
use akort_daemon::Command;

#[tokio::test]
async fn upgrade_preserves_whitespace_device_id_and_rejects_tampered_checksum() {
    let dir = TestDir::new("migration-edge-cases");
    let db_path = dir.path().join(DATABASE_FILE);
    let ws_rid = rid();
    let empty_rid = rid();
    let ws_target = v1::Target {
        environment_id: ENV.into(),
        entity_id: Some(AGENT_ROOT.into()),
        owner_epoch: 0,
        ..Default::default()
    };
    let ws_req = queue_request(&ws_rid, "   ", ws_target.clone(), "msg-ws");
    let ws_receipt = make_receipt(&ws_rid, ws_target.clone(), "queue-000001", 1);
    let empty_req = queue_request(&empty_rid, "", ws_target.clone(), "msg-empty");
    let empty_receipt = make_receipt(&empty_rid, ws_target, "queue-000002", 2);

    {
        let conn = Connection::open(&db_path).expect("open 0004 db");
        seed_0004_schema(&conn);
        conn.execute(
            "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at) VALUES (1, ?1, ?2, ?3)",
            params![ENV, STREAM_EPOCH, "2026-11-01T00:00:00Z"],
        )
        .expect("insert env");
        insert_0004_receipt(
            &conn,
            "owner",
            "   ",
            &ws_rid,
            v1::QueueRequest::METHOD,
            &ws_req.idempotency_bytes(),
            &ws_receipt.encode_to_vec(),
            1,
            RECEIPT_FORMAT_VERSION,
        );
        insert_0004_receipt(
            &conn,
            "owner",
            "",
            &empty_rid,
            v1::QueueRequest::METHOD,
            &empty_req.idempotency_bytes(),
            &empty_receipt.encode_to_vec(),
            2,
            RECEIPT_FORMAT_VERSION,
        );
    }

    let daemon = open_plain(&dir, ENV, clock());
    let ws_row = read_receipt_row(&daemon, "owner", "   ", &ws_rid);
    assert_eq!(ws_row.device_id, "   ");
    assert_eq!(ws_row.provenance_unknown, 0);
    assert_eq!(ws_row.owner_epoch, 1);
    assert_eq!(ws_row.owner_epoch_raw.as_deref(), Some("0"));
    assert_eq!(ws_row.legacy_epoch_unset, 1);

    let ws_actor = Actor::owner_with("owner", "   ");
    let ws_replayed = daemon
        .submit(&ws_actor, ws_req)
        .await
        .expect("whitespace device_id replays verbatim");
    assert_eq!(ws_replayed, ws_receipt);
    let ws_lookup = daemon
        .get_receipt(
            &ws_actor,
            v1::ReceiptQuery {
                environment_id: ENV.into(),
                device_id: "   ".into(),
                client_request_id: ws_rid.clone(),
            },
        )
        .await
        .expect("whitespace device_id get_receipt");
    assert_eq!(
        ws_lookup.lookup,
        Some(v1::receipt_lookup::Lookup::Receipt(ws_receipt))
    );

    let empty_row = read_receipt_row(&daemon, "owner", "", &empty_rid);
    assert_eq!(empty_row.device_id, "");
    assert_eq!(empty_row.provenance_unknown, 1);
    assert_eq!(empty_row.owner_epoch, 1);
    assert_eq!(empty_row.owner_epoch_raw.as_deref(), Some("0"));
    assert_eq!(empty_row.legacy_epoch_unset, 1);
    shutdown(daemon);

    {
        let conn = Connection::open(&db_path).expect("open db to tamper checksum");
        conn.execute(
            "UPDATE schema_migrations SET checksum = '0000000000000000' WHERE version = 6",
            [],
        )
        .expect("tamper checksum");
    }

    let err = AkortDaemon::open(DaemonConfig::new(dir.path()).with_environment(ENV, ENV));
    assert!(
        matches!(err, Err(DaemonError::MigrationChecksum { version: 6, .. })),
        "tampered migration 6 checksum must fail open"
    );

    {
        let conn = Connection::open(&db_path).expect("open db to restore checksum");
        conn.execute(
            "UPDATE schema_migrations SET checksum = ?1 WHERE version = 6",
            params![digest_hex(&[MIGRATION_SQLS[5].1.as_bytes()])],
        )
        .expect("restore checksum 6");
        conn.execute(
            "UPDATE schema_migrations SET checksum = '0000000000000000' WHERE version = 8",
            [],
        )
        .expect("tamper checksum 8");
    }

    let err = AkortDaemon::open(DaemonConfig::new(dir.path()).with_environment(ENV, ENV));
    assert!(
        matches!(err, Err(DaemonError::MigrationChecksum { version: 8, .. })),
        "tampered migration 8 checksum must fail open"
    );
}

#[tokio::test]
async fn upgrade_0004_to_0008_preserves_old_checksums_and_adds_nullable_columns() {
    let dir = TestDir::new("migration-upgrade-0004-0008");
    let db_path = dir.path().join(DATABASE_FILE);

    // The binding outlives `stmt`; returning the chain directly would borrow a dropped statement.
    #[allow(clippy::let_and_return)]
    let before_checksums: Vec<(i64, String)> = {
        let conn = Connection::open(&db_path).expect("create 0004 db");
        seed_0004_schema(&conn);
        conn.execute(
            "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at) VALUES (1, ?1, ?2, ?3)",
            params![ENV, STREAM_EPOCH, "2026-11-01T00:00:00Z"],
        )
        .expect("insert environment");
        conn.execute(
            "INSERT INTO tool_results (turn_id, call_id, agent_id, tool_key, executed_on, outcome, pin_generation, committed_cursor)
             VALUES ('turn-legacy', 'call-legacy', ?1, 'tool', 'local', 'ok', 0, 1)",
            params![AGENT_ROOT],
        )
        .expect("legacy tool_results");
        conn.execute(
            "INSERT INTO staged_chunks (batch_id, ordinal, purpose, chunk) VALUES ('batch-legacy', 0, 1, x'01')",
            [],
        )
        .expect("legacy staged_chunks");
        conn.execute(
            "INSERT INTO staged_batches (batch_id, purpose, digest, body, sealed_cursor) VALUES ('batch-legacy', 1, 'd', x'01', 1)",
            [],
        )
        .expect("legacy staged_batches");
        let mut stmt = conn
            .prepare("SELECT version, checksum FROM schema_migrations ORDER BY version")
            .expect("prepare checksums");
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query checksums")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect checksums");
        rows
    };
    assert_eq!(before_checksums.len(), 4);

    let daemon = open_plain(&dir, ENV, clock());
    let recorded: Vec<(i64, String)> = daemon
        .query_ledger(|conn| {
            let mut stmt =
                conn.prepare("SELECT version, checksum FROM schema_migrations ORDER BY version")?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .expect("query schema_migrations");
    assert_eq!(
        &recorded[..4],
        before_checksums.as_slice(),
        "checksums for versions 1..=4 must be byte-equal after the upgrade"
    );
    let installed: Vec<(i64, String)> = MIGRATION_SQLS[4..]
        .iter()
        .map(|(v, sql)| (*v, digest_hex(&[sql.as_bytes()])))
        .collect();
    assert_eq!(
        &recorded[4..],
        installed.as_slice(),
        "versions 5..=19 must record digest_hex of the shipped sql"
    );

    let legacy_nulls = count(
        &daemon,
        "SELECT COUNT(*) FROM tool_results WHERE turn_id = 'turn-legacy' AND session_gen IS NULL AND mcp_session_id IS NULL",
    );
    assert_eq!(legacy_nulls, 1);
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM staged_chunks WHERE batch_id = 'batch-legacy' AND staged_at_ms IS NULL"
        ),
        1
    );
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM staged_batches WHERE batch_id = 'batch-legacy' AND sealed_at_ms IS NULL AND consumed_at_ms IS NULL"
        ),
        1
    );
    shutdown(daemon);

    let conn = Connection::open(&db_path).expect("reopen for fts round-trip");
    let fts5: i64 = conn
        .query_row("SELECT sqlite_compileoption_used('ENABLE_FTS5')", [], |r| {
            r.get(0)
        })
        .expect("compileoption");
    assert_eq!(fts5, 1, "bundled sqlite must be built with FTS5");
    conn.execute(
        "INSERT INTO project_docs_fts (doc_id, section_slug, heading, body) VALUES ('doc-1', 'intro', 'Overview', 'lease revocation fencing')",
        [],
    )
    .expect("fts insert");
    let hit: String = conn
        .query_row(
            "SELECT doc_id FROM project_docs_fts WHERE project_docs_fts MATCH 'fencing'",
            [],
            |r| r.get(0),
        )
        .expect("fts match");
    assert_eq!(hit, "doc-1");
}

#[tokio::test]
async fn upgrade_0004_preserves_u64_max_owner_epoch_colliding_targets_and_streams_rows() {
    let dir = TestDir::new("migration-u64-max-stream");
    let db_path = dir.path().join(DATABASE_FILE);
    let max_rid = rid();
    let injected_rid = rid();

    let max_target = v1::Target {
        environment_id: ENV.into(),
        entity_id: Some(AGENT_ROOT.into()),
        owner_epoch: u64::MAX,
        ..Default::default()
    };
    let injected_target = v1::Target {
        environment_id: ENV.into(),
        mission_id: Some(format!("m1;entity={AGENT_ROOT}")),
        entity_id: None,
        owner_epoch: 1,
        ..Default::default()
    };
    let colliding_separate_target = v1::Target {
        environment_id: ENV.into(),
        mission_id: Some("m1".into()),
        entity_id: Some(AGENT_ROOT.into()),
        owner_epoch: 1,
        ..Default::default()
    };

    let max_req = queue_request(&max_rid, DEVICE_A, max_target.clone(), "msg-u64-max");
    let max_receipt = make_receipt(&max_rid, max_target.clone(), "queue-max", 1);
    let injected_req = queue_request(
        &injected_rid,
        DEVICE_A,
        injected_target.clone(),
        "msg-injected",
    );
    let injected_receipt = make_receipt(&injected_rid, injected_target.clone(), "queue-inj", 2);

    const EXTRA_STREAM_ROWS: usize = 300;
    {
        let conn = Connection::open(&db_path).expect("create 0004 db");
        seed_0004_schema(&conn);
        conn.execute(
            "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at) VALUES (1, ?1, ?2, ?3)",
            params![ENV, STREAM_EPOCH, "2026-11-01T00:00:00Z"],
        )
        .expect("insert env");
        let dev_a = v1::Device {
            r#ref: Some(v1::Ref {
                kind: "devices".into(),
                id: DEVICE_A.into(),
                revision: 1,
                environment_id: ENV.into(),
            }),
            label: "Device A".into(),
            principal_id: PRINCIPAL_SHARED.into(),
            platform_key: "ios".into(),
            revoked: false,
            ..Default::default()
        };
        conn.execute(
            "INSERT INTO entities (kind, id, body, updated_cursor) VALUES ('devices', ?1, ?2, 1)",
            params![DEVICE_A, dev_a.encode_to_vec()],
        )
        .expect("insert device");
        let mut internal = InternalState {
            sequence: 10,
            credential_verifier_version: CREDENTIAL_VERIFIER_VERSION,
            ..Default::default()
        };
        internal.device_credentials.insert(
            DEVICE_A.into(),
            akort_daemon::daemon::credential_digest(DEVICE_A, "secret-device-a"),
        );
        conn.execute(
            "INSERT INTO state_snapshots (key, cursor, body) VALUES ('internal', 1, ?1)",
            params![serde_json::to_string(&internal).expect("serialize internal")],
        )
        .expect("insert snapshot");

        insert_0004_receipt(
            &conn,
            PRINCIPAL_SHARED,
            DEVICE_A,
            &max_rid,
            v1::QueueRequest::METHOD,
            &max_req.idempotency_bytes(),
            &max_receipt.encode_to_vec(),
            1,
            RECEIPT_FORMAT_VERSION,
        );
        insert_0004_receipt(
            &conn,
            PRINCIPAL_SHARED,
            DEVICE_A,
            &injected_rid,
            v1::QueueRequest::METHOD,
            &injected_req.idempotency_bytes(),
            &injected_receipt.encode_to_vec(),
            2,
            RECEIPT_FORMAT_VERSION,
        );
        for idx in 0..EXTRA_STREAM_ROWS {
            let bulk_rid = rid();
            let bulk_target = v1::Target {
                environment_id: ENV.into(),
                entity_id: Some(format!("agent-{idx:04}")),
                owner_epoch: (idx as u64) + 1,
                ..Default::default()
            };
            let bulk_req = queue_request(&bulk_rid, DEVICE_A, bulk_target.clone(), "msg-bulk");
            let bulk_receipt = make_receipt(
                &bulk_rid,
                bulk_target,
                &format!("queue-bulk-{idx}"),
                (idx + 3) as u64,
            );
            insert_0004_receipt(
                &conn,
                PRINCIPAL_SHARED,
                DEVICE_A,
                &bulk_rid,
                v1::QueueRequest::METHOD,
                &bulk_req.idempotency_bytes(),
                &bulk_receipt.encode_to_vec(),
                (idx + 3) as i64,
                RECEIPT_FORMAT_VERSION,
            );
        }
    }

    let daemon = open_plain(&dir, ENV, clock());
    assert_eq!(
        count(&daemon, "SELECT COUNT(*) FROM receipts"),
        (EXTRA_STREAM_ROWS + 2) as i64
    );

    let max_row = read_receipt_row(&daemon, PRINCIPAL_SHARED, DEVICE_A, &max_rid);
    assert_eq!(max_row.owner_epoch, i64::MAX);
    assert_eq!(
        max_row.owner_epoch_raw.as_deref(),
        Some(u64::MAX.to_string().as_str())
    );
    assert_eq!(max_row.is_legacy_pre_0006, 1);
    assert_eq!(max_row.legacy_epoch_unset, 0);

    let device_a = daemon
        .authenticate(
            Some(PRINCIPAL_SHARED),
            Some(DEVICE_A),
            Some("secret-device-a"),
            false,
        )
        .expect("authenticate device A");
    assert_eq!(device_a, Actor::device(PRINCIPAL_SHARED, DEVICE_A));

    let replayed_max = daemon
        .submit(&device_a, max_req)
        .await
        .expect("exact u64::MAX replay");
    assert_eq!(replayed_max, max_receipt);

    for bad_epoch in [i64::MAX as u64, u64::MAX - 1, 1, 0] {
        let bad_req = queue_request(
            &max_rid,
            DEVICE_A,
            v1::Target {
                owner_epoch: bad_epoch,
                ..max_target.clone()
            },
            "msg-u64-max",
        );
        let rejected = daemon
            .submit(&device_a, bad_req)
            .await
            .expect("mismatched u64::MAX epoch");
        assert_rejected(&rejected, v1::IssueCode::RevisionConflict);
        assert_eq!(
            rejected.issue.as_ref().and_then(|i| i.current_revision),
            Some(u64::MAX)
        );
    }

    let colliding_retry = queue_request(
        &injected_rid,
        DEVICE_A,
        colliding_separate_target,
        "msg-injected",
    );
    let rejected_collision = daemon
        .submit(&device_a, colliding_retry)
        .await
        .expect("colliding legacy target rejected");
    assert_rejected(&rejected_collision, v1::IssueCode::IdempotencyConflict);

    let replayed_injected = daemon
        .submit(&device_a, injected_req)
        .await
        .expect("exact injected target replays");
    assert_eq!(replayed_injected, injected_receipt);

    shutdown(daemon);
}
