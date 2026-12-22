use akort_daemon::clock::digest_hex;
use akort_daemon::state::{AgentMeta, InternalState, MissionMeta};
use akort_daemon::storage::{
    CREDENTIAL_VERIFIER_VERSION, DATABASE_FILE, RECEIPT_FORMAT_VERSION, canonical_legacy_target,
};
use akort_daemon::{Actor, v1};
use prost::Message;
use rusqlite::{Connection, params};

use crate::common::*;
use crate::receipts_seed::legacy_entities;
use crate::support::{
    AGENT_ROOT, AGENT_WORKER, DEVICE_A, DEVICE_B, ENV, MIGRATION_SQLS, MISSION_ID,
    PRINCIPAL_SHARED, STREAM_EPOCH, STUDIO, insert_0004_receipt, make_receipt, queue_request,
    read_receipt_row, seed_0004_schema,
};
use akort_daemon::Command;

#[tokio::test]
async fn upgrade_0004_to_0007_preserves_receipts_and_enforces_device_epoch_checks() {
    let dir = TestDir::new("migration-upgrade-0004-0007");
    let db_path = dir.path().join(DATABASE_FILE);

    let desktop_rid = rid();
    let epoch1_rid = rid();
    let device_a_rid = rid();
    let unknown_prov_rid = rid();

    let desktop_target = v1::Target {
        environment_id: ENV.into(),
        entity_id: Some(AGENT_ROOT.into()),
        owner_epoch: 0,
        ..Default::default()
    };
    let epoch1_target = v1::Target {
        environment_id: ENV.into(),
        mission_id: Some(MISSION_ID.into()),
        entity_id: Some(AGENT_WORKER.into()),
        owner_epoch: 1,
        ..Default::default()
    };
    let device_a_target = v1::Target {
        environment_id: ENV.into(),
        entity_id: Some(AGENT_ROOT.into()),
        owner_epoch: 1,
        ..Default::default()
    };
    let unknown_prov_target = v1::Target {
        environment_id: ENV.into(),
        entity_id: Some(AGENT_ROOT.into()),
        owner_epoch: 1,
        ..Default::default()
    };

    let desktop_req = queue_request(
        &desktop_rid,
        "desktop-local",
        desktop_target.clone(),
        "msg-desktop",
    );
    let epoch1_req = queue_request(
        &epoch1_rid,
        "desktop-local",
        epoch1_target.clone(),
        "msg-epoch1",
    );
    let device_a_req = queue_request(
        &device_a_rid,
        DEVICE_A,
        device_a_target.clone(),
        "msg-dev-a",
    );
    let unknown_prov_req = queue_request(
        &unknown_prov_rid,
        "",
        unknown_prov_target.clone(),
        "msg-unknown",
    );

    let desktop_receipt = make_receipt(&desktop_rid, desktop_target.clone(), "queue-000001", 2);
    let epoch1_receipt = make_receipt(&epoch1_rid, epoch1_target.clone(), "queue-000002", 3);
    let device_a_receipt = make_receipt(&device_a_rid, device_a_target.clone(), "queue-000003", 4);
    let unknown_prov_receipt = make_receipt(
        &unknown_prov_rid,
        unknown_prov_target.clone(),
        "queue-000004",
        5,
    );

    let desktop_receipt_bytes = desktop_receipt.encode_to_vec();
    let epoch1_receipt_bytes = epoch1_receipt.encode_to_vec();
    let device_a_receipt_bytes = device_a_receipt.encode_to_vec();
    let unknown_prov_receipt_bytes = unknown_prov_receipt.encode_to_vec();

    {
        let conn = Connection::open(&db_path).expect("create 0004 db");
        seed_0004_schema(&conn);

        conn.execute(
            "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at) VALUES (1, ?1, ?2, ?3)",
            params![ENV, STREAM_EPOCH, "2026-11-01T00:00:00Z"],
        )
        .expect("insert environment");

        let entities = legacy_entities();

        for (kind, id, body) in entities {
            conn.execute(
                "INSERT INTO entities (kind, id, body, updated_cursor) VALUES (?1, ?2, ?3, 1)",
                params![kind, id, body],
            )
            .expect("insert entity");
        }

        let mut internal = InternalState {
            sequence: 10,
            credential_verifier_version: CREDENTIAL_VERIFIER_VERSION,
            ..Default::default()
        };
        // Pre-upgrade HandoffMission moved mission owner_epoch 1 -> 2.
        internal.missions.insert(
            MISSION_ID.into(),
            MissionMeta {
                owner_epoch: 2,
                owner_environment_id: STUDIO.into(),
                checkpoint: None,
                runtime_mode: None,
                target_folders: Vec::new(),
                ..Default::default()
            },
        );
        internal.agents.insert(
            AGENT_ROOT.into(),
            AgentMeta {
                mission_id: MISSION_ID.into(),
                turn_id: "turn-root-1".into(),
                ordinal: 1,
                ..Default::default()
            },
        );
        internal.agents.insert(
            AGENT_WORKER.into(),
            AgentMeta {
                mission_id: MISSION_ID.into(),
                turn_id: "turn-worker-1".into(),
                ordinal: 2,
                ..Default::default()
            },
        );
        internal.device_credentials.insert(
            DEVICE_A.into(),
            akort_daemon::daemon::credential_digest(DEVICE_A, "secret-device-a"),
        );
        internal.device_credentials.insert(
            DEVICE_B.into(),
            akort_daemon::daemon::credential_digest(DEVICE_B, "secret-device-b"),
        );
        conn.execute(
            "INSERT INTO state_snapshots (key, cursor, body) VALUES ('internal', 5, ?1)",
            params![serde_json::to_string(&internal).expect("serialize internal")],
        )
        .expect("insert state_snapshots");

        for (cursor, receipt) in [
            (2i64, &desktop_receipt),
            (3, &epoch1_receipt),
            (4, &device_a_receipt),
            (5, &unknown_prov_receipt),
        ] {
            let event = v1::Event {
                event_id: format!("{STREAM_EPOCH}:{cursor}"),
                client_request_id: Some(receipt.client_request_id.clone()),
                change: Some(v1::event::Change::Receipt(receipt.clone())),
            };
            conn.execute(
                "INSERT INTO event_log (environment_id, stream_epoch, cursor, event_id, aggregate_kind, aggregate_id, client_request_id, body, scope)
                 VALUES (?1, ?2, ?3, ?4, 'receipts', ?5, ?5, ?6, NULL)",
                params![
                    ENV,
                    STREAM_EPOCH,
                    cursor,
                    event.event_id,
                    receipt.client_request_id,
                    event.encode_to_vec(),
                ],
            )
            .expect("insert event_log");
        }

        insert_0004_receipt(
            &conn,
            "owner",
            "desktop-local",
            &desktop_rid,
            v1::QueueRequest::METHOD,
            &desktop_req.idempotency_bytes(),
            &desktop_receipt_bytes,
            2,
            RECEIPT_FORMAT_VERSION,
        );
        insert_0004_receipt(
            &conn,
            "owner",
            "desktop-local",
            &epoch1_rid,
            v1::QueueRequest::METHOD,
            &epoch1_req.idempotency_bytes(),
            &epoch1_receipt_bytes,
            3,
            RECEIPT_FORMAT_VERSION,
        );
        insert_0004_receipt(
            &conn,
            PRINCIPAL_SHARED,
            DEVICE_A,
            &device_a_rid,
            v1::QueueRequest::METHOD,
            &device_a_req.idempotency_bytes(),
            &device_a_receipt_bytes,
            4,
            RECEIPT_FORMAT_VERSION,
        );
        insert_0004_receipt(
            &conn,
            PRINCIPAL_SHARED,
            "",
            &unknown_prov_rid,
            v1::QueueRequest::METHOD,
            &unknown_prov_req.idempotency_bytes(),
            &unknown_prov_receipt_bytes,
            5,
            RECEIPT_FORMAT_VERSION,
        );
    }

    let daemon = open_plain(&dir, ENV, clock());

    let recorded_migrations: Vec<(i64, String)> = daemon
        .query_ledger(|conn| {
            let mut stmt =
                conn.prepare("SELECT version, checksum FROM schema_migrations ORDER BY version")?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .expect("query schema_migrations");
    let expected_migrations: Vec<(i64, String)> = MIGRATION_SQLS
        .iter()
        .map(|(v, sql)| (*v, digest_hex(&[sql.as_bytes()])))
        .collect();
    assert_eq!(
        recorded_migrations, expected_migrations,
        "strict FNV-64 checksums for migrations 1..=20"
    );

    let objects: Vec<(String, String)> = daemon
        .query_ledger(|conn| {
            let mut stmt = conn
                .prepare("SELECT type, name FROM sqlite_master WHERE type IN ('table', 'index')")?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .expect("query sqlite_master");
    let has = |kind: &str, name: &str| objects.iter().any(|(t, n)| t == kind && n == name);
    assert!(
        !has("table", "receipts_v6"),
        "temp receipts_v6 must be dropped"
    );
    for table in [
        "session_handles",
        "agent_tokens",
        "delta_delivery_cursors",
        "stage_nudges",
        "watcher_cursors",
        "watcher_runs",
        "handoff_packets",
        "receipts",
        "peer_snapshot_cache",
        "read_nonce_seen",
        "remote_dispatches",
        "remote_commands",
        "dispatch_worktrees",
        "peer_inbox",
        "peer_outbox",
        "peer_acks",
        "credential_grants",
        "credential_revocations",
        "usage_calls",
        "review_telemetry",
        "guardrail_events",
        "scope_ledgers",
        "lead_direct_work_counters",
        "project_docs",
        "project_doc_sections",
        "project_doc_paths",
        "project_doc_bodies",
        "project_docs_fts",
        "custom_role_bases",
        "project_repo_bindings",
        "mesh_peer_pins",
        "device_keys",
        "read_challenges",
        "coord_revocations_seen",
        "quarantine_attempts",
        "dispatch_credentials",
        "remote_command_logs",
        "dispatch_tombstones",
        "credential_accounts",
    ] {
        assert!(has("table", table), "missing migrated table {table}");
    }
    for index in [
        "scope_ledgers_node_idx",
        "project_doc_paths_prefix_idx",
        "staged_chunks_age_idx",
        "agent_tokens_agent_revoked",
        "receipts_unknown_prov_idx",
        "usage_calls_mission_idx",
        "usage_calls_agent_idx",
        "usage_calls_node_idx",
        "review_telemetry_mission_idx",
        "guardrail_events_mission_idx",
        "read_challenges_expires_idx",
        "read_nonce_seen_expires_idx",
        "peer_snapshot_cache_device_idx",
        "remote_dispatches_reserved_idx",
        "dispatch_worktrees_state_idx",
    ] {
        assert!(has("index", index), "missing migrated index {index}");
    }

    assert_eq!(daemon.stream_epoch(), STREAM_EPOCH);
    assert_eq!(daemon.head(), 5);
    assert_eq!(count(&daemon, "SELECT COUNT(*) FROM receipts"), 4);
    assert_eq!(count(&daemon, "SELECT COUNT(*) FROM event_log"), 4);
    assert_eq!(count(&daemon, "SELECT COUNT(*) FROM entities"), 11);
    assert_eq!(
        daemon.read(|s| akort_daemon::remote::mission_owner_epoch(s, MISSION_ID)),
        Some((2, STUDIO.to_owned())),
        "pre-upgrade HandoffMission epoch 2 preserved in projection"
    );

    let desktop_row = read_receipt_row(&daemon, "owner", "desktop-local", &desktop_rid);
    assert_eq!(desktop_row.device_id, "desktop-local");
    assert_eq!(desktop_row.receipt, desktop_receipt_bytes);
    assert_eq!(desktop_row.owner_epoch, 1);
    assert_eq!(desktop_row.owner_epoch_raw.as_deref(), Some("0"));
    assert_eq!(desktop_row.command_digest, None);
    assert_eq!(
        desktop_row.legacy_target_id.as_deref(),
        Some(canonical_legacy_target(Some(&desktop_target)).as_str())
    );
    assert_eq!(desktop_row.is_legacy_pre_0006, 1);
    assert_eq!(desktop_row.legacy_epoch_unset, 1);
    assert_eq!(desktop_row.provenance_unknown, 0);

    let epoch1_row = read_receipt_row(&daemon, "owner", "desktop-local", &epoch1_rid);
    assert_eq!(epoch1_row.device_id, "desktop-local");
    assert_eq!(epoch1_row.receipt, epoch1_receipt_bytes);
    assert_eq!(
        epoch1_row.owner_epoch, 1,
        "epoch-1 receipt must never be relabeled from missions.owner_epoch=2"
    );
    assert_eq!(epoch1_row.owner_epoch_raw.as_deref(), Some("1"));
    assert_eq!(epoch1_row.command_digest, None);
    assert_eq!(
        epoch1_row.legacy_target_id.as_deref(),
        Some(canonical_legacy_target(Some(&epoch1_target)).as_str())
    );
    assert_eq!(epoch1_row.is_legacy_pre_0006, 1);
    assert_eq!(epoch1_row.legacy_epoch_unset, 0);
    assert_eq!(epoch1_row.provenance_unknown, 0);

    let device_a_row = read_receipt_row(&daemon, PRINCIPAL_SHARED, DEVICE_A, &device_a_rid);
    assert_eq!(device_a_row.device_id, DEVICE_A);
    assert_eq!(device_a_row.receipt, device_a_receipt_bytes);
    assert_eq!(device_a_row.owner_epoch, 1);
    assert_eq!(device_a_row.owner_epoch_raw.as_deref(), Some("1"));
    assert_eq!(device_a_row.command_digest, None);
    assert_eq!(device_a_row.is_legacy_pre_0006, 1);
    assert_eq!(device_a_row.legacy_epoch_unset, 0);
    assert_eq!(device_a_row.provenance_unknown, 0);

    let unknown_row = read_receipt_row(&daemon, PRINCIPAL_SHARED, "", &unknown_prov_rid);
    assert_eq!(unknown_row.device_id, "");
    assert_eq!(unknown_row.receipt, unknown_prov_receipt_bytes);
    assert_eq!(unknown_row.owner_epoch, 1);
    assert_eq!(unknown_row.owner_epoch_raw.as_deref(), Some("1"));
    assert_eq!(unknown_row.command_digest, None);
    assert_eq!(unknown_row.is_legacy_pre_0006, 1);
    assert_eq!(unknown_row.legacy_epoch_unset, 0);
    assert_eq!(unknown_row.provenance_unknown, 1);

    let head_before = daemon.head();
    let queue_before = daemon.read(|s| s.tables.queue_items.len());
    assert_eq!(queue_before, 1);

    // (a) desktop-local unset-epoch retry (epoch 0 and epoch 1) returns stored receipt read-only.
    let replayed_zero = daemon
        .submit(&owner(), desktop_req.clone())
        .await
        .expect("unset-epoch replay");
    assert_eq!(replayed_zero, desktop_receipt);
    assert_eq!(daemon.head(), head_before);
    assert_eq!(daemon.read(|s| s.tables.queue_items.len()), queue_before);

    let desktop_epoch1_retry = queue_request(
        &desktop_rid,
        "desktop-local",
        v1::Target {
            owner_epoch: 1,
            ..desktop_target.clone()
        },
        "msg-desktop",
    );
    let replayed_one = daemon
        .submit(&owner(), desktop_epoch1_retry)
        .await
        .expect("epoch-1 legacy_epoch_unset replay");
    assert_eq!(replayed_one, desktop_receipt);
    assert_eq!(daemon.head(), head_before);
    assert_eq!(daemon.read(|s| s.tables.queue_items.len()), queue_before);

    let desktop_stale_epoch = queue_request(
        &desktop_rid,
        "desktop-local",
        v1::Target {
            owner_epoch: 2,
            ..desktop_target.clone()
        },
        "msg-desktop",
    );
    let rejected_desktop_epoch = daemon
        .submit(&owner(), desktop_stale_epoch)
        .await
        .expect("stale epoch reject");
    assert_rejected(&rejected_desktop_epoch, v1::IssueCode::RevisionConflict);
    assert_eq!(daemon.head(), head_before);
    assert_eq!(daemon.read(|s| s.tables.queue_items.len()), queue_before);

    let desktop_wrong_target = queue_request(
        &desktop_rid,
        "desktop-local",
        v1::Target {
            environment_id: ENV.into(),
            entity_id: Some(AGENT_WORKER.into()),
            owner_epoch: 0,
            ..Default::default()
        },
        "msg-desktop",
    );
    let rejected_desktop_target = daemon
        .submit(&owner(), desktop_wrong_target)
        .await
        .expect("mismatched target reject");
    assert_rejected(&rejected_desktop_target, v1::IssueCode::IdempotencyConflict);
    assert_eq!(daemon.head(), head_before);
    assert_eq!(daemon.read(|s| s.tables.queue_items.len()), queue_before);

    // (b) Pre-upgrade epoch-1 receipt replays on epoch 1 and rejects epoch 2, epoch 0, and target mismatch.
    let replayed_epoch1 = daemon
        .submit(&owner(), epoch1_req.clone())
        .await
        .expect("epoch-1 replay");
    assert_eq!(replayed_epoch1, epoch1_receipt);
    assert_eq!(daemon.head(), head_before);
    assert_eq!(daemon.read(|s| s.tables.queue_items.len()), queue_before);

    let epoch1_as_epoch2 = queue_request(
        &epoch1_rid,
        "desktop-local",
        v1::Target {
            owner_epoch: 2,
            ..epoch1_target.clone()
        },
        "msg-epoch1",
    );
    let rejected_epoch2 = daemon
        .submit(&owner(), epoch1_as_epoch2)
        .await
        .expect("post-handoff epoch reject");
    assert_rejected(&rejected_epoch2, v1::IssueCode::RevisionConflict);
    assert_eq!(daemon.head(), head_before);
    assert_eq!(daemon.read(|s| s.tables.queue_items.len()), queue_before);

    let epoch1_as_zero = queue_request(
        &epoch1_rid,
        "desktop-local",
        v1::Target {
            owner_epoch: 0,
            ..epoch1_target.clone()
        },
        "msg-epoch1",
    );
    let rejected_epoch0 = daemon
        .submit(&owner(), epoch1_as_zero)
        .await
        .expect("unset epoch rejected when legacy_epoch_unset=0");
    assert_rejected(&rejected_epoch0, v1::IssueCode::RevisionConflict);
    assert_eq!(daemon.head(), head_before);
    assert_eq!(daemon.read(|s| s.tables.queue_items.len()), queue_before);

    let epoch1_wrong_target = queue_request(
        &epoch1_rid,
        "desktop-local",
        v1::Target {
            environment_id: ENV.into(),
            mission_id: Some(MISSION_ID.into()),
            entity_id: Some(AGENT_ROOT.into()),
            owner_epoch: 1,
            ..Default::default()
        },
        "msg-epoch1",
    );
    let rejected_epoch1_target = daemon
        .submit(&owner(), epoch1_wrong_target)
        .await
        .expect("mismatched target reject");
    assert_rejected(&rejected_epoch1_target, v1::IssueCode::IdempotencyConflict);
    assert_eq!(daemon.head(), head_before);
    assert_eq!(daemon.read(|s| s.tables.queue_items.len()), queue_before);

    // (c) Paired devices A & B authenticated as real ActorKind::Device under principal-shared.
    assert_eq!(
        daemon
            .authenticate(
                Some(PRINCIPAL_SHARED),
                Some(DEVICE_A),
                Some("wrong-secret"),
                false
            )
            .expect_err("wrong credential must fail auth")
            .code(),
        tonic::Code::Unauthenticated
    );
    let device_a = daemon
        .authenticate(
            Some(PRINCIPAL_SHARED),
            Some(DEVICE_A),
            Some("secret-device-a"),
            false,
        )
        .expect("authenticate device A");
    let device_b = daemon
        .authenticate(
            Some(PRINCIPAL_SHARED),
            Some(DEVICE_B),
            Some("secret-device-b"),
            false,
        )
        .expect("authenticate device B");
    assert_eq!(device_a, Actor::device(PRINCIPAL_SHARED, DEVICE_A));
    assert_eq!(device_b, Actor::device(PRINCIPAL_SHARED, DEVICE_B));

    assert_eq!(
        daemon
            .submit(&device_b, device_a_req.clone())
            .await
            .expect_err("device B cannot submit with device A meta.device_id")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        daemon
            .get_receipt(
                &device_b,
                v1::ReceiptQuery {
                    environment_id: ENV.into(),
                    device_id: DEVICE_A.into(),
                    client_request_id: device_a_rid.clone(),
                },
            )
            .await
            .expect_err("device B cannot query device A device_id")
            .code(),
        tonic::Code::PermissionDenied
    );

    let replayed_dev_a = daemon
        .submit(&device_a, device_a_req.clone())
        .await
        .expect("device A recovers provenanced receipt");
    assert_eq!(replayed_dev_a, device_a_receipt);
    assert_eq!(daemon.head(), head_before);
    assert_eq!(daemon.read(|s| s.tables.queue_items.len()), queue_before);

    let lookup_a = daemon
        .get_receipt(
            &device_a,
            v1::ReceiptQuery {
                environment_id: ENV.into(),
                device_id: DEVICE_A.into(),
                client_request_id: device_a_rid.clone(),
            },
        )
        .await
        .expect("device A get_receipt");
    assert_eq!(
        lookup_a.lookup,
        Some(v1::receipt_lookup::Lookup::Receipt(
            device_a_receipt.clone()
        ))
    );

    let lookup_b_on_a = daemon
        .get_receipt(
            &device_b,
            v1::ReceiptQuery {
                environment_id: ENV.into(),
                device_id: DEVICE_B.into(),
                client_request_id: device_a_rid.clone(),
            },
        )
        .await
        .expect("device B get_receipt for A");
    assert!(matches!(
        lookup_b_on_a.lookup,
        Some(v1::receipt_lookup::Lookup::Absent(_))
    ));

    let lookup_b_unknown = daemon
        .get_receipt(
            &device_b,
            v1::ReceiptQuery {
                environment_id: ENV.into(),
                device_id: DEVICE_B.into(),
                client_request_id: unknown_prov_rid.clone(),
            },
        )
        .await
        .expect("device B get_receipt for unknown provenance");
    assert!(matches!(
        lookup_b_unknown.lookup,
        Some(v1::receipt_lookup::Lookup::Absent(_))
    ));

    let unknown_rid_copy = unknown_prov_rid.clone();
    let direct_unknown_lookup = daemon
        .query_ledger(move |conn| {
            akort_daemon::storage::lookup_receipt(
                conn,
                PRINCIPAL_SHARED,
                "",
                ENV,
                &unknown_rid_copy,
            )
        })
        .await
        .expect("direct lookup_receipt");
    assert_eq!(
        direct_unknown_lookup, None,
        "lookup_receipt must explicitly filter provenance_unknown = 0 even for empty device_id"
    );

    let retry_b_unknown = queue_request(
        &unknown_prov_rid,
        DEVICE_B,
        unknown_prov_target.clone(),
        "msg-unknown",
    );
    let rejected_b_unknown = daemon
        .submit(&device_b, retry_b_unknown)
        .await
        .expect("device B retry on unknown provenance");
    assert_rejected(&rejected_b_unknown, v1::IssueCode::OwnershipUncertain);
    assert_eq!(daemon.head(), head_before);
    assert_eq!(daemon.read(|s| s.tables.queue_items.len()), queue_before);

    let retry_a_unknown = queue_request(
        &unknown_prov_rid,
        DEVICE_A,
        unknown_prov_target.clone(),
        "msg-unknown",
    );
    let rejected_a_unknown = daemon
        .submit(&device_a, retry_a_unknown)
        .await
        .expect("device A retry on unknown provenance");
    assert_rejected(&rejected_a_unknown, v1::IssueCode::OwnershipUncertain);
    assert_eq!(daemon.head(), head_before);
    assert_eq!(daemon.read(|s| s.tables.queue_items.len()), queue_before);

    // (d) Post-0006 command stores command_digest + owner_epoch and enforces exact replay/conflict/epoch rules.
    let fresh_rid = rid();
    let fresh_target = v1::Target {
        environment_id: ENV.into(),
        entity_id: Some(AGENT_ROOT.into()),
        owner_epoch: 2,
        ..Default::default()
    };
    let fresh_req = queue_request(&fresh_rid, DEVICE_A, fresh_target.clone(), "msg-fresh-v6");
    let fresh_receipt = daemon
        .submit(&device_a, fresh_req.clone())
        .await
        .expect("post-0006 command");
    assert_accepted(&fresh_receipt);
    let head_after_fresh = daemon.head();
    let queue_after_fresh = daemon.read(|s| s.tables.queue_items.len());
    assert!(head_after_fresh > head_before);
    assert_eq!(queue_after_fresh, queue_before + 1);

    let fresh_row = read_receipt_row(&daemon, PRINCIPAL_SHARED, DEVICE_A, &fresh_rid);
    assert_eq!(fresh_row.owner_epoch, 2);
    assert_eq!(fresh_row.owner_epoch_raw.as_deref(), Some("2"));
    assert_eq!(fresh_row.is_legacy_pre_0006, 0);
    assert_eq!(fresh_row.legacy_epoch_unset, 0);
    assert_eq!(fresh_row.provenance_unknown, 0);
    assert_eq!(
        fresh_row.command_digest,
        Some(akort_daemon::storage::command_digest(
            v1::QueueRequest::METHOD,
            &fresh_req.idempotency_bytes(),
        ))
    );

    let fresh_replay = daemon
        .submit(&device_a, fresh_req.clone())
        .await
        .expect("post-0006 replay");
    assert_eq!(fresh_replay, fresh_receipt);
    assert_eq!(daemon.head(), head_after_fresh);
    assert_eq!(
        daemon.read(|s| s.tables.queue_items.len()),
        queue_after_fresh
    );

    let fresh_conflict = queue_request(
        &fresh_rid,
        DEVICE_A,
        fresh_target.clone(),
        "msg-fresh-v6-conflicting",
    );
    let rejected_conflict = daemon
        .submit(&device_a, fresh_conflict)
        .await
        .expect("command_digest conflict");
    assert_rejected(&rejected_conflict, v1::IssueCode::IdempotencyConflict);
    assert_eq!(daemon.head(), head_after_fresh);
    assert_eq!(
        daemon.read(|s| s.tables.queue_items.len()),
        queue_after_fresh
    );

    let fresh_stale = queue_request(
        &fresh_rid,
        DEVICE_A,
        v1::Target {
            owner_epoch: 1,
            ..fresh_target.clone()
        },
        "msg-fresh-v6",
    );
    let rejected_stale = daemon
        .submit(&device_a, fresh_stale)
        .await
        .expect("stale epoch on post-0006 receipt");
    assert_rejected(&rejected_stale, v1::IssueCode::RevisionConflict);
    assert_eq!(daemon.head(), head_after_fresh);
    assert_eq!(
        daemon.read(|s| s.tables.queue_items.len()),
        queue_after_fresh
    );

    let lookup_b_fresh = daemon
        .get_receipt(
            &device_b,
            v1::ReceiptQuery {
                environment_id: ENV.into(),
                device_id: DEVICE_B.into(),
                client_request_id: fresh_rid.clone(),
            },
        )
        .await
        .expect("device B get_receipt on post-0006");
    assert!(matches!(
        lookup_b_fresh.lookup,
        Some(v1::receipt_lookup::Lookup::Absent(_))
    ));

    let epoch1_post_rid = rid();
    let epoch1_post_target = v1::Target {
        environment_id: ENV.into(),
        entity_id: Some(AGENT_ROOT.into()),
        owner_epoch: 1,
        ..Default::default()
    };
    let epoch1_post_req = queue_request(
        &epoch1_post_rid,
        DEVICE_A,
        epoch1_post_target.clone(),
        "msg-post-epoch1",
    );
    let epoch1_post_receipt = daemon
        .submit(&device_a, epoch1_post_req.clone())
        .await
        .expect("post-0006 epoch-1 command");
    assert_accepted(&epoch1_post_receipt);
    let head_after_epoch1_post = daemon.head();
    let queue_after_epoch1_post = daemon.read(|s| s.tables.queue_items.len());
    let epoch1_post_retry_zero = queue_request(
        &epoch1_post_rid,
        DEVICE_A,
        v1::Target {
            owner_epoch: 0,
            ..epoch1_post_target
        },
        "msg-post-epoch1",
    );
    let rejected_zero_on_one = daemon
        .submit(&device_a, epoch1_post_retry_zero)
        .await
        .expect("epoch-0 retry on post-0006 epoch-1 row");
    assert_rejected(&rejected_zero_on_one, v1::IssueCode::RevisionConflict);
    assert_eq!(
        rejected_zero_on_one
            .issue
            .as_ref()
            .and_then(|i| i.current_revision),
        Some(1)
    );
    assert_eq!(daemon.head(), head_after_epoch1_post);
    assert_eq!(
        daemon.read(|s| s.tables.queue_items.len()),
        queue_after_epoch1_post
    );

    let epoch0_post_rid = rid();
    let epoch0_post_target = v1::Target {
        environment_id: ENV.into(),
        entity_id: Some(AGENT_ROOT.into()),
        owner_epoch: 0,
        ..Default::default()
    };
    let epoch0_post_req = queue_request(
        &epoch0_post_rid,
        DEVICE_A,
        epoch0_post_target.clone(),
        "msg-post-epoch0",
    );
    let epoch0_post_receipt = daemon
        .submit(&device_a, epoch0_post_req.clone())
        .await
        .expect("post-0006 epoch-0 command");
    assert_accepted(&epoch0_post_receipt);
    let head_after_epoch0_post = daemon.head();
    let epoch0_replay = daemon
        .submit(&device_a, epoch0_post_req)
        .await
        .expect("post-0006 epoch-0 exact replay");
    assert_eq!(epoch0_replay, epoch0_post_receipt);
    assert_eq!(daemon.head(), head_after_epoch0_post);
    let epoch0_retry_one = queue_request(
        &epoch0_post_rid,
        DEVICE_A,
        v1::Target {
            owner_epoch: 1,
            ..epoch0_post_target
        },
        "msg-post-epoch0",
    );
    let rejected_one_on_zero = daemon
        .submit(&device_a, epoch0_retry_one)
        .await
        .expect("epoch-1 retry on post-0006 epoch-0 row");
    assert_rejected(&rejected_one_on_zero, v1::IssueCode::RevisionConflict);
    assert_eq!(
        rejected_one_on_zero
            .issue
            .as_ref()
            .and_then(|i| i.current_revision),
        Some(0)
    );
    assert_eq!(daemon.head(), head_after_epoch0_post);

    shutdown(daemon);

    // Reopen after upgrade is idempotent and preserves state.
    let reopened = open_plain(&dir, ENV, clock());
    assert_eq!(reopened.head(), head_after_epoch0_post);
    assert_eq!(count(&reopened, "SELECT COUNT(*) FROM receipts"), 7);
    shutdown(reopened);
}
