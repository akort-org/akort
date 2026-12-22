mod common;

use std::sync::Arc;

use akort_daemon::clock::digest_hex;
use akort_daemon::fixture::ids;
use akort_daemon::mission::{
    AgentDispatch, AgentOutboxPayload, AgentOutboxReport, AgentRunner, DispatchAck, DispatchError,
    OUTBOX_KIND_RESTART_AGENT, OUTBOX_KIND_STEER, ReconcileOutcome, restart_intent_key,
};
use akort_daemon::routing::accounts::{AccountPool, Binding, SecretScheme, account_secret_ref};
use akort_daemon::routing::cliproxy::{AuthFile, CliProxyError, ProxyReader};
use akort_daemon::state::{AgentMeta, InternalState, MissionMeta, PendingRouteSwitch};
use akort_daemon::storage::{
    CREDENTIAL_VERIFIER_VERSION, DATABASE_FILE, LATEST_SCHEMA_VERSION, RECEIPT_FORMAT_VERSION,
    canonical_legacy_target, migrate_through,
};
use akort_daemon::v1;
use akort_daemon::{Actor, AkortDaemon, Command, DaemonConfig, DaemonError, Io};
use common::*;
use prost::Message;
use rusqlite::{Connection, params};

const ENV: &str = "env-upgrade";
const STUDIO: &str = "env-studio";
const STREAM_EPOCH: &str = "epoch-0004-fixture";
const MISSION_ID: &str = "mission-000001";
const PROJECT_ID: &str = "project-000001";
const AGENT_ROOT: &str = "agent-000001";
const AGENT_WORKER: &str = "agent-000002";
const PRINCIPAL_SHARED: &str = "principal-shared";
const DEVICE_A: &str = "device-a";
const DEVICE_B: &str = "device-b";

const MIGRATION_SQLS: &[(i64, &str)] = &[
    (1, include_str!("../migrations/0001_initial.sql")),
    (2, include_str!("../migrations/0002_staged_chunks.sql")),
    (
        3,
        include_str!("../migrations/0003_outbox_targets_event_scope.sql"),
    ),
    (
        4,
        include_str!("../migrations/0004_receipt_format_and_scrub.sql"),
    ),
    (
        5,
        include_str!("../migrations/0005_mcp_gateway_and_handoff.sql"),
    ),
    (
        6,
        include_str!("../migrations/0006_mesh_dispatch_and_creds.sql"),
    ),
    (
        7,
        include_str!("../migrations/0007_usage_and_roi_telemetry.sql"),
    ),
    (
        8,
        include_str!("../migrations/0008_lead_scope_and_project_docs.sql"),
    ),
    (9, include_str!("../migrations/0009_mesh_runtime.sql")),
    (10, include_str!("../migrations/0010_credential_fences.sql")),
    (11, include_str!("../migrations/0011_peer_lane.sql")),
    (
        12,
        include_str!("../migrations/0012_wave4_v1_completion.sql"),
    ),
    (13, include_str!("../migrations/0013_wave4_hardening.sql")),
    (
        14,
        include_str!("../migrations/0014_rowid_sentinel_legacy.sql"),
    ),
    (15, include_str!("../migrations/0015_remediation_v1.sql")),
    (16, include_str!("../migrations/0016_scheduled_tasks.sql")),
    (
        17,
        include_str!("../migrations/0017_project_settings_and_multirepo.sql"),
    ),
    (
        18,
        include_str!("../migrations/0018_commit_dag_outcomes.sql"),
    ),
    (
        19,
        include_str!("../migrations/0019_speculative_pipelining.sql"),
    ),
];

fn queue_request(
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

fn make_receipt(request_id: &str, target: v1::Target, queue_id: &str, cursor: u64) -> v1::Receipt {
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

fn seed_0004_schema(conn: &Connection) {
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
fn insert_0004_receipt(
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

struct ReceiptMetaRow {
    device_id: String,
    receipt: Vec<u8>,
    owner_epoch: i64,
    owner_epoch_raw: Option<String>,
    command_digest: Option<Vec<u8>>,
    legacy_target_id: Option<String>,
    is_legacy_pre_0006: i64,
    legacy_epoch_unset: i64,
    provenance_unknown: i64,
}

fn read_receipt_row(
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

        let entities: Vec<(&str, &str, Vec<u8>)> = vec![
            (
                "routes",
                "route-env-upgrade-local",
                v1::ConnectionRoute {
                    r#ref: Some(v1::Ref {
                        kind: "routes".into(),
                        id: "route-env-upgrade-local".into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    environment_id: ENV.into(),
                    kind: Some(v1::ConnectionRouteKind::Local as i32),
                    address: "loopback".into(),
                    preferred: true,
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "environments",
                ENV,
                v1::Environment {
                    r#ref: Some(v1::Ref {
                        kind: "environments".into(),
                        id: ENV.into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    name: "Upgrade Local".into(),
                    route_ref: Some(v1::Ref {
                        kind: "routes".into(),
                        id: "route-env-upgrade-local".into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "environments",
                STUDIO,
                v1::Environment {
                    r#ref: Some(v1::Ref {
                        kind: "environments".into(),
                        id: STUDIO.into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    name: "Studio".into(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "projects",
                PROJECT_ID,
                v1::Project {
                    r#ref: Some(v1::Ref {
                        kind: "projects".into(),
                        id: PROJECT_ID.into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    name: "atlas".into(),
                    workspace_ref: Some(v1::Ref {
                        kind: "workspaces".into(),
                        id: "atlas".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "missions",
                MISSION_ID,
                v1::Mission {
                    r#ref: Some(v1::Ref {
                        kind: "missions".into(),
                        id: MISSION_ID.into(),
                        revision: 2,
                        environment_id: ENV.into(),
                    }),
                    project_id: PROJECT_ID.into(),
                    title: "Pre-upgrade mission".into(),
                    root_id: AGENT_ROOT.into(),
                    pause_phase: Some(v1::PausePhase::Live as i32),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "agents",
                AGENT_ROOT,
                v1::Agent {
                    r#ref: Some(v1::Ref {
                        kind: "agents".into(),
                        id: AGENT_ROOT.into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    thread_id: "thread-root".into(),
                    title: "Coordinator".into(),
                    role_key: "root".into(),
                    state: Some(v1::AgentState::Running as i32),
                    execution_environment_id: ENV.into(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "agents",
                AGENT_WORKER,
                v1::Agent {
                    r#ref: Some(v1::Ref {
                        kind: "agents".into(),
                        id: AGENT_WORKER.into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    parent_id: Some(AGENT_ROOT.into()),
                    thread_id: "thread-worker".into(),
                    title: "Worker".into(),
                    role_key: "implementer".into(),
                    state: Some(v1::AgentState::Running as i32),
                    execution_environment_id: ENV.into(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "queue",
                "queue-000001",
                v1::QueueItem {
                    r#ref: Some(v1::Ref {
                        kind: "queue".into(),
                        id: "queue-000001".into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    thread_id: "thread-root".into(),
                    order_key: "q000000000001".into(),
                    origin_device: "desktop-local".into(),
                    text_preview: "msg-desktop".into(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "handoffs",
                "handoff-mission-000001-2",
                v1::Handoff {
                    r#ref: Some(v1::Ref {
                        kind: "handoffs".into(),
                        id: "handoff-mission-000001-2".into(),
                        revision: 2,
                        environment_id: ENV.into(),
                    }),
                    mission_id: MISSION_ID.into(),
                    source_environment_id: ENV.into(),
                    destination_environment_id: STUDIO.into(),
                    handoff_fence: 2,
                    state: Some(v1::HandoffState::Fenced as i32),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "devices",
                DEVICE_A,
                v1::Device {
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
                }
                .encode_to_vec(),
            ),
            (
                "devices",
                DEVICE_B,
                v1::Device {
                    r#ref: Some(v1::Ref {
                        kind: "devices".into(),
                        id: DEVICE_B.into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    label: "Device B".into(),
                    principal_id: PRINCIPAL_SHARED.into(),
                    platform_key: "android".into(),
                    revoked: false,
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
        ];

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
        "strict FNV-64 checksums for migrations 1..=19"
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

#[tokio::test]
async fn deferred_outbox_and_route_switch_settlement_are_device_scoped() {
    let legacy_pending: PendingRouteSwitch = serde_json::from_str(
        r#"{"route_bytes":[],"account_key":null,"context_policy":0,"requested_generation":1,"command_id":"cid-1","actor":"principal-shared","target_bytes":[]}"#,
    )
    .expect("PendingRouteSwitch deserializes without device_id");
    assert_eq!(legacy_pending.device_id, "");

    let legacy_steer: AgentOutboxPayload = serde_json::from_str(
        r#"{"kind":"steer","agent_id":"a1","thread_id":"t1","turn_id":"turn-1","turn_generation":1,"method":0,"payload_text":"hi","promoted_item_id":null,"command_id":"cid-1","actor":"principal-shared","target_bytes":[],"result_ref_bytes":[],"revision":1}"#,
    )
    .expect("AgentOutboxPayload::Steer deserializes without device_id");
    assert!(matches!(
        legacy_steer,
        AgentOutboxPayload::Steer { ref device_id, .. } if device_id.is_empty()
    ));

    let legacy_restart: AgentOutboxPayload = serde_json::from_str(
        r#"{"kind":"restart_agent","agent_id":"a1","thread_id":"t1","turn_id":"turn-1","turn_generation":1,"context_policy":0,"command_id":"cid-1","actor":"principal-shared","target_bytes":[],"result_ref_bytes":[],"revision":1}"#,
    )
    .expect("AgentOutboxPayload::RestartAgent deserializes without device_id");
    assert!(matches!(
        legacy_restart,
        AgentOutboxPayload::RestartAgent { ref device_id, .. } if device_id.is_empty()
    ));

    let dir = TestDir::new("deferred-device-settle");
    let daemon = open_seeded(&dir, clock());

    daemon
        .host(|tx| {
            for (dev_id, secret) in [(DEVICE_A, "secret-a"), (DEVICE_B, "secret-b")] {
                tx.put(v1::Device {
                    r#ref: Some(tx.make_ref("devices", dev_id, 1)),
                    label: dev_id.to_owned(),
                    principal_id: PRINCIPAL_SHARED.into(),
                    platform_key: "ios".into(),
                    revoked: false,
                    ..Default::default()
                });
                tx.internal().device_credentials.insert(
                    dev_id.to_owned(),
                    akort_daemon::daemon::credential_digest(dev_id, secret),
                );
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("register paired devices");

    let device_a = daemon
        .authenticate(
            Some(PRINCIPAL_SHARED),
            Some(DEVICE_A),
            Some("secret-a"),
            false,
        )
        .expect("auth device A");
    let device_b = daemon
        .authenticate(
            Some(PRINCIPAL_SHARED),
            Some(DEVICE_B),
            Some("secret-b"),
            false,
        )
        .expect("auth device B");
    assert_eq!(device_a, Actor::device(PRINCIPAL_SHARED, DEVICE_A));
    assert_eq!(device_b, Actor::device(PRINCIPAL_SHARED, DEVICE_B));

    let running_pinned: Vec<String> = daemon.read(|s| {
        s.tables
            .agents
            .iter()
            .filter(|(id, a)| {
                a.state == Some(v1::AgentState::Running as i32)
                    && (a.execution_environment_id.is_empty()
                        || a.execution_environment_id == ids::ENV_LOCAL)
                    && s.get::<v1::Pin>(id).is_some()
                    && s.internal
                        .agents
                        .get(*id)
                        .is_some_and(|m| !m.turn_settled && !m.turn_id.is_empty())
            })
            .map(|(id, _)| id.clone())
            .take(2)
            .collect()
    });
    assert_eq!(running_pinned.len(), 2, "need two running pinned agents");
    let agent_a = running_pinned[0].clone();
    let agent_b = running_pinned[1].clone();

    let agent_target = |agent_id: &str| {
        daemon.read(|s| {
            let agent = s.get::<v1::Agent>(agent_id).expect("agent");
            let mission_id = s
                .internal
                .agents
                .get(agent_id)
                .map(|m| m.mission_id.clone())
                .filter(|m| !m.is_empty());
            v1::Target {
                environment_id: ids::ENV_LOCAL.into(),
                mission_id,
                thread_id: Some(agent.thread_id.clone()),
                entity_id: Some(agent_id.to_owned()),
                ..Default::default()
            }
        })
    };
    let target_a = agent_target(&agent_a);
    let target_b = agent_target(&agent_b);

    let stage_for = |device_id: &str, target: v1::Target, body: &str| {
        let bytes = body.as_bytes().to_vec();
        v1::StageBatchRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: rid(),
                target: Some(target),
                expected_revision: 0,
                device_id: device_id.to_owned(),
            }),
            batch_id: rid(),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            chunk: bytes.clone(),
            final_chunk: true,
            digest: akort_daemon::staging::digest(&bytes),
        }
    };

    struct SelectiveRunner {
        settle_agent: String,
        permanent_fail: bool,
    }
    impl AgentRunner for SelectiveRunner {
        fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
            let matches_target = intent.agent_id == self.settle_agent;
            let permanent_fail = self.permanent_fail;
            let key = intent.intent_key;
            Box::pin(async move {
                if !matches_target {
                    return Err(DispatchError::Transient("defer device B".into()));
                }
                if permanent_fail {
                    Err(DispatchError::Permanent("fail device A".into()))
                } else {
                    Ok(DispatchAck::new(format!("ack-{key}")))
                }
            })
        }
        fn reconcile(&self, _intent_key: &str) -> Io<'_, Result<ReconcileOutcome, DispatchError>> {
            Box::pin(async { Ok(ReconcileOutcome::NotExecuted) })
        }
    }

    async fn lookup_phase(
        daemon: &AkortDaemon,
        actor: &Actor,
        request_id: &str,
    ) -> v1::ReceiptPhase {
        let query = v1::ReceiptQuery {
            environment_id: ids::ENV_LOCAL.into(),
            device_id: actor.device.clone(),
            client_request_id: request_id.to_owned(),
        };
        match daemon
            .get_receipt(actor, query)
            .await
            .expect("get_receipt")
            .lookup
        {
            Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => phase(&receipt),
            other => panic!("expected receipt, got {other:?}"),
        }
    }

    let turn_a_initial = daemon.active_turn(&agent_a).expect("active turn a").0;
    let turn_b_initial = daemon.active_turn(&agent_b).expect("active turn b").0;
    let msg_a_ref = daemon
        .submit(
            &device_a,
            stage_for(DEVICE_A, target_a.clone(), "steer-from-a"),
        )
        .await
        .expect("stage a")
        .result
        .expect("staged ref a");
    let msg_b_ref = daemon
        .submit(
            &device_b,
            stage_for(DEVICE_B, target_b.clone(), "steer-from-b"),
        )
        .await
        .expect("stage b")
        .result
        .expect("staged ref b");

    let shared_steer_rid = rid();
    let steer_a = daemon
        .submit(
            &device_a,
            v1::SteerRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_steer_rid.clone(),
                    target: Some(target_a.clone()),
                    expected_revision: 0,
                    device_id: DEVICE_A.into(),
                }),
                turn_id: turn_a_initial,
                method: Some(v1::SteerMethod::SendNow as i32),
                message_ref: Some(msg_a_ref),
                promote_item_id: None,
            },
        )
        .await
        .expect("device A steer");
    assert_eq!(phase(&steer_a), v1::ReceiptPhase::Accepted);

    let steer_b = daemon
        .submit(
            &device_b,
            v1::SteerRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_steer_rid.clone(),
                    target: Some(target_b.clone()),
                    expected_revision: 0,
                    device_id: DEVICE_B.into(),
                }),
                turn_id: turn_b_initial.clone(),
                method: Some(v1::SteerMethod::SendNow as i32),
                message_ref: Some(msg_b_ref),
                promote_item_id: None,
            },
        )
        .await
        .expect("device B steer");
    assert_eq!(phase(&steer_b), v1::ReceiptPhase::Accepted);

    let steer_report = daemon
        .drain_agent_outbox(&SelectiveRunner {
            settle_agent: agent_a.clone(),
            permanent_fail: false,
        })
        .await
        .expect("drain steer");
    assert_eq!(
        steer_report,
        AgentOutboxReport {
            claimed: 2,
            settled: 1,
            retryable: 1,
            failed: 0,
            retried: 0,
            uncertain: 0,
        }
    );
    assert_eq!(
        lookup_phase(&daemon, &device_a, &shared_steer_rid).await,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        lookup_phase(&daemon, &device_b, &shared_steer_rid).await,
        v1::ReceiptPhase::Accepted
    );

    let shared_restart_rid = rid();
    let restart_a = daemon
        .submit(
            &device_a,
            v1::RestartAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_restart_rid.clone(),
                    target: Some(entity(&agent_a)),
                    expected_revision: 0,
                    device_id: DEVICE_A.into(),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
            },
        )
        .await
        .expect("device A restart");
    assert_eq!(phase(&restart_a), v1::ReceiptPhase::Accepted);

    let restart_b = daemon
        .submit(
            &device_b,
            v1::RestartAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_restart_rid.clone(),
                    target: Some(entity(&agent_b)),
                    expected_revision: 0,
                    device_id: DEVICE_B.into(),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
            },
        )
        .await
        .expect("device B restart");
    assert_eq!(phase(&restart_b), v1::ReceiptPhase::Accepted);

    let restart_report = daemon
        .drain_agent_outbox(&SelectiveRunner {
            settle_agent: agent_a.clone(),
            permanent_fail: true,
        })
        .await
        .expect("drain restart");
    // Stale-intent rule: device B's Steer, superseded by its later Restart, settles stale as a second failure.
    assert_eq!(restart_report.failed, 2);
    assert_eq!(
        lookup_phase(&daemon, &device_b, &shared_steer_rid).await,
        v1::ReceiptPhase::Failed
    );
    assert_eq!(
        lookup_phase(&daemon, &device_a, &shared_restart_rid).await,
        v1::ReceiptPhase::Failed
    );
    assert_eq!(
        lookup_phase(&daemon, &device_b, &shared_restart_rid).await,
        v1::ReceiptPhase::Accepted
    );

    let codex_route = v1::RouteTarget {
        environment_id: ids::ENV_LOCAL.into(),
        harness_key: ids::HARNESS_CODEX.into(),
        model_key: ids::MODEL_GPT5.into(),
        pool_key: ids::POOL_CODEX_ATLAS.into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    };
    // OD2 settled A's failed restart turn; reopen it so the next-turn route is deferred as before.
    let reopen_a = agent_a.clone();
    daemon
        .host(move |tx| {
            tx.internal()
                .agents
                .get_mut(&reopen_a)
                .expect("meta a")
                .turn_settled = false;
            let mut agent = tx.get::<v1::Agent>(&reopen_a).cloned().expect("agent a");
            agent.state = Some(v1::AgentState::Running as i32);
            tx.put(agent);
            Ok(())
        })
        .await
        .expect("host")
        .expect("reopen a");
    let gen_a = daemon.read(|s| s.get::<v1::Pin>(&agent_a).expect("pin a").generation);
    let gen_b = daemon.read(|s| s.get::<v1::Pin>(&agent_b).expect("pin b").generation);
    let shared_route_rid = rid();

    let route_a = daemon
        .submit(
            &device_a,
            v1::SetAgentRouteRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_route_rid.clone(),
                    target: Some(entity(&agent_a)),
                    expected_revision: 0,
                    device_id: DEVICE_A.into(),
                }),
                agent_id: agent_a.clone(),
                target_route: Some(codex_route.clone()),
                context_policy: Some(v1::ContextPolicy::Compact as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: gen_a,
                target_account_key: Some(ids::ACCOUNT_CODEX_TEAM.into()),
            },
        )
        .await
        .expect("device A next-turn route");
    assert_eq!(phase(&route_a), v1::ReceiptPhase::Accepted);

    let route_b = daemon
        .submit(
            &device_b,
            v1::SetAgentRouteRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_route_rid.clone(),
                    target: Some(entity(&agent_b)),
                    expected_revision: 0,
                    device_id: DEVICE_B.into(),
                }),
                agent_id: agent_b.clone(),
                // B already runs on `codex_route`, where an identical target is a Completed no-op; change effort so B defers a real switch.
                target_route: Some(v1::RouteTarget {
                    effort_key: Some("high".into()),
                    ..codex_route.clone()
                }),
                context_policy: Some(v1::ContextPolicy::Compact as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: gen_b,
                target_account_key: Some(ids::ACCOUNT_CODEX_TEAM.into()),
            },
        )
        .await
        .expect("device B next-turn route");
    assert_eq!(phase(&route_b), v1::ReceiptPhase::Accepted);

    let (turn_a, turn_gen_a) = daemon.read(|s| {
        let meta = s.internal.agents.get(&agent_a).expect("meta a");
        (meta.turn_id.clone(), meta.turn_generation)
    });
    let applied = daemon
        .turn_boundary(&agent_a, &turn_a, turn_gen_a, gen_a)
        .await
        .expect("turn boundary for agent_a");
    assert!(applied.is_some());
    assert_eq!(
        lookup_phase(&daemon, &device_a, &shared_route_rid).await,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        lookup_phase(&daemon, &device_b, &shared_route_rid).await,
        v1::ReceiptPhase::Accepted
    );

    let shared_superseded_rid = rid();
    let restart_a_for_reject = daemon
        .submit(
            &device_a,
            v1::RestartAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: rid(),
                    target: Some(entity(&agent_a)),
                    expected_revision: 0,
                    device_id: DEVICE_A.into(),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
            },
        )
        .await
        .expect("reset turn_settled on agent_a");
    assert_eq!(phase(&restart_a_for_reject), v1::ReceiptPhase::Accepted);
    let gen_a_next = daemon.read(|s| s.get::<v1::Pin>(&agent_a).expect("pin a").generation);

    let pending_a_reject = daemon
        .submit(
            &device_a,
            v1::SetAgentRouteRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_superseded_rid.clone(),
                    target: Some(entity(&agent_a)),
                    expected_revision: 0,
                    device_id: DEVICE_A.into(),
                }),
                agent_id: agent_a.clone(),
                // A now runs on `codex_route`; an effort change keeps this a real switch that can be superseded.
                target_route: Some(v1::RouteTarget {
                    effort_key: Some("high".into()),
                    ..codex_route.clone()
                }),
                context_policy: Some(v1::ContextPolicy::Compact as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: gen_a_next,
                target_account_key: Some(ids::ACCOUNT_CODEX_TEAM.into()),
            },
        )
        .await
        .expect("device A pending route to be superseded");
    assert_eq!(phase(&pending_a_reject), v1::ReceiptPhase::Accepted);

    let turn_b_current = daemon.active_turn(&agent_b).expect("active turn b").0;
    let msg_b_keep_ref = daemon
        .submit(
            &device_b,
            stage_for(DEVICE_B, target_b.clone(), "keep-accepted-on-b"),
        )
        .await
        .expect("stage b keep")
        .result
        .expect("staged ref b keep");
    let pending_b_keep = daemon
        .submit(
            &device_b,
            v1::SteerRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_superseded_rid.clone(),
                    target: Some(target_b.clone()),
                    expected_revision: 0,
                    device_id: DEVICE_B.into(),
                }),
                turn_id: turn_b_current,
                method: Some(v1::SteerMethod::SendNow as i32),
                message_ref: Some(msg_b_keep_ref),
                promote_item_id: None,
            },
        )
        .await
        .expect("device B steer sharing superseded rid");
    assert_eq!(phase(&pending_b_keep), v1::ReceiptPhase::Accepted);

    let superseding_a = daemon
        .submit(
            &device_a,
            v1::SetAgentRouteRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: rid(),
                    target: Some(entity(&agent_a)),
                    expected_revision: 0,
                    device_id: DEVICE_A.into(),
                }),
                agent_id: agent_a.clone(),
                target_route: Some(codex_route),
                context_policy: Some(v1::ContextPolicy::Fresh as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: gen_a_next,
                target_account_key: Some(ids::ACCOUNT_NORTH.into()),
            },
        )
        .await
        .expect("device A supersedes its pending route");
    assert_eq!(phase(&superseding_a), v1::ReceiptPhase::Accepted);
    assert_eq!(
        lookup_phase(&daemon, &device_a, &shared_superseded_rid).await,
        v1::ReceiptPhase::Rejected
    );
    assert_eq!(
        lookup_phase(&daemon, &device_b, &shared_superseded_rid).await,
        v1::ReceiptPhase::Accepted
    );

    let shared_reconcile_rid = rid();
    let rec_a = daemon
        .submit(
            &device_a,
            v1::RestartAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_reconcile_rid.clone(),
                    target: Some(entity(&agent_a)),
                    expected_revision: 0,
                    device_id: DEVICE_A.into(),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
            },
        )
        .await
        .expect("device A restart for reconcile");
    assert_eq!(phase(&rec_a), v1::ReceiptPhase::Accepted);
    let rec_b = daemon
        .submit(
            &device_b,
            v1::RestartAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_reconcile_rid.clone(),
                    target: Some(entity(&agent_b)),
                    expected_revision: 0,
                    device_id: DEVICE_B.into(),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
            },
        )
        .await
        .expect("device B restart for reconcile");
    assert_eq!(phase(&rec_b), v1::ReceiptPhase::Accepted);

    let reconcile_key_a =
        restart_intent_key(&agent_a, PRINCIPAL_SHARED, DEVICE_A, &shared_reconcile_rid);
    let reconcile_key_sql = reconcile_key_a.clone();
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "UPDATE outbox SET state = 'claimed', claim_generation = 1 WHERE intent_key = ?1",
                    params![reconcile_key_sql],
                )
                .expect("mark claimed");
            Ok(())
        })
        .await
        .expect("host")
        .expect("claimed");

    struct ReconcileConfirmRunner {
        confirm_key: String,
    }
    impl AgentRunner for ReconcileConfirmRunner {
        fn dispatch(&self, _intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
            Box::pin(async { Err(DispatchError::Transient("defer pending".into())) })
        }
        fn reconcile(&self, intent_key: &str) -> Io<'_, Result<ReconcileOutcome, DispatchError>> {
            let matched = intent_key == self.confirm_key;
            let key = intent_key.to_owned();
            Box::pin(async move {
                if matched {
                    Ok(ReconcileOutcome::Confirmed(DispatchAck::new(format!(
                        "confirmed-{key}"
                    ))))
                } else {
                    Ok(ReconcileOutcome::NotExecuted)
                }
            })
        }
    }

    let reconcile_report = daemon
        .drain_agent_outbox(&ReconcileConfirmRunner {
            confirm_key: reconcile_key_a,
        })
        .await
        .expect("drain reconcile");
    assert_eq!(reconcile_report.settled, 1);
    assert_eq!(
        lookup_phase(&daemon, &device_a, &shared_reconcile_rid).await,
        v1::ReceiptPhase::Completed
    );
    assert_eq!(
        lookup_phase(&daemon, &device_b, &shared_reconcile_rid).await,
        v1::ReceiptPhase::Accepted
    );

    let legacy_empty_dev_key = format!("restart:{agent_a}:legacy-empty-device");
    let legacy_payload = serde_json::to_vec(&AgentOutboxPayload::RestartAgent {
        agent_id: agent_a.clone(),
        thread_id: daemon.read(|s| s.get::<v1::Agent>(&agent_a).expect("a").thread_id.clone()),
        turn_id: "turn-legacy".into(),
        turn_generation: 1,
        context_policy: v1::ContextPolicy::Keep as i32,
        command_id: shared_reconcile_rid.clone(),
        actor: PRINCIPAL_SHARED.into(),
        device_id: String::new(),
        target_bytes: Vec::new(),
        result_ref_bytes: Vec::new(),
        revision: 99,
    })
    .expect("serialize legacy empty-device outbox");
    let legacy_key_sql = legacy_empty_dev_key.clone();
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, claim_generation, created_cursor)
                     VALUES (?1, 'restart_agent', 'agents', ?2, ?3, 'claimed', 1, 1)",
                    params![legacy_key_sql, agent_a, legacy_payload],
                )
                .expect("insert legacy claimed row");
            Ok(())
        })
        .await
        .expect("host")
        .expect("insert legacy");
    daemon
        .drain_agent_outbox(&ReconcileConfirmRunner {
            confirm_key: legacy_empty_dev_key,
        })
        .await
        .expect("drain legacy empty-device");
    assert_eq!(
        lookup_phase(&daemon, &device_b, &shared_reconcile_rid).await,
        v1::ReceiptPhase::Accepted,
        "legacy outbox payload with empty device_id must never overwrite Device B receipt"
    );

    shutdown(daemon);
}

#[tokio::test]
async fn upgrade_0004_to_0007_preserves_legacy_pairing_credential_scrub() {
    use sha2::Digest;

    const SECRET: &str = "legacy-upgrade-secret-7a91c3";
    const LEGACY_DEV: &str = "device-legacy-0004";

    let dir = TestDir::new("migration-pairing-scrub");
    let db_path = dir.path().join(DATABASE_FILE);
    let pair_rid = rid();
    let pair_target = v1::Target {
        environment_id: ENV.into(),
        owner_epoch: 0,
        ..Default::default()
    };
    let pair_req = v1::PairDeviceRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: pair_rid.clone(),
            target: Some(pair_target.clone()),
            expected_revision: 0,
            device_id: "desktop-local".into(),
        }),
        code_ref: Some(v1::Ref {
            kind: "pairing_codes".into(),
            id: "pair-000001".into(),
            revision: 1,
            environment_id: ENV.into(),
        }),
        identity: Some(v1::DeviceIdentity {
            device_id: LEGACY_DEV.into(),
            label: "Legacy iPad".into(),
            public_key: SECRET.into(),
            platform_key: "ipados".into(),
            ..Default::default()
        }),
    };
    let pair_receipt = v1::Receipt {
        client_request_id: pair_rid.clone(),
        target: Some(pair_target),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        revision: 1,
        result: Some(v1::Ref {
            kind: "devices".into(),
            id: LEGACY_DEV.into(),
            revision: 1,
            environment_id: ENV.into(),
        }),
        ..Default::default()
    };

    {
        let conn = Connection::open(&db_path).expect("open 0004 db");
        seed_0004_schema(&conn);
        conn.execute(
            "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at) VALUES (1, ?1, ?2, ?3)",
            params![ENV, STREAM_EPOCH, "2026-11-01T00:00:00Z"],
        )
        .expect("insert env");
        let dev = v1::Device {
            r#ref: Some(v1::Ref {
                kind: "devices".into(),
                id: LEGACY_DEV.into(),
                revision: 1,
                environment_id: ENV.into(),
            }),
            label: "Legacy iPad".into(),
            principal_id: "owner".into(),
            platform_key: "ipados".into(),
            revoked: false,
            ..Default::default()
        };
        conn.execute(
            "INSERT INTO entities (kind, id, body, updated_cursor) VALUES ('devices', ?1, ?2, 1)",
            params![LEGACY_DEV, dev.encode_to_vec()],
        )
        .expect("insert device");

        let legacy_sha: String = sha2::Sha256::digest(SECRET.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let mut internal = InternalState {
            sequence: 2,
            credential_verifier_version: 0,
            ..Default::default()
        };
        internal
            .device_credentials
            .insert(LEGACY_DEV.into(), legacy_sha);
        conn.execute(
            "INSERT INTO state_snapshots (key, cursor, body) VALUES ('internal', 1, ?1)",
            params![serde_json::to_string(&internal).expect("serialize internal")],
        )
        .expect("insert snapshot");

        insert_0004_receipt(
            &conn,
            "owner",
            "desktop-local",
            &pair_rid,
            v1::PairDeviceRequest::METHOD,
            &pair_req.encode_to_vec(),
            &pair_receipt.encode_to_vec(),
            1,
            0,
        );
    }

    let daemon = open_plain(&dir, ENV, clock());
    let row = read_receipt_row(&daemon, "owner", "desktop-local", &pair_rid);
    assert_eq!(row.is_legacy_pre_0006, 1);
    assert_eq!(row.command_digest, None);
    assert_eq!(row.provenance_unknown, 0);
    assert_eq!(
        count(
            &daemon,
            &format!(
                "SELECT COUNT(*) FROM receipts WHERE instr(request, CAST('{SECRET}' AS BLOB)) > 0"
            )
        ),
        0,
        "legacy plaintext secret must be scrubbed after 0004->0007 upgrade"
    );
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM receipts WHERE method = 'PairDeviceRequest' AND format_version = 1"
        ),
        1
    );
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM meta WHERE key = 'credential_scrub_pending' AND value = '0'"
        ),
        1
    );
    let canonical = akort_daemon::daemon::credential_digest(LEGACY_DEV, SECRET);
    assert_eq!(
        daemon.read(|s| s.internal.device_credentials.get(LEGACY_DEV).cloned()),
        Some(canonical)
    );
    shutdown(daemon);
}

#[tokio::test]
async fn upgrade_0004_to_0007_settles_legacy_deferred_outbox_and_route_switch() {
    use akort_daemon::state::AccountMeta;
    use std::collections::BTreeSet;

    let dir = TestDir::new("migration-legacy-deferred-settle");
    let db_path = dir.path().join(DATABASE_FILE);

    const AGENT_REJECT: &str = "agent-000003";

    let legacy_steer_rid = rid();
    let legacy_restart_rid = rid();
    let legacy_fail_rid = rid();
    let legacy_route_rid = rid();
    let legacy_route_reject_rid = rid();
    let unknown_prov_rid = rid();

    let steer_target = v1::Target {
        environment_id: ENV.into(),
        mission_id: Some(MISSION_ID.into()),
        thread_id: Some("thread-root".into()),
        entity_id: Some(AGENT_ROOT.into()),
        owner_epoch: 1,
        ..Default::default()
    };
    let restart_target = v1::Target {
        environment_id: ENV.into(),
        entity_id: Some(AGENT_ROOT.into()),
        owner_epoch: 1,
        ..Default::default()
    };
    let route_target = v1::Target {
        environment_id: ENV.into(),
        entity_id: Some(AGENT_WORKER.into()),
        owner_epoch: 1,
        ..Default::default()
    };
    let route_reject_target = v1::Target {
        environment_id: ENV.into(),
        entity_id: Some(AGENT_REJECT.into()),
        owner_epoch: 1,
        ..Default::default()
    };

    let codex_route = v1::RouteTarget {
        environment_id: ENV.into(),
        harness_key: "codex".into(),
        model_key: "gpt-5".into(),
        pool_key: "pool-codex".into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    };

    let accepted_receipt = |request_id: &str, target: v1::Target, cursor: u64| v1::Receipt {
        client_request_id: request_id.to_owned(),
        target: Some(target),
        phase: Some(v1::ReceiptPhase::Accepted as i32),
        revision: 1,
        committed_at: Some(v1::Cursor {
            environment_id: ENV.into(),
            stream_epoch: STREAM_EPOCH.into(),
            cursor,
        }),
        ..Default::default()
    };

    let legacy_steer_key = format!("steer:{AGENT_ROOT}:{legacy_steer_rid}");
    let legacy_restart_key = format!("restart:{AGENT_ROOT}:{legacy_restart_rid}");
    let legacy_fail_key = format!("restart:{AGENT_ROOT}:{legacy_fail_rid}");
    let unknown_outbox_key = format!("restart:{AGENT_ROOT}:{unknown_prov_rid}");

    {
        let conn = Connection::open(&db_path).expect("create 0004 db");
        seed_0004_schema(&conn);

        conn.execute(
            "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at) VALUES (1, ?1, ?2, ?3)",
            params![ENV, STREAM_EPOCH, "2026-11-01T00:00:00Z"],
        )
        .expect("insert environment");

        let entities: Vec<(&str, &str, Vec<u8>)> = vec![
            (
                "environments",
                ENV,
                v1::Environment {
                    r#ref: Some(v1::Ref {
                        kind: "environments".into(),
                        id: ENV.into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    name: "Upgrade Local".into(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "projects",
                PROJECT_ID,
                v1::Project {
                    r#ref: Some(v1::Ref {
                        kind: "projects".into(),
                        id: PROJECT_ID.into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    name: "atlas".into(),
                    workspace_ref: Some(v1::Ref {
                        kind: "workspaces".into(),
                        id: "atlas".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "missions",
                MISSION_ID,
                v1::Mission {
                    r#ref: Some(v1::Ref {
                        kind: "missions".into(),
                        id: MISSION_ID.into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    project_id: PROJECT_ID.into(),
                    title: "Pre-0006 deferred mission".into(),
                    root_id: AGENT_ROOT.into(),
                    pause_phase: Some(v1::PausePhase::Live as i32),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "harnesses",
                "codex",
                v1::Harness {
                    r#ref: Some(v1::Ref {
                        kind: "harnesses".into(),
                        id: "codex".into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    harness_key: "codex".into(),
                    label: "Codex".into(),
                    account_count: 2,
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "pools",
                "pool-codex",
                v1::Pool {
                    r#ref: Some(v1::Ref {
                        kind: "pools".into(),
                        id: "pool-codex".into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    pool_key: "pool-codex".into(),
                    harness_key: "codex".into(),
                    label: "Codex Pool".into(),
                    account_count: 2,
                }
                .encode_to_vec(),
            ),
            (
                "accounts",
                "acct-1",
                v1::Account {
                    r#ref: Some(v1::Ref {
                        kind: "accounts".into(),
                        id: "acct-1".into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    harness_key: "codex".into(),
                    label: "Account 1".into(),
                    status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                    health: Some(v1::AccountHealth::Healthy as i32),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "accounts",
                "acct-2",
                v1::Account {
                    r#ref: Some(v1::Ref {
                        kind: "accounts".into(),
                        id: "acct-2".into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    harness_key: "codex".into(),
                    label: "Account 2".into(),
                    status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                    health: Some(v1::AccountHealth::Healthy as i32),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "agents",
                AGENT_ROOT,
                v1::Agent {
                    r#ref: Some(v1::Ref {
                        kind: "agents".into(),
                        id: AGENT_ROOT.into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    thread_id: "thread-root".into(),
                    title: "Coordinator".into(),
                    role_key: "root".into(),
                    state: Some(v1::AgentState::Running as i32),
                    execution_environment_id: ENV.into(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "agents",
                AGENT_WORKER,
                v1::Agent {
                    r#ref: Some(v1::Ref {
                        kind: "agents".into(),
                        id: AGENT_WORKER.into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    parent_id: Some(AGENT_ROOT.into()),
                    thread_id: "thread-worker".into(),
                    title: "Worker".into(),
                    role_key: "implementer".into(),
                    state: Some(v1::AgentState::Running as i32),
                    execution_environment_id: ENV.into(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "agents",
                AGENT_REJECT,
                v1::Agent {
                    r#ref: Some(v1::Ref {
                        kind: "agents".into(),
                        id: AGENT_REJECT.into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    parent_id: Some(AGENT_ROOT.into()),
                    thread_id: "thread-reject".into(),
                    title: "Reject Worker".into(),
                    role_key: "implementer".into(),
                    state: Some(v1::AgentState::Running as i32),
                    execution_environment_id: ENV.into(),
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "pins",
                AGENT_ROOT,
                v1::Pin {
                    r#ref: Some(v1::Ref {
                        kind: "pins".into(),
                        id: AGENT_ROOT.into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    agent_id: AGENT_ROOT.into(),
                    route: Some(codex_route.clone()),
                    account_key: "acct-1".into(),
                    generation: 1,
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "pins",
                AGENT_WORKER,
                v1::Pin {
                    r#ref: Some(v1::Ref {
                        kind: "pins".into(),
                        id: AGENT_WORKER.into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    agent_id: AGENT_WORKER.into(),
                    route: Some(codex_route.clone()),
                    account_key: "acct-1".into(),
                    generation: 1,
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "pins",
                AGENT_REJECT,
                v1::Pin {
                    r#ref: Some(v1::Ref {
                        kind: "pins".into(),
                        id: AGENT_REJECT.into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    agent_id: AGENT_REJECT.into(),
                    route: Some(codex_route.clone()),
                    account_key: "acct-1".into(),
                    generation: 1,
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            (
                "devices",
                DEVICE_A,
                v1::Device {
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
                }
                .encode_to_vec(),
            ),
            (
                "devices",
                DEVICE_B,
                v1::Device {
                    r#ref: Some(v1::Ref {
                        kind: "devices".into(),
                        id: DEVICE_B.into(),
                        revision: 1,
                        environment_id: ENV.into(),
                    }),
                    label: "Device B".into(),
                    principal_id: PRINCIPAL_SHARED.into(),
                    platform_key: "android".into(),
                    revoked: false,
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
        ];

        for (kind, id, body) in entities {
            conn.execute(
                "INSERT INTO entities (kind, id, body, updated_cursor) VALUES (?1, ?2, ?3, 1)",
                params![kind, id, body],
            )
            .expect("insert entity");
        }

        let mut internal = InternalState {
            sequence: 20,
            credential_verifier_version: CREDENTIAL_VERIFIER_VERSION,
            ..Default::default()
        };
        internal.missions.insert(
            MISSION_ID.into(),
            MissionMeta {
                owner_epoch: 1,
                owner_environment_id: ENV.into(),
                checkpoint: None,
                runtime_mode: None,
                target_folders: Vec::new(),
                ..Default::default()
            },
        );
        for acct in ["acct-1", "acct-2"] {
            internal.accounts.insert(
                acct.into(),
                AccountMeta {
                    pool_key: "pool-codex".into(),
                    aimd_window: 8,
                    aimd_capacity: 8,
                    ..Default::default()
                },
            );
        }
        internal.agents.insert(
            AGENT_ROOT.into(),
            AgentMeta {
                mission_id: MISSION_ID.into(),
                turn_id: "turn-root-1".into(),
                turn_generation: 1,
                ordinal: 1,
                turn_settled: false,
                ..Default::default()
            },
        );
        internal.agents.insert(
            AGENT_WORKER.into(),
            AgentMeta {
                mission_id: MISSION_ID.into(),
                turn_id: "turn-worker-1".into(),
                turn_generation: 1,
                ordinal: 2,
                turn_settled: false,
                ..Default::default()
            },
        );
        internal.agents.insert(
            AGENT_REJECT.into(),
            AgentMeta {
                mission_id: MISSION_ID.into(),
                turn_id: "turn-reject-1".into(),
                turn_generation: 1,
                ordinal: 3,
                turn_settled: false,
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

        let mut internal_json = serde_json::to_value(&internal).expect("internal value");
        internal_json["agents"][AGENT_WORKER]["pending_route"] = serde_json::json!({
            "route_bytes": codex_route.encode_to_vec(),
            "account_key": "acct-2",
            "context_policy": v1::ContextPolicy::Compact as i32,
            "requested_generation": 1,
            "command_id": legacy_route_rid,
            "actor": PRINCIPAL_SHARED,
            "target_bytes": route_target.encode_to_vec(),
        });
        internal_json["agents"][AGENT_REJECT]["pending_route"] = serde_json::json!({
            "route_bytes": codex_route.encode_to_vec(),
            "account_key": "acct-2",
            "context_policy": v1::ContextPolicy::Compact as i32,
            "requested_generation": 1,
            "command_id": legacy_route_reject_rid,
            "actor": PRINCIPAL_SHARED,
            "target_bytes": route_reject_target.encode_to_vec(),
        });
        conn.execute(
            "INSERT INTO state_snapshots (key, cursor, body) VALUES ('internal', 7, ?1)",
            params![serde_json::to_string(&internal_json).expect("serialize pre-0006 snapshot")],
        )
        .expect("insert snapshot");

        let legacy_steer_payload = serde_json::to_vec(&serde_json::json!({
            "kind": "steer",
            "agent_id": AGENT_ROOT,
            "thread_id": "thread-root",
            "turn_id": "turn-root-1",
            "turn_generation": 1,
            "method": v1::SteerMethod::SendNow as i32,
            "payload_text": "legacy pre-0006 steer",
            "promoted_item_id": null,
            "command_id": legacy_steer_rid,
            "actor": PRINCIPAL_SHARED,
            "target_bytes": steer_target.encode_to_vec(),
            "result_ref_bytes": [],
            "revision": 1
        }))
        .expect("serialize pre-0006 steer payload");
        let legacy_restart_payload = serde_json::to_vec(&serde_json::json!({
            "kind": "restart_agent",
            "agent_id": AGENT_ROOT,
            "thread_id": "thread-root",
            "turn_id": "turn-root-1",
            "turn_generation": 2,
            "context_policy": v1::ContextPolicy::Keep as i32,
            "command_id": legacy_restart_rid,
            "actor": PRINCIPAL_SHARED,
            "target_bytes": restart_target.encode_to_vec(),
            "result_ref_bytes": [],
            "revision": 2
        }))
        .expect("serialize pre-0006 restart payload");
        let legacy_fail_payload = serde_json::to_vec(&serde_json::json!({
            "kind": "restart_agent",
            "agent_id": AGENT_ROOT,
            "thread_id": "thread-root",
            "turn_id": "turn-root-1",
            "turn_generation": 2,
            "context_policy": v1::ContextPolicy::Fresh as i32,
            "command_id": legacy_fail_rid,
            "actor": PRINCIPAL_SHARED,
            "target_bytes": restart_target.encode_to_vec(),
            "result_ref_bytes": [],
            "revision": 2
        }))
        .expect("serialize pre-0006 permanent-fail payload");
        let unknown_restart_payload = serde_json::to_vec(&serde_json::json!({
            "kind": "restart_agent",
            "agent_id": AGENT_ROOT,
            "thread_id": "thread-root",
            "turn_id": "turn-root-1",
            "turn_generation": 3,
            "context_policy": v1::ContextPolicy::Keep as i32,
            "command_id": unknown_prov_rid,
            "actor": PRINCIPAL_SHARED,
            "target_bytes": restart_target.encode_to_vec(),
            "result_ref_bytes": [],
            "revision": 3
        }))
        .expect("serialize unknown-prov payload");

        conn.execute(
            "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, claim_generation, created_cursor)
             VALUES (?1, ?2, 'agents', ?3, ?4, 'pending', 0, 2)",
            params![legacy_steer_key, OUTBOX_KIND_STEER, AGENT_ROOT, legacy_steer_payload],
        )
        .expect("insert legacy steer outbox");
        conn.execute(
            "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, claim_generation, created_cursor)
             VALUES (?1, ?2, 'agents', ?3, ?4, 'claimed', 1, 3)",
            params![legacy_restart_key, OUTBOX_KIND_RESTART_AGENT, AGENT_ROOT, legacy_restart_payload],
        )
        .expect("insert legacy restart outbox");
        conn.execute(
            "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, claim_generation, created_cursor)
             VALUES (?1, ?2, 'agents', ?3, ?4, 'pending', 0, 4)",
            params![legacy_fail_key, OUTBOX_KIND_RESTART_AGENT, AGENT_ROOT, legacy_fail_payload],
        )
        .expect("insert legacy permanent-fail outbox");
        conn.execute(
            "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, claim_generation, created_cursor)
             VALUES (?1, ?2, 'agents', ?3, ?4, 'pending', 0, 7)",
            params![unknown_outbox_key, OUTBOX_KIND_RESTART_AGENT, AGENT_ROOT, unknown_restart_payload],
        )
        .expect("insert unknown prov outbox");

        let steer_rec = accepted_receipt(&legacy_steer_rid, steer_target.clone(), 2);
        let restart_rec = accepted_receipt(&legacy_restart_rid, restart_target.clone(), 3);
        let fail_rec = accepted_receipt(&legacy_fail_rid, restart_target.clone(), 4);
        let route_rec = accepted_receipt(&legacy_route_rid, route_target.clone(), 5);
        let route_reject_rec =
            accepted_receipt(&legacy_route_reject_rid, route_reject_target.clone(), 6);
        let unknown_rec = accepted_receipt(&unknown_prov_rid, restart_target.clone(), 7);

        insert_0004_receipt(
            &conn,
            PRINCIPAL_SHARED,
            DEVICE_A,
            &legacy_steer_rid,
            v1::SteerRequest::METHOD,
            b"legacy-steer-req",
            &steer_rec.encode_to_vec(),
            2,
            RECEIPT_FORMAT_VERSION,
        );
        insert_0004_receipt(
            &conn,
            PRINCIPAL_SHARED,
            DEVICE_A,
            &legacy_restart_rid,
            v1::RestartAgentRequest::METHOD,
            b"legacy-restart-req",
            &restart_rec.encode_to_vec(),
            3,
            RECEIPT_FORMAT_VERSION,
        );
        insert_0004_receipt(
            &conn,
            PRINCIPAL_SHARED,
            DEVICE_A,
            &legacy_fail_rid,
            v1::RestartAgentRequest::METHOD,
            b"legacy-fail-req",
            &fail_rec.encode_to_vec(),
            4,
            RECEIPT_FORMAT_VERSION,
        );
        insert_0004_receipt(
            &conn,
            PRINCIPAL_SHARED,
            DEVICE_A,
            &legacy_route_rid,
            v1::SetAgentRouteRequest::METHOD,
            b"legacy-route-req",
            &route_rec.encode_to_vec(),
            5,
            RECEIPT_FORMAT_VERSION,
        );
        insert_0004_receipt(
            &conn,
            PRINCIPAL_SHARED,
            DEVICE_A,
            &legacy_route_reject_rid,
            v1::SetAgentRouteRequest::METHOD,
            b"legacy-route-reject-req",
            &route_reject_rec.encode_to_vec(),
            6,
            RECEIPT_FORMAT_VERSION,
        );
        insert_0004_receipt(
            &conn,
            PRINCIPAL_SHARED,
            "",
            &unknown_prov_rid,
            v1::RestartAgentRequest::METHOD,
            b"legacy-unknown-req",
            &unknown_rec.encode_to_vec(),
            7,
            RECEIPT_FORMAT_VERSION,
        );
    }

    let daemon = open_plain(&dir, ENV, clock());

    let loaded_pending = daemon
        .read(|s| {
            s.internal
                .agents
                .get(AGENT_WORKER)
                .and_then(|m| m.pending_route.clone())
        })
        .expect("legacy PendingRouteSwitch loaded after 0004->0007");
    assert_eq!(loaded_pending.device_id, "");
    assert_eq!(loaded_pending.command_id, legacy_route_rid);

    let device_a = daemon
        .authenticate(
            Some(PRINCIPAL_SHARED),
            Some(DEVICE_A),
            Some("secret-device-a"),
            false,
        )
        .expect("auth device A");
    let device_b = daemon
        .authenticate(
            Some(PRINCIPAL_SHARED),
            Some(DEVICE_B),
            Some("secret-device-b"),
            false,
        )
        .expect("auth device B");

    let stage_bytes = b"post-0006-device-b-steer".to_vec();
    let msg_b_ref = daemon
        .submit(
            &device_b,
            v1::StageBatchRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: rid(),
                    target: Some(steer_target.clone()),
                    expected_revision: 0,
                    device_id: DEVICE_B.into(),
                }),
                batch_id: rid(),
                purpose: Some(v1::StagePurpose::MessageBody as i32),
                ordinal: 0,
                chunk: stage_bytes.clone(),
                final_chunk: true,
                digest: akort_daemon::staging::digest(&stage_bytes),
            },
        )
        .await
        .expect("stage device B steer")
        .result
        .expect("staged ref");

    let dev_b_steer = daemon
        .submit(
            &device_b,
            v1::SteerRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: legacy_steer_rid.clone(),
                    target: Some(steer_target),
                    expected_revision: 0,
                    device_id: DEVICE_B.into(),
                }),
                turn_id: "turn-root-1".into(),
                method: Some(v1::SteerMethod::SendNow as i32),
                message_ref: Some(msg_b_ref),
                promote_item_id: None,
            },
        )
        .await
        .expect("device B post-0006 steer sharing legacy rid");
    assert_eq!(phase(&dev_b_steer), v1::ReceiptPhase::Accepted);

    let dev_b_route = daemon
        .submit(
            &device_b,
            v1::SetAgentRouteRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: legacy_route_rid.clone(),
                    target: Some(v1::Target {
                        environment_id: ENV.into(),
                        entity_id: Some(AGENT_ROOT.into()),
                        owner_epoch: 1,
                        ..Default::default()
                    }),
                    expected_revision: 0,
                    device_id: DEVICE_B.into(),
                }),
                agent_id: AGENT_ROOT.into(),
                target_route: Some(codex_route),
                context_policy: Some(v1::ContextPolicy::Compact as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: 1,
                target_account_key: Some("acct-2".into()),
            },
        )
        .await
        .expect("device B post-0006 pending route sharing legacy rid");
    assert_eq!(phase(&dev_b_route), v1::ReceiptPhase::Accepted);

    let dev_b_restart = daemon
        .submit(
            &device_b,
            v1::RestartAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: legacy_restart_rid.clone(),
                    target: Some(restart_target.clone()),
                    expected_revision: 0,
                    device_id: DEVICE_B.into(),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
            },
        )
        .await
        .expect("device B post-0006 restart sharing legacy rid");
    assert_eq!(phase(&dev_b_restart), v1::ReceiptPhase::Accepted);

    let dev_b_fail = daemon
        .submit(
            &device_b,
            v1::RestartAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: legacy_fail_rid.clone(),
                    target: Some(restart_target.clone()),
                    expected_revision: 0,
                    device_id: DEVICE_B.into(),
                }),
                context_policy: Some(v1::ContextPolicy::Fresh as i32),
            },
        )
        .await
        .expect("device B post-0006 restart sharing legacy fail rid");
    assert_eq!(phase(&dev_b_fail), v1::ReceiptPhase::Accepted);

    let dev_b_route_reject = daemon
        .submit(
            &device_b,
            v1::RestartAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: legacy_route_reject_rid.clone(),
                    target: Some(restart_target),
                    expected_revision: 0,
                    device_id: DEVICE_B.into(),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
            },
        )
        .await
        .expect("device B post-0006 restart sharing legacy route-reject rid");
    assert_eq!(phase(&dev_b_route_reject), v1::ReceiptPhase::Accepted);

    struct LegacyOnlyRunner {
        dispatch_ok: BTreeSet<String>,
        dispatch_perm_fail: BTreeSet<String>,
        reconcile_confirm: BTreeSet<String>,
    }
    impl AgentRunner for LegacyOnlyRunner {
        fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
            let ok = self.dispatch_ok.contains(&intent.intent_key);
            let perm_fail = self.dispatch_perm_fail.contains(&intent.intent_key);
            let key = intent.intent_key;
            Box::pin(async move {
                if ok {
                    Ok(DispatchAck::new(format!("ack-{key}")))
                } else if perm_fail {
                    Err(DispatchError::Permanent("legacy permanent fail".into()))
                } else {
                    Err(DispatchError::Transient("defer post-0006 device B".into()))
                }
            })
        }
        fn reconcile(&self, intent_key: &str) -> Io<'_, Result<ReconcileOutcome, DispatchError>> {
            let confirmed = self.reconcile_confirm.contains(intent_key);
            let key = intent_key.to_owned();
            Box::pin(async move {
                if confirmed {
                    Ok(ReconcileOutcome::Confirmed(DispatchAck::new(format!(
                        "confirmed-{key}"
                    ))))
                } else {
                    Ok(ReconcileOutcome::NotExecuted)
                }
            })
        }
    }

    let report = daemon
        .drain_agent_outbox(&LegacyOnlyRunner {
            dispatch_ok: BTreeSet::from([legacy_steer_key, unknown_outbox_key]),
            dispatch_perm_fail: BTreeSet::from([legacy_fail_key]),
            reconcile_confirm: BTreeSet::from([legacy_restart_key]),
        })
        .await
        .expect("drain legacy outbox");
    assert_eq!(report.settled, 3);
    // Stale-intent rule: device B's Steer and two Restarts, superseded by its last Restart, settle stale.
    assert_eq!(report.failed, 4);
    // Stale-intent rule: only device B's last Restart is still deferred.
    assert_eq!(report.retryable, 1);

    let applied_pin = daemon
        .turn_boundary(AGENT_WORKER, "turn-worker-1", 1, 1)
        .await
        .expect("turn boundary for legacy pending route")
        .expect("legacy pending route applied");
    assert_eq!(applied_pin.account_key, "acct-2");
    assert_eq!(applied_pin.generation, 2);

    let stop_reject = daemon
        .submit(
            &device_a,
            v1::StopAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: rid(),
                    target: Some(route_reject_target),
                    expected_revision: 0,
                    device_id: DEVICE_A.into(),
                }),
                turn_id: "turn-reject-1".into(),
            },
        )
        .await
        .expect("stop agent to reject legacy pending route");
    assert_eq!(phase(&stop_reject), v1::ReceiptPhase::Completed);

    async fn receipt_phase(
        daemon: &AkortDaemon,
        actor: &Actor,
        request_id: &str,
    ) -> v1::ReceiptPhase {
        match daemon
            .get_receipt(
                actor,
                v1::ReceiptQuery {
                    environment_id: ENV.into(),
                    device_id: actor.device.clone(),
                    client_request_id: request_id.to_owned(),
                },
            )
            .await
            .expect("get_receipt")
            .lookup
        {
            Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => phase(&receipt),
            other => panic!("expected receipt, got {other:?}"),
        }
    }

    assert_eq!(
        receipt_phase(&daemon, &device_a, &legacy_steer_rid).await,
        v1::ReceiptPhase::Completed,
        "pre-0006 Steer receipt must settle to Completed after 0004->0007 upgrade"
    );
    assert_eq!(
        receipt_phase(&daemon, &device_a, &legacy_restart_rid).await,
        v1::ReceiptPhase::Completed,
        "pre-0006 RestartAgent receipt must settle to Completed after 0004->0007 upgrade"
    );
    assert_eq!(
        receipt_phase(&daemon, &device_a, &legacy_fail_rid).await,
        v1::ReceiptPhase::Failed,
        "pre-0006 permanently failed outbox receipt must settle to Failed after 0004->0007 upgrade"
    );
    assert_eq!(
        receipt_phase(&daemon, &device_a, &legacy_route_rid).await,
        v1::ReceiptPhase::Completed,
        "pre-0006 PendingRouteSwitch receipt must settle to Completed after 0004->0007 upgrade"
    );
    assert_eq!(
        receipt_phase(&daemon, &device_a, &legacy_route_reject_rid).await,
        v1::ReceiptPhase::Rejected,
        "pre-0006 stopped PendingRouteSwitch receipt must settle to Rejected after 0004->0007 upgrade"
    );

    async fn receipt_issue(
        daemon: &AkortDaemon,
        actor: &Actor,
        request_id: &str,
    ) -> (v1::ReceiptPhase, Option<i32>) {
        match daemon
            .get_receipt(
                actor,
                v1::ReceiptQuery {
                    environment_id: ENV.into(),
                    device_id: actor.device.clone(),
                    client_request_id: request_id.to_owned(),
                },
            )
            .await
            .expect("get_receipt")
            .lookup
        {
            Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => {
                (phase(&receipt), receipt.issue.and_then(|issue| issue.code))
            }
            other => panic!("expected receipt, got {other:?}"),
        }
    }

    // Stale-intent rule: StaleTurn, not the legacy-settlement code, proves the legacy path never touched these receipts.
    let stale = (
        v1::ReceiptPhase::Failed,
        Some(v1::IssueCode::StaleTurn as i32),
    );
    let legacy_settlement_code = Some(v1::IssueCode::ProviderFailure as i32);
    for (request_id, message) in [
        (
            &legacy_steer_rid,
            "legacy Steer settlement must never touch Device B's post-0006 receipt",
        ),
        (
            &legacy_restart_rid,
            "legacy RestartAgent settlement must never touch Device B's post-0006 receipt",
        ),
        (
            &legacy_fail_rid,
            "legacy Failed outbox settlement must never touch Device B's post-0006 receipt",
        ),
    ] {
        let seen = receipt_issue(&daemon, &device_b, request_id).await;
        assert_eq!(seen, stale, "{message}");
        assert_ne!(seen.1, legacy_settlement_code, "{message}");
    }
    assert_eq!(
        receipt_phase(&daemon, &device_b, &legacy_route_rid).await,
        v1::ReceiptPhase::Accepted,
        "legacy PendingRouteSwitch settlement must never touch Device B's post-0006 receipt"
    );
    assert_eq!(
        receipt_phase(&daemon, &device_b, &legacy_route_reject_rid).await,
        v1::ReceiptPhase::Accepted,
        "legacy Rejected PendingRouteSwitch settlement must never touch Device B's post-0006 receipt"
    );

    let unknown_row = read_receipt_row(&daemon, PRINCIPAL_SHARED, "", &unknown_prov_rid);
    assert_eq!(unknown_row.provenance_unknown, 1);
    let unknown_decoded = v1::Receipt::decode(unknown_row.receipt.as_slice()).expect("decode");
    assert_eq!(
        phase(&unknown_decoded),
        v1::ReceiptPhase::Accepted,
        "provenance_unknown=1 legacy receipt must never be settled"
    );

    shutdown(daemon);
}

#[tokio::test]
async fn mesh_runtime_0009_enforces_reserved_ids_transfer_pairing_and_proc_states() {
    let dir = TestDir::new("migration-0009");
    let daemon = open_plain(&dir, ENV, clock());
    let outcomes = daemon
        .host(|tx| {
            let run = |sql: &str| tx.sql.execute(sql, []).is_ok();
            Ok(vec![
                (
                    "paired device",
                    run("INSERT INTO device_keys VALUES ('phone', 'owner', zeroblob(32), zeroblob(32), x'00', '[\"read\"]', 1, 0)"),
                    true,
                ),
                (
                    "peer: device ids are reserved",
                    run("INSERT INTO device_keys VALUES ('peer:env-b', 'owner', zeroblob(32), randomblob(32), x'00', '[]', 1, 0)"),
                    false,
                ),
                (
                    "short public key",
                    run("INSERT INTO mesh_peer_pins (env_id, ed25519_pub, noise_x25519_pub, sealing_x25519_pub, linked_at) VALUES ('env-b', zeroblob(31), zeroblob(32), zeroblob(32), 1)"),
                    false,
                ),
                (
                    "transfer without successor",
                    run("INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, transfer_id, updated_at_ms) VALUES ('acct', 'env', 1, 'draining', 't1', 1)"),
                    false,
                ),
                (
                    "recorded transfer",
                    run("INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, transfer_id, successor_env_id, updated_at_ms) VALUES ('acct', 'env', 1, 'draining', 't1', 'env-b', 1)"),
                    true,
                ),
                (
                    "unknown quarantine state",
                    run("INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state) VALUES ('d', 'a', 'peer_receive', 'done')"),
                    false,
                ),
                (
                    "unknown dispatch credential kind",
                    run("INSERT INTO dispatch_credentials (dispatch_id, credential_id, kind, expires_at_ms) VALUES ('d', 'c', 'bearer', 1)"),
                    false,
                ),
                (
                    "reserved promotion with proc identity",
                    run("INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id, peer_env_id, owner_epoch, dispatch_fence, base_sha, dispatched_sha, lease_expires_at, state, promotion_state, updated_cursor, promotion_proc_state, promotion_cgroup_path) VALUES ('d', 'm', 'l', 'a', 'p', 1, 1, 'b', 'd', 0, 'running', 'reserved', 0, 'gated', '/sys/fs/cgroup/x')"),
                    true,
                ),
                (
                    "unknown proc state",
                    run("UPDATE remote_dispatches SET promotion_proc_state = 'zombie' WHERE dispatch_id = 'd'"),
                    false,
                ),
            ])
        })
        .await
        .expect("host")
        .expect("decide");
    for (name, accepted, expected) in outcomes {
        assert_eq!(accepted, expected, "{name}");
    }
    let applied: i64 = daemon
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE version = 9",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .expect("schema_migrations");
    assert_eq!(applied, 1);
    shutdown(daemon);
    let reopened = open_plain(&dir, ENV, clock());
    let grant = reopened
        .mesh()
        .device_grant("phone")
        .expect("boot reconcile loads device_keys");
    assert!(grant.scopes.contains(akort_daemon::mesh::Scope::Read));
    assert!(!grant.scopes.contains(akort_daemon::mesh::Scope::Write));
    shutdown(reopened);
}

#[tokio::test]
async fn activation_cas_activates_once_and_rejects_replay_under_0009_checks() {
    use akort_daemon::mesh::{Activation, activate_credential_owner};
    let dir = TestDir::new("migration-0009-activation");
    let daemon = open_plain(&dir, ENV, clock());
    let outcome = daemon
        .host(|tx| {
            let sql = tx.sql();
            sql.execute(
                "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, updated_at_ms)
                 VALUES ('acct', 'env-old', 3, 'active', 1)",
                [],
            )
            .expect("successor's view of the account");
            let outbound_draining = sql
                .execute(
                    "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, transfer_id, successor_env_id, updated_at_ms)
                     VALUES ('other', 'env', 1, 'draining', 't9', 'env-b', 1)",
                    [],
                )
                .is_ok();
            let activation = Activation {
                account_key: "acct",
                self_env_id: ENV,
                old_owner_env_id: "env-old",
                transfer_id: "t1",
                old_epoch: 3,
                updated_at_ms: 2,
            };
            let first = activate_credential_owner(sql, &activation).expect("cas");
            let replay = activate_credential_owner(sql, &activation).expect("cas");
            let stale = activate_credential_owner(
                sql,
                &Activation {
                    transfer_id: "t2",
                    ..activation
                },
            )
            .expect("cas");
            let row: (String, i64, String, Option<String>, Option<String>) = sql
                .query_row(
                    "SELECT owner_env_id, owner_epoch, state, transfer_id, successor_env_id
                     FROM credential_accounts WHERE account_key = 'acct'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                )
                .expect("row");
            Ok((outbound_draining, first, replay, stale, row))
        })
        .await
        .expect("host")
        .expect("decide");
    let (outbound_draining, first, replay, stale, row) = outcome;
    assert!(
        outbound_draining,
        "an outbound transfer records both transfer_id and successor"
    );
    assert!(first, "the CAS activates exactly once");
    assert!(!replay, "the same proof cannot activate twice");
    assert!(
        !stale,
        "a proof for the old epoch cannot activate after the epoch moved"
    );
    assert_eq!(
        row,
        (
            ENV.to_owned(),
            4,
            "awaiting_reauth".to_owned(),
            Some("t1".to_owned()),
            None
        )
    );
    shutdown(daemon);
}

fn credential_fence_outcomes(conn: &Connection) -> Vec<(&'static str, bool)> {
    let run = |sql: &str| conn.execute(sql, []).is_ok();
    vec![
        (
            "kind is fixed at enrollment",
            run("UPDATE credential_accounts SET kind = 'static' WHERE account_key = 'acct'"),
        ),
        (
            "unknown kind",
            run(
                "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, kind, updated_at_ms) VALUES ('bad', 'env', 1, 'active', 'cli', 1)",
            ),
        ),
        (
            "first issuance",
            run(
                "INSERT INTO credential_issuances (account_key, peer_env_id, owner_epoch, grant_generation, token_generation, token_revision, expires_at_ms) VALUES ('acct', 'env-b', 1, 1, 1, 1, 10)",
            ),
        ),
        (
            "duplicate issuance tuple",
            run(
                "INSERT INTO credential_issuances (account_key, peer_env_id, owner_epoch, grant_generation, token_generation, token_revision, expires_at_ms) VALUES ('acct', 'env-b', 1, 1, 1, 2, 20)",
            ),
        ),
    ]
}

fn assert_credential_fences(conn: &Connection) {
    let (kind, revision): (String, i64) = conn
        .query_row(
            "SELECT kind, token_revision FROM credential_accounts WHERE account_key = 'acct'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("0009-shaped row survives 0010");
    assert_eq!((kind.as_str(), revision), ("oauth_lease", 0));
    assert_eq!(
        credential_fence_outcomes(conn),
        vec![
            ("kind is fixed at enrollment", false),
            ("unknown kind", false),
            ("first issuance", true),
            ("duplicate issuance tuple", false),
        ]
    );
    let index: String = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'credential_issuances'
               AND name = 'credential_issuances_peer_expiry_idx'",
            [],
            |row| row.get(0),
        )
        .expect("peer/expiry index");
    assert_eq!(index, "credential_issuances_peer_expiry_idx");
}

#[tokio::test]
async fn credential_fences_0010_on_a_fresh_db() {
    let dir = TestDir::new("migration-0010-fresh");
    let daemon = open_plain(&dir, ENV, clock());
    shutdown(daemon);
    let conn = Connection::open(dir.path().join(akort_daemon::storage::DATABASE_FILE)).expect("db");
    conn.execute(
        "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, updated_at_ms)
         VALUES ('acct', 'env', 1, 'active', 1)",
        [],
    )
    .expect("account defaults to oauth_lease");
    assert_credential_fences(&conn);
}

#[tokio::test]
async fn credential_fences_0010_upgrade_from_0009() {
    let dir = TestDir::new("migration-0010-upgrade");
    shutdown(open_plain(&dir, ENV, clock()));
    {
        // Roll the database back to its 0009 shape, with a pre-0010 credential row.
        let conn =
            Connection::open(dir.path().join(akort_daemon::storage::DATABASE_FILE)).expect("db");
        conn.execute_batch(
            "DROP TRIGGER credential_accounts_kind_immutable;
             DROP TABLE credential_issuances;
             ALTER TABLE credential_accounts DROP COLUMN kind;
             ALTER TABLE credential_accounts DROP COLUMN token_revision;
             ALTER TABLE credential_accounts DROP COLUMN activation_acked_at_ms;
             ALTER TABLE credential_accounts DROP COLUMN activated_transfer_id;
             DELETE FROM schema_migrations WHERE version = 10;
             INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, updated_at_ms)
             VALUES ('acct', 'env', 1, 'active', 1);",
        )
        .expect("0009 shape");
    }
    shutdown(open_plain(&dir, ENV, clock()));
    let conn = Connection::open(dir.path().join(akort_daemon::storage::DATABASE_FILE)).expect("db");
    let applied: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 10",
            [],
            |row| row.get(0),
        )
        .expect("migration row");
    assert_eq!(applied, 1);
    assert_credential_fences(&conn);
}

const PEER_DISPATCH: &str =
    "INSERT INTO dispatch_worktrees (dispatch_id, repo_id, trust_profile, slot_id,
     origin_env_id, lease_expires_at, state, last_contact_ms)
     VALUES ('d1', 'repo', 'trusted', 'pool-0', 'env-a', 10, 'running', 1)";

fn assert_peer_lane_fence(conn: &Connection) {
    let defaults: (i64, i64) = conn
        .query_row(
            "SELECT owner_epoch, dispatch_fence FROM dispatch_worktrees WHERE dispatch_id = 'd1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("pre-0011 row survives 0011");
    assert_eq!(defaults, (1, 0));
    let run = |sql: &str| conn.execute(sql, []).is_ok();
    assert!(run(
        "UPDATE dispatch_worktrees SET owner_epoch = 2, dispatch_fence = 5, lane_id = 'l',
           attempt_id = 'a', tip_sha = 't', exit_code = 0 WHERE dispatch_id = 'd1'"
    ));
    assert!(
        run("UPDATE dispatch_worktrees SET dispatch_fence = 5 WHERE dispatch_id = 'd1'"),
        "an equal fence is not a decrease"
    );
    assert!(
        !run("UPDATE dispatch_worktrees SET dispatch_fence = 4 WHERE dispatch_id = 'd1'"),
        "the fence never decreases"
    );
    assert!(
        !run("UPDATE dispatch_worktrees SET owner_epoch = 1 WHERE dispatch_id = 'd1'"),
        "the epoch never decreases"
    );
    assert!(
        !run(
            "UPDATE dispatch_worktrees SET owner_epoch = 0, dispatch_fence = 9 WHERE dispatch_id = 'd1'"
        ),
        "the epoch is at least 1"
    );
    let kept: (i64, i64) = conn
        .query_row(
            "SELECT owner_epoch, dispatch_fence FROM dispatch_worktrees WHERE dispatch_id = 'd1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("row");
    assert_eq!(kept, (2, 5));
    let column: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('remote_dispatches') WHERE name = 'worktree_path'",
            [],
            |row| row.get(0),
        )
        .expect("pragma");
    assert_eq!(
        column, 1,
        "origin staging rows persist the validated worktree"
    );
}

#[tokio::test]
async fn peer_lane_0011_on_a_fresh_db() {
    let dir = TestDir::new("migration-0011-fresh");
    shutdown(open_plain(&dir, ENV, clock()));
    let conn = Connection::open(dir.path().join(akort_daemon::storage::DATABASE_FILE)).expect("db");
    conn.execute(PEER_DISPATCH, []).expect("dispatch row");
    assert_peer_lane_fence(&conn);
}

#[tokio::test]
async fn peer_lane_0011_upgrade_from_0010() {
    let dir = TestDir::new("migration-0011-upgrade");
    shutdown(open_plain(&dir, ENV, clock()));
    {
        // Roll the database back to its 0010 shape, with a pre-0011 peer dispatch row.
        let conn =
            Connection::open(dir.path().join(akort_daemon::storage::DATABASE_FILE)).expect("db");
        conn.execute_batch(ROLLBACK_0011).expect("0010 shape");
        conn.execute(PEER_DISPATCH, [])
            .expect("pre-0011 dispatch row");
    }
    let conn = reopen_and_migrate(&dir);
    assert_peer_lane_fence(&conn);
    assert_peer_lane_schema(&conn);
}

/// Everything 0011 adds, dropped in dependency order (triggers and indexes before their columns).
const ROLLBACK_0011: &str = "
    DROP TRIGGER dispatch_worktrees_fence_monotonic;
    DROP TRIGGER remote_dispatches_terminal_needs_evidence;
    DROP TRIGGER remote_dispatches_return_identity_immutable;
    DROP TRIGGER remote_dispatches_snapshot_immutable;
    DROP TRIGGER quarantine_attempts_binding_immutable;
    DROP TRIGGER peer_outbox_payload_immutable;
    DROP INDEX remote_dispatches_state_idx;
    DROP INDEX remote_dispatches_wip_gc_idx;
    DROP INDEX quarantine_attempts_gc_idx;
    DROP INDEX dispatch_worktrees_slot_held_idx;
    DROP INDEX remote_commands_dispatch_idx;
    DROP INDEX remote_commands_unproven_idx;
    DROP TABLE mesh_roots_seen;
    ALTER TABLE dispatch_worktrees DROP COLUMN owner_epoch;
    ALTER TABLE dispatch_worktrees DROP COLUMN dispatch_fence;
    ALTER TABLE dispatch_worktrees DROP COLUMN lane_id;
    ALTER TABLE dispatch_worktrees DROP COLUMN attempt_id;
    ALTER TABLE dispatch_worktrees DROP COLUMN tip_sha;
    ALTER TABLE dispatch_worktrees DROP COLUMN exit_code;
    ALTER TABLE dispatch_worktrees DROP COLUMN return_upload;
    ALTER TABLE dispatch_worktrees DROP COLUMN slot_released_at_ms;
    ALTER TABLE dispatch_worktrees DROP COLUMN failure_detail;
    ALTER TABLE remote_dispatches DROP COLUMN worktree_path;
    ALTER TABLE remote_dispatches DROP COLUMN include_untracked;
    ALTER TABLE remote_dispatches DROP COLUMN repo_common_dir;
    ALTER TABLE remote_dispatches DROP COLUMN wip_pack;
    ALTER TABLE remote_dispatches DROP COLUMN wip_removed_at_ms;
    ALTER TABLE remote_dispatches DROP COLUMN start_request;
    ALTER TABLE remote_dispatches DROP COLUMN start_acked_at_ms;
    ALTER TABLE remote_dispatches DROP COLUMN cancel_origin;
    ALTER TABLE remote_dispatches DROP COLUMN return_id;
    ALTER TABLE remote_dispatches DROP COLUMN return_attempt_id;
    ALTER TABLE remote_dispatches DROP COLUMN failure_reason;
    ALTER TABLE remote_dispatches DROP COLUMN peer_exit_proven_at_ms;
    ALTER TABLE remote_dispatches DROP COLUMN operator_confirmed_at_ms;
    ALTER TABLE quarantine_attempts DROP COLUMN origin_env_id;
    ALTER TABLE quarantine_attempts DROP COLUMN repo_id;
    ALTER TABLE quarantine_attempts DROP COLUMN owner_epoch;
    ALTER TABLE quarantine_attempts DROP COLUMN dispatch_fence;
    ALTER TABLE quarantine_attempts DROP COLUMN ref_name;
    ALTER TABLE quarantine_attempts DROP COLUMN pack_names;
    ALTER TABLE quarantine_attempts DROP COLUMN staged_at_ms;
    ALTER TABLE quarantine_attempts DROP COLUMN pinned_at_ms;
    ALTER TABLE quarantine_attempts DROP COLUMN gc_due_at_ms;
    ALTER TABLE quarantine_attempts DROP COLUMN gc_claimed_at_ms;
    ALTER TABLE quarantine_attempts DROP COLUMN gc_done_at_ms;
    ALTER TABLE quarantine_attempts DROP COLUMN pin_ed25519;
    ALTER TABLE remote_commands DROP COLUMN dispatch_id;
    ALTER TABLE remote_commands DROP COLUMN slot_claim;
    ALTER TABLE remote_commands DROP COLUMN exec_spec;
    ALTER TABLE remote_commands DROP COLUMN request_sha256;
    DELETE FROM schema_migrations WHERE version = 11;";

const TERMINAL_STATES: [&str; 5] = [
    "completed",
    "no_change",
    "cancelled",
    "failed",
    "dispatch_orphaned_on_offline_peer",
];

fn db(dir: &TestDir) -> Connection {
    Connection::open(dir.path().join(DATABASE_FILE)).expect("db")
}

fn fresh_db(name: &str) -> (TestDir, Connection) {
    let dir = TestDir::new(name);
    shutdown(open_plain(&dir, ENV, clock()));
    let conn = db(&dir);
    (dir, conn)
}

/// Opens the daemon once more (which applies 0011) and asserts it was recorded exactly once.
fn reopen_and_migrate(dir: &TestDir) -> Connection {
    shutdown(open_plain(dir, ENV, clock()));
    let conn = db(dir);
    let applied: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 11",
            [],
            |row| row.get(0),
        )
        .expect("migration row");
    assert_eq!(applied, 1);
    conn
}

fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
        params![table, column],
        |row| row.get::<_, i64>(0),
    )
    .expect("pragma")
        == 1
}

fn has_object(conn: &Connection, kind: &str, name: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = ?1 AND name = ?2",
        params![kind, name],
        |row| row.get::<_, i64>(0),
    )
    .expect("sqlite_master")
        == 1
}

fn assert_peer_lane_schema(conn: &Connection) {
    let columns: &[(&str, &[&str])] = &[
        (
            "remote_dispatches",
            &[
                "include_untracked",
                "repo_common_dir",
                "wip_pack",
                "wip_removed_at_ms",
                "start_request",
                "start_acked_at_ms",
                "cancel_origin",
                "return_id",
                "return_attempt_id",
                "failure_reason",
                "peer_exit_proven_at_ms",
                "operator_confirmed_at_ms",
            ],
        ),
        (
            "quarantine_attempts",
            &[
                "origin_env_id",
                "repo_id",
                "owner_epoch",
                "dispatch_fence",
                "ref_name",
                "pack_names",
                "staged_at_ms",
                "pinned_at_ms",
                "gc_due_at_ms",
                "gc_claimed_at_ms",
                "gc_done_at_ms",
                "pin_ed25519",
            ],
        ),
        (
            "dispatch_worktrees",
            &["slot_released_at_ms", "failure_detail"],
        ),
        (
            "remote_commands",
            &["dispatch_id", "slot_claim", "exec_spec", "request_sha256"],
        ),
        (
            "mesh_roots_seen",
            &["kind", "path", "boot_id", "first_seen_ms", "last_seen_ms"],
        ),
    ];
    for (table, names) in columns {
        for column in *names {
            assert!(has_column(conn, table, column), "{table}.{column}");
        }
    }
    for trigger in [
        "remote_dispatches_terminal_needs_evidence",
        "remote_dispatches_return_identity_immutable",
        "remote_dispatches_snapshot_immutable",
        "quarantine_attempts_binding_immutable",
        "peer_outbox_payload_immutable",
    ] {
        assert!(has_object(conn, "trigger", trigger), "{trigger}");
    }
    for index in [
        "remote_dispatches_state_idx",
        "remote_dispatches_wip_gc_idx",
        "quarantine_attempts_gc_idx",
        "dispatch_worktrees_slot_held_idx",
        "remote_commands_dispatch_idx",
        "remote_commands_unproven_idx",
    ] {
        assert!(has_object(conn, "index", index), "{index}");
    }
}

#[tokio::test]
async fn peer_lane_0011_adds_every_column_index_trigger_and_table() {
    let (_dir, conn) = fresh_db("migration-0011-schema");
    assert_peer_lane_schema(&conn);
}

fn insert_dispatch(conn: &Connection, id: &str, state: &str, start_request: Option<&[u8]>) {
    conn.execute(
        "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id, peer_env_id,
           owner_epoch, dispatch_fence, base_sha, dispatched_sha, lease_expires_at, state,
           updated_cursor, start_request)
         VALUES (?1, 'mission', ?1, 'agent', 'env-peer', 1, 1, '', '', 10, ?2, 1, ?3)",
        params![id, state, start_request],
    )
    .expect("dispatch row");
}

/// Moves a fresh `running` row to `state` in one UPDATE whose post-image also sets `evidence`.
fn terminal_write(
    conn: &Connection,
    id: &str,
    start_request: Option<&[u8]>,
    state: &str,
    evidence: &str,
) -> bool {
    insert_dispatch(conn, id, "running", start_request);
    conn.execute(
        &format!("UPDATE remote_dispatches SET state = ?2{evidence} WHERE dispatch_id = ?1"),
        params![id, state],
    )
    .is_ok()
}

#[tokio::test]
async fn terminal_needs_evidence_refuses_each_unbacked_terminal_write() {
    let (_dir, conn) = fresh_db("migration-0011-evidence");
    let started: Option<&[u8]> = Some(b"start");
    for (n, state) in TERMINAL_STATES.into_iter().enumerate() {
        assert!(
            !terminal_write(&conn, &format!("bare-{n}"), started, state, ""),
            "{state} without evidence"
        );
        assert!(
            !terminal_write(
                &conn,
                &format!("confirmed-{n}"),
                started,
                state,
                ", operator_confirmed_at_ms = 1"
            ) || state == "dispatch_orphaned_on_offline_peer",
            "operator confirmation backs only the orphaned state, not {state}"
        );
        assert!(
            terminal_write(&conn, &format!("e1-{n}"), None, state, ""),
            "E1: {state} with no committed Start"
        );
        assert!(
            terminal_write(
                &conn,
                &format!("e2-{n}"),
                started,
                state,
                ", return_id = 'ret', return_attempt_id = 'att'"
            ),
            "E2: {state} with a claimed return"
        );
        assert!(
            terminal_write(
                &conn,
                &format!("e3-{n}"),
                started,
                state,
                ", peer_exit_proven_at_ms = 1"
            ),
            "E3: {state} with a peer exit proof"
        );
    }
    assert!(
        terminal_write(
            &conn,
            "e4",
            started,
            "dispatch_orphaned_on_offline_peer",
            ", operator_confirmed_at_ms = 1"
        ),
        "E4: orphaned with an operator confirmation"
    );
    let unchanged: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM remote_dispatches WHERE dispatch_id LIKE 'bare-%' AND state = 'running'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(unchanged, 5, "a refused write leaves the row as it was");
    insert_dispatch(&conn, "active", "running", started);
    assert!(
        conn.execute(
            "UPDATE remote_dispatches SET state = 'cancel_requested' WHERE dispatch_id = 'active'",
            []
        )
        .is_ok(),
        "active to active needs no evidence"
    );
    insert_dispatch(&conn, "done", "completed", started);
    assert!(
        conn.execute(
            "UPDATE remote_dispatches SET state = 'failed' WHERE dispatch_id = 'done'",
            []
        )
        .is_ok(),
        "a row already terminal is outside the trigger"
    );
}

#[tokio::test]
async fn return_identity_is_written_once() {
    let (_dir, conn) = fresh_db("migration-0011-return-identity");
    insert_dispatch(&conn, "d", "running", Some(b"start"));
    let run = |sql: &str| conn.execute(sql, []).is_ok();
    assert!(run(
        "UPDATE remote_dispatches SET return_id = 'r1', return_attempt_id = 'a1' WHERE dispatch_id = 'd'"
    ));
    assert!(
        run(
            "UPDATE remote_dispatches SET return_id = 'r1', return_attempt_id = 'a1' WHERE dispatch_id = 'd'"
        ),
        "rewriting the same identity is a replay"
    );
    assert!(!run(
        "UPDATE remote_dispatches SET return_id = 'r2' WHERE dispatch_id = 'd'"
    ));
    assert!(!run(
        "UPDATE remote_dispatches SET return_attempt_id = 'a2' WHERE dispatch_id = 'd'"
    ));
    assert!(!run(
        "UPDATE remote_dispatches SET return_attempt_id = NULL WHERE dispatch_id = 'd'"
    ));
    assert!(!run(
        "UPDATE remote_dispatches SET return_id = NULL WHERE dispatch_id = 'd'"
    ));
}

#[tokio::test]
async fn dispatch_snapshot_is_written_once() {
    let (_dir, conn) = fresh_db("migration-0011-snapshot");
    insert_dispatch(&conn, "d", "staging", None);
    let run = |sql: &str| conn.execute(sql, []).is_ok();
    assert!(run(
        "UPDATE remote_dispatches SET base_sha = 'b1', dispatched_sha = 't1' WHERE dispatch_id = 'd'"
    ));
    assert!(run(
        "UPDATE remote_dispatches SET start_request = x'01' WHERE dispatch_id = 'd'"
    ));
    assert!(
        run(
            "UPDATE remote_dispatches SET base_sha = 'b1', dispatched_sha = 't1', start_request = x'01'
             WHERE dispatch_id = 'd'"
        ),
        "the same snapshot is not a change"
    );
    assert!(!run(
        "UPDATE remote_dispatches SET dispatched_sha = 't2' WHERE dispatch_id = 'd'"
    ));
    assert!(!run(
        "UPDATE remote_dispatches SET base_sha = 'b2' WHERE dispatch_id = 'd'"
    ));
    assert!(!run(
        "UPDATE remote_dispatches SET start_request = x'02' WHERE dispatch_id = 'd'"
    ));
    assert!(!run(
        "UPDATE remote_dispatches SET start_request = NULL WHERE dispatch_id = 'd'"
    ));
}

#[tokio::test]
async fn attempt_binding_is_written_once() {
    let (_dir, conn) = fresh_db("migration-0011-binding");
    conn.execute(
        "INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state)
         VALUES ('d', 'a', 'peer_receive', 'receiving')",
        [],
    )
    .expect("attempt");
    let run = |sql: &str| conn.execute(sql, []).is_ok();
    assert!(run(
        "UPDATE quarantine_attempts SET origin_env_id = 'env-a', repo_id = 'repo', owner_epoch = 1,
           dispatch_fence = 1, ref_name = 'refs/akort/dispatch/d/in'"
    ));
    assert!(
        run(
            "UPDATE quarantine_attempts SET pack_names = 'p1', state = 'staged', staged_at_ms = 5,
               pin_ed25519 = zeroblob(32)"
        ),
        "packs are recorded once the attempt is staged"
    );
    for (column, value) in [
        ("origin_env_id", "'env-b'"),
        ("repo_id", "'other'"),
        ("owner_epoch", "2"),
        ("dispatch_fence", "2"),
        ("ref_name", "'refs/akort/dispatch/x/in'"),
        ("pack_names", "'p2'"),
        ("origin_env_id", "NULL"),
        ("pack_names", "NULL"),
        (
            "pin_ed25519",
            "x'0101010101010101010101010101010101010101010101010101010101010101'",
        ),
        ("pin_ed25519", "NULL"),
    ] {
        assert!(
            !run(&format!(
                "UPDATE quarantine_attempts SET {column} = {value}"
            )),
            "{column} := {value}"
        );
    }
    assert!(
        run("UPDATE quarantine_attempts SET pinned_at_ms = 9, gc_due_at_ms = 10"),
        "pin and GC columns stay writable"
    );
}

#[tokio::test]
async fn peer_outbox_payload_is_never_updated() {
    let (_dir, conn) = fresh_db("migration-0011-outbox");
    conn.execute(
        "INSERT INTO peer_outbox (dest_env_id, message_id, payload, owner_epoch, dispatch_fence, state,
           created_cursor)
         VALUES ('env-a', 'm', x'01', 1, 1, 'pending', 1)",
        [],
    )
    .expect("outbox row");
    let run = |sql: &str| conn.execute(sql, []).is_ok();
    assert!(run("UPDATE peer_outbox SET state = 'sent'"));
    assert!(!run("UPDATE peer_outbox SET payload = x'02'"));
    assert!(
        !run("UPDATE peer_outbox SET payload = x'01'"),
        "even an identical rewrite is refused"
    );
    assert!(!run("UPDATE peer_outbox SET owner_epoch = 2"));
    assert!(!run("UPDATE peer_outbox SET dispatch_fence = 2"));
}

#[tokio::test]
async fn mesh_roots_seen_keys_each_root_once_per_kind() {
    let (_dir, conn) = fresh_db("migration-0011-roots");
    let insert = |kind: &str, path: &str| {
        conn.execute(
            "INSERT INTO mesh_roots_seen (kind, path, boot_id, first_seen_ms, last_seen_ms)
             VALUES (?1, ?2, 'boot', 1, 1)",
            params![kind, path],
        )
        .is_ok()
    };
    assert!(insert("work_root", "/w"));
    assert!(insert("cgroup_runs", "/w"), "kinds are keyed separately");
    assert!(!insert("work_root", "/w"));
    assert!(!insert("state_root", "/s"), "unknown kind");
}

/// A 0010 database with every mesh table populated by terminal rows and one row of each active kind.
fn seed_0010_mesh_rows(conn: &Connection) {
    for (n, state) in TERMINAL_STATES.into_iter().enumerate() {
        conn.execute(
            "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id, peer_env_id,
               owner_epoch, dispatch_fence, base_sha, dispatched_sha, lease_expires_at, state,
               updated_cursor)
             VALUES (?1, 'mission', ?1, 'agent', 'env-peer', 1, 1, 'b', 't', 10, ?2, 1)",
            params![format!("t{n}"), state],
        )
        .expect("terminal dispatch");
    }
    conn.execute_batch(
        "INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state, tip_sha)
         VALUES ('t0', 'a0', 'peer_receive', 'staged', 'tip'),
                ('t1', 'a1', 'origin_return', 'staged', 'tip');",
    )
    .expect("attempts");
}

const ACTIVE_0010_DISPATCH: &str =
    "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id, peer_env_id,
       owner_epoch, dispatch_fence, base_sha, dispatched_sha, lease_expires_at, state, updated_cursor)
     VALUES (?1, 'mission', ?1, 'agent', 'env-peer', 1, 1, 'b', 't', 10, ?2, 1)";

fn dispatch_start(conn: &Connection, id: &str) -> (Option<Vec<u8>>, Option<i64>) {
    conn.query_row(
        "SELECT start_request, start_acked_at_ms FROM remote_dispatches WHERE dispatch_id = ?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .expect("dispatch")
}

#[tokio::test]
async fn a_quiescent_0010_db_upgrades_cleanly() {
    let (dir, conn) = fresh_db("migration-0011-quiescent");
    conn.execute_batch(ROLLBACK_0011).expect("0010 shape");
    seed_0010_mesh_rows(&conn);
    drop(conn);
    let conn = reopen_and_migrate(&dir);
    assert_peer_lane_schema(&conn);
    for n in 0..TERMINAL_STATES.len() {
        assert_eq!(
            dispatch_start(&conn, &format!("t{n}")),
            (Some(Vec::new()), Some(0)),
            "terminal legacy rows carry an empty Start"
        );
    }
    assert!(
        conn.execute(
            "UPDATE remote_dispatches SET state = 'failed', wip_removed_at_ms = 1 WHERE dispatch_id = 't0'",
            []
        )
        .is_ok(),
        "terminal legacy rows never meet the evidence trigger"
    );
}

#[tokio::test]
async fn terminal_backfill_leaves_active_rows_untouched() {
    let (dir, conn) = fresh_db("migration-0011-backfill-active");
    conn.execute_batch(ROLLBACK_0011).expect("0010 shape");
    seed_0010_mesh_rows(&conn);
    let active = [
        "staging",
        "dispatched",
        "running",
        "completing",
        "cancel_requested",
        "pending_credential_expiry",
    ];
    for state in active {
        conn.execute(ACTIVE_0010_DISPATCH, params![format!("a-{state}"), state])
            .expect("active dispatch");
    }
    drop(conn);
    let conn = reopen_and_migrate(&dir);
    for state in active {
        assert_eq!(
            dispatch_start(&conn, &format!("a-{state}")),
            (None, None),
            "{state} keeps no Start"
        );
    }
    for n in 0..TERMINAL_STATES.len() {
        assert_eq!(
            dispatch_start(&conn, &format!("t{n}")),
            (Some(Vec::new()), Some(0))
        );
    }
}

#[tokio::test]
async fn a_0010_upgrade_leaves_every_staged_attempt_unpinned() {
    let (dir, conn) = fresh_db("migration-0011-backfill-pins");
    conn.execute_batch(ROLLBACK_0011).expect("0010 shape");
    seed_0010_mesh_rows(&conn);
    conn.execute(PEER_DISPATCH, []).expect("legacy lane");
    conn.execute(
        "INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state, tip_sha)
         VALUES ('d1', 'a-d1', 'peer_receive', 'staged', 'tip')",
        [],
    )
    .expect("attempt of a legacy lane");
    drop(conn);
    let conn = reopen_and_migrate(&dir);
    let rows: Vec<(String, String, bool)> = conn
        .prepare(
            "SELECT attempt_id, direction,
                    pinned_at_ms IS NULL AND origin_env_id IS NULL AND gc_due_at_ms IS NULL
             FROM quarantine_attempts ORDER BY attempt_id",
        )
        .expect("prepare")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    let unpinned =
        |attempt: &str, direction: &str| (attempt.to_owned(), direction.to_owned(), true);
    assert_eq!(
        rows,
        vec![
            unpinned("a-d1", "peer_receive"),
            unpinned("a0", "peer_receive"),
            unpinned("a1", "origin_return"),
        ],
        "no legacy attempt is pinned, bound or scheduled for GC"
    );
}

#[tokio::test]
async fn a_db_stamped_with_a_draft_0011_is_refused_by_checksum() {
    // FNV-64 of the draft 0011 (lane fence columns only) that earlier dev builds recorded.
    const DRAFT_0011_CHECKSUM: &str = "b74cfe87eaf61feb";
    let (dir, conn) = fresh_db("migration-0011-draft");
    conn.execute(
        "UPDATE schema_migrations SET checksum = ?1 WHERE version = 11",
        params![DRAFT_0011_CHECKSUM],
    )
    .expect("stamp the draft checksum");
    drop(conn);
    let opened = AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_environment(ENV, ENV)
            .with_clock(clock()),
    );
    match opened {
        Err(DaemonError::MigrationChecksum {
            version, recorded, ..
        }) => assert_eq!((version, recorded.as_str()), (11, DRAFT_0011_CHECKSUM)),
        Err(other) => panic!("expected a checksum refusal, got {other}"),
        Ok(daemon) => {
            shutdown(daemon);
            panic!("a draft-0011 database opened");
        }
    }
}

fn plan(conn: &Connection, sql: &str) -> String {
    conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .expect("explain")
        .query_map([], |row| row.get::<_, String>(3))
        .expect("plan")
        .collect::<Result<Vec<_>, _>>()
        .expect("rows")
        .join("\n")
}

fn assert_uses(conn: &Connection, sql: &str, index: &str) {
    let plan = plan(conn, sql);
    assert!(
        plan.contains(&format!("INDEX {index}")) && !plan.contains("TEMP B-TREE"),
        "expected {index} without a sort in:\n{plan}"
    );
}

#[tokio::test]
async fn gc_scan_uses_the_partial_index() {
    let (_dir, conn) = fresh_db("migration-0011-explain-gc");
    assert_uses(
        &conn,
        "SELECT dispatch_id, attempt_id FROM quarantine_attempts
         WHERE direction = 'peer_receive' AND state = 'staged' AND pinned_at_ms IS NULL
           AND gc_done_at_ms IS NULL AND gc_due_at_ms <= 100
         ORDER BY gc_due_at_ms LIMIT 64",
        "quarantine_attempts_gc_idx",
    );
}

#[tokio::test]
async fn active_dispatch_scan_uses_the_state_index() {
    let (_dir, conn) = fresh_db("migration-0011-explain-state");
    assert_uses(
        &conn,
        "SELECT dispatch_id FROM remote_dispatches
         WHERE state IN ('staging','dispatched','running','completing','cancel_requested','pending_credential_expiry')",
        "remote_dispatches_state_idx",
    );
}

#[tokio::test]
async fn wip_gc_scan_uses_the_partial_index() {
    let (_dir, conn) = fresh_db("migration-0011-explain-wip");
    assert_uses(
        &conn,
        "SELECT dispatch_id FROM remote_dispatches
         WHERE wip_removed_at_ms IS NULL
           AND state IN ('completed','no_change','cancelled','failed','dispatch_orphaned_on_offline_peer')
         LIMIT 64",
        "remote_dispatches_wip_gc_idx",
    );
}

#[tokio::test]
async fn held_slot_scan_uses_the_partial_index() {
    let (_dir, conn) = fresh_db("migration-0011-explain-slot");
    assert_uses(
        &conn,
        "SELECT dispatch_id FROM dispatch_worktrees WHERE slot_released_at_ms IS NULL AND slot_id <> ''",
        "dispatch_worktrees_slot_held_idx",
    );
}

#[tokio::test]
async fn unproven_command_scan_uses_the_partial_index() {
    let (_dir, conn) = fresh_db("migration-0011-explain-unproven");
    assert_uses(
        &conn,
        "SELECT command_id FROM remote_commands
         WHERE sandbox_cgroup_path IS NOT NULL AND sandbox_exited_at_ms IS NULL",
        "remote_commands_unproven_idx",
    );
}

type Rows = Vec<Vec<rusqlite::types::Value>>;

fn all_rows(conn: &Connection, sql: &str) -> Rows {
    let mut stmt = conn.prepare(sql).expect("prepare");
    let width = stmt.column_count();
    stmt.query_map([], |row| (0..width).map(|i| row.get(i)).collect())
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

/// The digests released databases recorded for 0001..=0012; shipped bytes must never drift from them.
const RELEASED_CHECKSUMS: [(i64, &str); 12] = [
    (1, "c1082fecc47670fc"),
    (2, "939f899fd57b23e8"),
    (3, "c0bbb985d0cb7b12"),
    (4, "374ab8d935cfa784"),
    (5, "e7657113b931d014"),
    (6, "b28563215ef5a6e3"),
    (7, "9754b06b2879adc5"),
    (8, "2a08114eae3359ea"),
    (9, "b43fd1a23fd7330b"),
    (10, "014779fc37873220"),
    (11, "beb71ead4b10831c"),
    (12, "ed34b415f88a059c"),
];

fn released(through: i64) -> Rows {
    RELEASED_CHECKSUMS
        .iter()
        .filter(|(v, _)| *v <= through)
        .map(|(v, sum)| vec![(*v).into(), (*sum).to_owned().into()])
        .collect()
}

#[test]
fn shipped_migrations_1_through_12_keep_their_released_checksums() {
    let shipped: Rows = MIGRATION_SQLS[..12]
        .iter()
        .map(|(v, sql)| vec![(*v).into(), digest_hex(&[sql.as_bytes()]).into()])
        .collect();
    assert_eq!(shipped, released(12));
}

const CHECKSUMS: &str = "SELECT version, checksum FROM schema_migrations ORDER BY version";

/// Tables the predecessor populated, each read in a stable order.
fn predecessor_tables(last_version: i64) -> Vec<&'static str> {
    let mut tables = vec![
        "SELECT * FROM receipts ORDER BY actor, device_id, environment_id, client_request_id",
        "SELECT * FROM custom_role_bases ORDER BY role_key",
        "SELECT * FROM scope_ledgers ORDER BY mission_id, agent_id",
    ];
    if last_version >= 7 {
        tables.push(
            "SELECT event_id, mission_id, kind, plan_node_id, detail, occurred_at
             FROM guardrail_events ORDER BY event_id",
        );
    }
    if last_version >= 11 {
        tables.push("SELECT * FROM mesh_roots_seen ORDER BY kind, path");
    }
    if last_version >= 12 {
        tables.extend([
            "SELECT account_id, provider, provider_account_id, source_kind, priority, enabled,
                    refresh_owner, home_path, base_url, secret_ref, generation, created_at_ms, updated_at_ms
             FROM account_sources ORDER BY account_id",
            "SELECT role, model, require_owner_approval, min_remaining_quota_pct, policy_revision,
                    updated_at_ms
             FROM model_approval_policies ORDER BY role, model",
            "SELECT approval_id, role, route_spec, selected_model, reasoning_effort, account_id,
                    account_generation, policy_revision, state, requested_at_ms, decided_at_ms,
                    decided_by, used_at_ms
             FROM model_approval_bindings ORDER BY approval_id",
            "SELECT plan_id, node_id, revision, artifact_kind, artifact_ref, content_digest,
                    gate_state, approver, decided_at_ms, waiver_reason, created_at_ms
             FROM design_approvals ORDER BY plan_id, node_id, revision",
            "SELECT binding_id, actor, mission_id, profile_id, tab_id, frame_id, document_id,
                    origin, attachment, external_origin_approval, created_at_ms, revoked_at_ms
             FROM browser_tab_policies ORDER BY binding_id",
            "SELECT attempt_id, agent_id, provider, from_account_id, to_account_id, reason,
                    outcome, started_at_ms, finished_at_ms
             FROM rotation_attempts ORDER BY attempt_id",
            "SELECT plan_id, node_id, attempt, test_command, test_ids, red_at_sha, red_exit_code,
                    red_output_digest, red_excerpt, green_at_sha, green_exit_code,
                    green_output_digest, green_excerpt, head_sha, diffstat, tests_passed,
                    tests_failed, recorded_at
             FROM lane_completion_witnesses ORDER BY plan_id, node_id, attempt",
        ]);
    }
    tables
}

/// A real database built by the shipped migrator through `last_version`, holding 0004-era receipts
/// plus rows native to 0008 (and 0011 when reached).
fn seed_wave4_predecessor(name: &str, last_version: i64) -> (TestDir, Vec<Rows>) {
    let dir = TestDir::new(name);
    let mut conn = db(&dir);
    seed_0004_schema(&conn);
    conn.execute(
        "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at) VALUES (1, ?1, ?2, ?3)",
        params![ENV, STREAM_EPOCH, "2026-11-01T00:00:00Z"],
    )
    .expect("insert environment");
    let target = v1::Target {
        environment_id: ENV.into(),
        mission_id: Some(MISSION_ID.into()),
        entity_id: Some(AGENT_ROOT.into()),
        owner_epoch: 1,
        ..Default::default()
    };
    for (n, device) in [DEVICE_A, DEVICE_B].into_iter().enumerate() {
        let request_id = format!("req-wave4-{n}");
        let request = queue_request(&request_id, device, target.clone(), "message-1");
        let receipt = make_receipt(
            &request_id,
            target.clone(),
            &format!("queue-{n}"),
            n as u64 + 1,
        );
        insert_0004_receipt(
            &conn,
            PRINCIPAL_SHARED,
            device,
            &request_id,
            "QueueMessage",
            &request.encode_to_vec(),
            &receipt.encode_to_vec(),
            n as i64 + 1,
            RECEIPT_FORMAT_VERSION,
        );
    }
    migrate_through(&mut conn, last_version).expect("migrate the predecessor");
    conn.execute(
        "INSERT INTO custom_role_bases (role_key, base_role, updated_at)
         VALUES ('custom:docs', 'implementer', '2026-11-02T00:00:00Z')",
        [],
    )
    .expect("0008-native role base");
    conn.execute(
        "INSERT INTO scope_ledgers (mission_id, agent_id, plan_node_id, revision, body, updated_at)
         VALUES (?1, ?2, 'node-1', 3, ?3, '2026-11-02T00:00:00Z')",
        params![MISSION_ID, AGENT_ROOT, lead_scope().encode_to_vec()],
    )
    .expect("0008-native scope ledger");
    if last_version >= 7 {
        conn.execute(
            "INSERT INTO guardrail_events (event_id, mission_id, kind, plan_node_id, detail, occurred_at)
             VALUES ('guardrail-0007', ?1, 'stale_sha_blocked', 'node-1', 'old sha', '2026-11-02T00:00:00Z')",
            params![MISSION_ID],
        )
        .expect("0007-native guardrail event");
    }
    if last_version >= 11 {
        conn.execute(
            "INSERT INTO mesh_roots_seen (kind, path, boot_id, first_seen_ms, last_seen_ms)
             VALUES ('work_root', '/srv/akort/old-work', 'boot-0011', 1, 2)",
            [],
        )
        .expect("0011-native row");
    }
    if last_version >= 12 {
        conn.execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, generation, created_at_ms,
               updated_at_ms)
             VALUES ('acct-0012', 'claude', 'org-0012', 'custom', 1, 1, 'none',
                     'https://gw.test/v1', 'vault:old', 2, 1, 1)",
            [],
        )
        .expect("0012-native account source");
        conn.execute(
            "INSERT INTO model_approval_policies (role, model, require_owner_approval,
               min_remaining_quota_pct, policy_revision, updated_at_ms)
             VALUES ('predecessor-role', 'predecessor-model', 1, 20, 1, 1)",
            [],
        )
        .expect("0012-native approval policy");
        conn.execute(
            "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
               reasoning_effort, account_id, account_generation, policy_revision, state,
               requested_at_ms)
             VALUES ('binding-0012', 'predecessor-role', 'predecessor/route',
                     'predecessor-model', 'high', 'acct-0012', 1, 1, 'pending', 1)",
            [],
        )
        .expect("0012-native approval binding");
        conn.execute(
            "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
             VALUES ('predecessor-plan', 'predecessor-node', 1, 'external_fig', 'figma://old',
                     'digest-old', 'pending', 1)",
            [],
        )
        .expect("0012-native design approval");
        conn.execute(
            "INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id,
               frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
             VALUES ('binding-0012', 'agent', ?1, 'predecessor-profile', 'predecessor-tab', '0',
                     'predecessor-doc', 'https://predecessor.test', 'akort_tab_group', 'pending', 1)",
            params![MISSION_ID],
        )
        .expect("0012-native browser tab policy");
        conn.execute(
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id, reason,
               outcome, started_at_ms)
             VALUES ('rotation-0012', 'predecessor-agent', 'claude', 'acct-0012', 'cooldown',
                     'pending', 1)",
            [],
        )
        .expect("0012-native rotation attempt");
        conn.execute(
            "INSERT INTO lane_completion_witnesses (plan_id, node_id, attempt, test_command,
               test_ids, red_at_sha, red_exit_code, red_output_digest, red_excerpt, green_at_sha,
               green_exit_code, green_output_digest, green_excerpt, head_sha, diffstat,
               tests_passed, tests_failed, recorded_at)
             VALUES ('predecessor-plan', 'predecessor-node', 1, 'cargo test', '[\"t\"]', ?1, 101,
                     'red-digest', 'red', ?1, 0, 'green-digest', 'green', ?1, '1 file', 1, 0, 1)",
            params![SHA_A],
        )
        .expect("0012-native lane completion witness");
    }
    assert_eq!(all_rows(&conn, CHECKSUMS), released(last_version));
    let snapshot = predecessor_tables(last_version)
        .into_iter()
        .map(|sql| all_rows(&conn, sql))
        .collect::<Vec<_>>();
    assert_eq!(snapshot[0].len(), 2);
    assert!(snapshot.iter().all(|rows| !rows.is_empty()));
    (dir, snapshot)
}

fn lead_scope() -> v1::LeadScope {
    v1::LeadScope {
        objective: "ship wave 4".into(),
        in_scope: vec!["crates/akort-daemon".into()],
        invariants: vec!["0001..=0011 bytes never change".into()],
        ..Default::default()
    }
}

/// The ledger reads back through the production decoder after the upgrade.
fn assert_scope_survives(conn: &Connection) {
    let target = v1::Target {
        environment_id: ENV.into(),
        mission_id: Some(MISSION_ID.into()),
        entity_id: Some(AGENT_ROOT.into()),
        ..Default::default()
    };
    let scope = akort_daemon::plan_engine::scope::get_scope(conn, &target).expect("scope reads");
    assert_eq!(
        (scope.objective, scope.in_scope, scope.invariants),
        (
            lead_scope().objective,
            lead_scope().in_scope,
            lead_scope().invariants
        )
    );
}

fn assert_wave4_upgrade(name: &str, last_version: i64) {
    let (dir, before) = seed_wave4_predecessor(name, last_version);
    let shipped_0013 = digest_hex(&[MIGRATION_SQLS[12].1.as_bytes()]);
    for pass in ["upgrade", "reopen"] {
        shutdown(open_plain(&dir, ENV, clock()));
        let conn = db(&dir);
        let after = all_rows(&conn, CHECKSUMS);
        assert_eq!(after.len(), 19, "{pass}: 1..=19 are applied");
        assert_eq!(
            &after[..12],
            released(12).as_slice(),
            "{pass}: 1..=12 keep their released checksums"
        );
        assert_eq!(
            after[12],
            vec![13.into(), shipped_0013.clone().into()],
            "{pass}: 0013 records the shipped sql"
        );
        assert_eq!(
            after[13],
            vec![14.into(), shipped_0014().into()],
            "{pass}: 0014 records the shipped sql"
        );
        let rows = predecessor_tables(last_version)
            .into_iter()
            .map(|sql| all_rows(&conn, sql))
            .collect::<Vec<_>>();
        assert_eq!(rows, before, "{pass}: predecessor rows survive");
        if last_version >= 12 {
            assert_eq!(
                all_rows(
                    &conn,
                    "SELECT requester_mission_id, requester_agent_id, scope
                     FROM model_approval_bindings WHERE approval_id = 'binding-0012'"
                ),
                vec![vec![
                    rusqlite::types::Value::Text(String::new()),
                    rusqlite::types::Value::Text(String::new()),
                    rusqlite::types::Value::Text("once".into()),
                ]],
                "{pass}: upgraded 0012 binding adopts the once defaults"
            );
            assert_eq!(
                all_rows(
                    &conn,
                    "SELECT home_dev, home_ino, home_chain_pins
                     FROM account_sources WHERE account_id = 'acct-0012'"
                ),
                vec![vec![
                    rusqlite::types::Value::Null,
                    rusqlite::types::Value::Null,
                    rusqlite::types::Value::Null,
                ]],
                "{pass}: upgraded 0012 account stays unpinned"
            );
        }
        assert_scope_survives(&conn);
    }
    assert_wave4_schema(&db(&dir));
}

#[tokio::test]
async fn wave4_0012_upgrade_from_a_real_0008_db() {
    assert_wave4_upgrade("migration-0012-from-0008", 8);
}

#[tokio::test]
async fn wave4_0012_upgrade_from_a_real_0011_db() {
    assert_wave4_upgrade("migration-0012-from-0011", 11);
}

#[tokio::test]
async fn wave4_0013_upgrade_from_a_real_0012_db() {
    assert_wave4_upgrade("migration-0013-from-0012", 12);
}

fn proxy_auth_file(auth_index: &str) -> AuthFile {
    AuthFile {
        auth_index: auth_index.into(),
        provider: "claude".into(),
        email: None,
        label: None,
        status: None,
        disabled: false,
        quota: None,
        cooldowns: Vec::new(),
    }
}

struct EnabledProxyReader;

impl ProxyReader for EnabledProxyReader {
    fn auth_files<'a>(
        &'a self,
        _base_url: &'a str,
        _secret_ref: &'a str,
    ) -> Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
        let files = vec![proxy_auth_file("p1"), proxy_auth_file("p2")];
        Box::pin(async move { Ok(files) })
    }
}

#[tokio::test]
async fn wave4_0013_normalizes_legacy_leading_zero_ports_and_allows_reenable() {
    let dir = TestDir::new("migration-0013-leading-zero-ports");
    let p1_ref = account_secret_ref(SecretScheme::Keychain, "claude", "p1");
    let p2_ref = account_secret_ref(SecretScheme::Keychain, "claude", "p2");
    {
        let mut conn = db(&dir);
        migrate_through(&mut conn, 12).expect("migrate through 12");
        conn.execute_batch(&format!(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('p1', 'claude', 'org-p1', 'cliproxy', 0, 0, 'cliproxy',
                     'https://proxy.test:0443/v1', '{p1_ref}', 1, 1),
                    ('p2', 'claude', 'org-p2', 'cliproxy', 0, 0, 'cliproxy',
                     'https://proxy.test.:0443/v1', '{p2_ref}', 1, 1),
                    ('v6', 'claude', 'v6', 'custom', 0, 0, 'none',
                     'https://[::1]:08443', 'vault:g', 1, 1),
                    ('ok', 'claude', 'ok', 'custom', 0, 0, 'none',
                     'https://ok.test:443/v1', 'vault:g', 1, 1);"
        ))
        .expect("legacy leading-zero ports");
    }

    let daemon = open_plain(&dir, ENV, clock());
    let rows: Vec<(String, String, i64)> = daemon
        .query_ledger(|conn| {
            let mut stmt = conn.prepare(
                "SELECT account_id, base_url, generation FROM account_sources ORDER BY account_id",
            )?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .expect("account sources after 0013");
    shutdown(daemon);
    assert_eq!(
        rows,
        vec![
            ("ok".to_owned(), "https://ok.test:443/v1".to_owned(), 1),
            ("p1".to_owned(), "https://proxy.test:443/v1".to_owned(), 2),
            ("p2".to_owned(), "https://proxy.test.:443/v1".to_owned(), 2),
            ("v6".to_owned(), "https://[::1]:8443".to_owned(), 2),
        ],
        "leading-zero ports are normalized as a binding change"
    );
    for (id, upstream, base_url) in [
        ("p1", "org-p1", "https://proxy.test:443/v1"),
        ("p2", "org-p2", "https://proxy.test.:443/v1"),
    ] {
        akort_proto::validate_account_source(&v1::AccountSource {
            kind: Some(v1::AccountSourceKind::Cliproxy as i32),
            harness_key: "claude".into(),
            upstream_identity: upstream.into(),
            base_url: Some(base_url.into()),
            secret_ref: Some(account_secret_ref(SecretScheme::Keychain, "claude", id)),
            refresh_owner: Some(v1::AccountRefreshOwner::Cliproxy as i32),
            generation: 2,
            ..Default::default()
        })
        .expect("the normalized source validates");
    }
    let conn = db(&dir);
    let pool = AccountPool::new(dir.path(), None, Arc::new(EnabledProxyReader)).expect("pool");
    let p1 = pool
        .enable(&conn, "p1", 10)
        .await
        .expect("re-enable migrated p1");
    let p2 = pool
        .enable(&conn, "p2", 11)
        .await
        .expect("re-enable migrated p2");
    assert!(p1.enabled && p1.generation == 2);
    assert!(matches!(
        p1.binding,
        Binding::Cliproxy { ref base_url, .. } if base_url == "https://proxy.test:443/v1"
    ));
    assert!(p2.enabled && p2.generation == 2);
    assert!(matches!(
        p2.binding,
        Binding::Cliproxy { ref base_url, .. } if base_url == "https://proxy.test.:443/v1"
    ));
}

#[tokio::test]
async fn wave4_0013_guardrail_legacy_id_avoids_existing_collision() {
    let dir = TestDir::new("migration-0013-guardrail-legacy-id");
    {
        let mut conn = db(&dir);
        migrate_through(&mut conn, 12).expect("migrate through 12");
        conn.execute_batch(
            "INSERT INTO guardrail_events (rowid, event_id, mission_id, kind, occurred_at)
             VALUES (1, NULL, 'm', 'stale_sha_blocked', 't1'),
                    (2, 'legacy-1', 'm', 'stale_sha_blocked', 't2'),
                    (-1, NULL, 'm', 'stale_sha_blocked', 't3'),
                    (4, 'legacy--1', 'm', 'stale_sha_blocked', 't4');",
        )
        .expect("legacy guardrail rows");
    }
    shutdown(open_plain(&dir, ENV, clock()));
    let conn = db(&dir);
    let rows: Vec<(String, String, String)> = conn
        .prepare("SELECT event_id, typeof(event_id), occurred_at FROM guardrail_events ORDER BY occurred_at")
        .expect("prepare")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    assert_eq!(rows.len(), 4, "all legacy guardrail rows survive: {rows:?}");
    assert_eq!(rows[1], ("legacy-1".into(), "text".into(), "t2".into()));
    assert_eq!(rows[3], ("legacy--1".into(), "text".into(), "t4".into()));
    for (index, legacy) in [(0, "legacy-1"), (2, "legacy--1")] {
        assert_eq!(rows[index].1, "text", "fallback {index} is text: {rows:?}");
        assert!(!rows[index].0.is_empty());
        assert_ne!(
            rows[index].0, legacy,
            "the fallback id avoids the existing {legacy}"
        );
    }
    let mut ids: Vec<&str> = rows.iter().map(|(id, _, _)| id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 4, "signed fallback ids are distinct: {rows:?}");
}

const ROWID_SENTINEL_TABLES: [&str; 11] = [
    "thread_read_grants",
    "account_sources",
    "model_approval_policies",
    "model_approval_bindings",
    "update_activations",
    "update_resume_list",
    "rotation_attempts",
    "import_sessions",
    "design_approvals",
    "browser_tab_policies",
    "lane_completion_witnesses",
];

fn shipped_0014() -> String {
    digest_hex(&[MIGRATION_SQLS[13].1.as_bytes()])
}

/// Everything 0014 adds: one trigger per sentinel-guarded table.
fn rollback_0014() -> String {
    ROWID_SENTINEL_TABLES
        .iter()
        .map(|table| format!("DROP TRIGGER {table}_rowid_not_below_sentinel;"))
        .chain(["DELETE FROM schema_migrations WHERE version = 14;".to_owned()])
        .collect()
}

#[tokio::test]
async fn wave4_0014_lifts_a_legacy_top_rowid_below_the_sentinel() {
    let dir = TestDir::new("migration-0014-rowid-sentinel");
    {
        let mut conn = db(&dir);
        migrate_through(&mut conn, 13).expect("migrate through 13");
        conn.execute_batch(
            "INSERT INTO design_approvals (rowid, plan_id, node_id, revision, artifact_kind,
               artifact_ref, content_digest, gate_state, created_at_ms)
             VALUES (-2, 'p', 'legacy', 1, 'external_fig', 'figma://f', 'd', 'pending', 1);
             INSERT INTO update_activations (rowid, update_id, listed_at_ms) VALUES (-2, 'u-legacy', 1);",
        )
        .expect("legacy rows at rowid -2");
        let blocked = conn.execute_batch(
            "INSERT INTO update_activations (update_id, listed_at_ms) VALUES ('u-blocked', 2)",
        );
        assert!(
            matches!(&blocked, Err(rusqlite::Error::SqliteFailure(_, Some(m))) if m.contains("update_activations rowid -1 is reserved")),
            "0013 alone blocks the omitted-rowid insert: {blocked:?}"
        );
    }
    for pass in ["upgrade", "reopen"] {
        shutdown(open_plain(&dir, ENV, clock()));
        let conn = db(&dir);
        let after = all_rows(&conn, CHECKSUMS);
        assert_eq!(after.len(), 19, "{pass}: 1..=19 are applied");
        assert_eq!(
            &after[..12],
            released(12).as_slice(),
            "{pass}: released checksums"
        );
        assert_eq!(
            after[13],
            vec![14.into(), shipped_0014().into()],
            "{pass}: 0014 records the shipped sql"
        );
        assert_eq!(
            all_rows(
                &conn,
                "SELECT rowid, node_id FROM design_approvals ORDER BY rowid"
            ),
            vec![vec![0.into(), "legacy".to_owned().into()]],
            "{pass}: the legacy row keeps its data at rowid 0"
        );
    }
    let conn = db(&dir);
    conn.execute_batch(
        "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
           content_digest, gate_state, created_at_ms)
         VALUES ('p', 'fresh', 1, 'external_fig', 'figma://g', 'd', 'pending', 2);
         INSERT INTO update_activations (update_id, listed_at_ms) VALUES ('u-fresh', 2);",
    )
    .expect("omitted-rowid inserts succeed after 0014");
    assert_eq!(
        all_rows(
            &conn,
            "SELECT rowid, update_id FROM update_activations ORDER BY rowid"
        ),
        vec![
            vec![0.into(), "u-legacy".to_owned().into()],
            vec![1.into(), "u-fresh".to_owned().into()],
        ]
    );
    let replaced = conn.execute_batch(
        "INSERT OR REPLACE INTO update_activations (rowid, update_id, listed_at_ms) VALUES (-1, 'u-sentinel', 3)",
    );
    assert!(
        matches!(&replaced, Err(rusqlite::Error::SqliteFailure(_, Some(m))) if m.contains("update_activations rowid -1 is reserved")),
        "an explicit -1 stays refused: {replaced:?}"
    );
}

/// Everything 0019 adds; its index goes with its table.
const ROLLBACK_0019: &str = "
    DROP TABLE node_reconcile_moves;
    DROP TABLE node_reconcile_baselines;
    DROP TABLE node_upstreams;
    DROP TABLE node_pipelining;
    DROP TABLE plan_edge_policies;
    DELETE FROM schema_migrations WHERE version = 19;";

/// Everything 0018 adds.
const ROLLBACK_0018: &str = "
    DROP TABLE commit_dag_outcomes;
    DELETE FROM schema_migrations WHERE version = 18;";

/// Everything 0017 adds; its indexes go with their tables.
const ROLLBACK_0017: &str = "
    DROP TABLE project_tracked_folders;
    DROP TABLE project_settings;
    DELETE FROM schema_migrations WHERE version = 17;";

/// Everything 0016 adds; its indexes go with their tables.
const ROLLBACK_0016: &str = "
    DROP TABLE scheduled_tasks;
    DELETE FROM schema_migrations WHERE version = 16;";

/// Everything 0015 adds; its indexes go with their tables.
const ROLLBACK_0015: &str = "
    DROP TABLE transcript_attachments;
    DROP TABLE pr_hunks;
    DROP TABLE pr_changes;
    DROP TABLE push_tokens;
    ALTER TABLE account_sources DROP COLUMN label;
    DELETE FROM schema_migrations WHERE version = 15;";

/// Everything 0013 adds; its triggers and indexes go with their tables.
const ROLLBACK_0013: &str = "
    DROP VIEW account_sources_base_url_authority;
    DROP TABLE model_approval_grants;
    CREATE TABLE guardrail_events_keep AS SELECT * FROM guardrail_events;
    DROP TABLE guardrail_events;
    CREATE TABLE guardrail_events (
  event_id              TEXT PRIMARY KEY,
  mission_id            TEXT NOT NULL,
  kind                  TEXT NOT NULL CHECK (kind IN ('file_lock_conflict_prevented','exclusive_resource_queued','stale_sha_blocked','untriaged_finding_blocked')),
  plan_node_id          TEXT,
  detail                TEXT,
  occurred_at           TEXT NOT NULL
);
    INSERT INTO guardrail_events SELECT * FROM guardrail_events_keep;
    DROP TABLE guardrail_events_keep;
    CREATE INDEX guardrail_events_mission_idx ON guardrail_events (mission_id, kind);
    DELETE FROM schema_migrations WHERE version = 13;";

/// Everything 0012 adds; its triggers and indexes go with their tables.
const ROLLBACK_0012: &str = "
    DROP TABLE thread_read_grants;
    DROP TABLE account_sources;
    DROP TABLE model_approval_policies;
    DROP TABLE model_approval_bindings;
    DROP TABLE update_resume_list;
    DROP TABLE update_activations;
    DROP TABLE rotation_attempts;
    DROP TABLE import_sessions;
    DROP TABLE design_approvals;
    DROP TABLE browser_tab_policies;
    DROP TABLE lane_completion_witnesses;
    DELETE FROM schema_migrations WHERE version = 12;";

const SCHEMA: &str = "SELECT type, name, tbl_name, sql FROM sqlite_master
                      WHERE name NOT LIKE 'sqlite_%' ORDER BY type, name";

#[tokio::test]
async fn wave4_0012_upgrade_keeps_receipts_the_daemon_wrote() {
    let reference = TestDir::new("migration-0012-native-reference");
    let mut conn = db(&reference);
    migrate_through(&mut conn, 11).expect("reference 0011 schema");
    let schema_0011 = all_rows(&conn, SCHEMA);
    drop(conn);

    let dir = TestDir::new("migration-0012-native");
    let daemon = open_seeded(&dir, clock());
    install_probe_policy(&daemon).await;
    shutdown(daemon);
    let conn = db(&dir);
    conn.execute_batch(ROLLBACK_0019).expect("0018 shape");
    conn.execute_batch(ROLLBACK_0018).expect("0017 shape");
    conn.execute_batch(ROLLBACK_0017).expect("0016 shape");
    conn.execute_batch(ROLLBACK_0016).expect("0015 shape");
    conn.execute_batch(ROLLBACK_0015).expect("0014 shape");
    conn.execute_batch(&rollback_0014()).expect("0013 shape");
    conn.execute_batch(ROLLBACK_0013).expect("0012 shape");
    conn.execute_batch(ROLLBACK_0012).expect("0011 shape");
    assert_eq!(
        all_rows(&conn, SCHEMA),
        schema_0011,
        "the rollback is a real 0011 schema"
    );
    assert_eq!(all_rows(&conn, CHECKSUMS), released(11));
    let receipts = all_rows(&conn, predecessor_tables(11)[0]);
    assert!(!receipts.is_empty(), "the daemon wrote receipts at 0011");
    drop(conn);

    let shipped_0013 = digest_hex(&[MIGRATION_SQLS[12].1.as_bytes()]);
    for pass in ["upgrade", "reopen"] {
        shutdown(open_seeded(&dir, clock()));
        let conn = db(&dir);
        let after = all_rows(&conn, CHECKSUMS);
        assert_eq!(
            &after[..12],
            released(12).as_slice(),
            "{pass}: released checksums"
        );
        assert_eq!(after.len(), 19, "{pass}: 0013 to 0019 applied once");
        assert_eq!(
            after[12],
            vec![13.into(), shipped_0013.clone().into()],
            "{pass}: 0013 records the shipped sql"
        );
        assert_eq!(
            after[13],
            vec![14.into(), shipped_0014().into()],
            "{pass}: 0014 records the shipped sql"
        );
        assert_eq!(
            all_rows(&conn, predecessor_tables(11)[0]),
            receipts,
            "{pass}: daemon-written receipts survive"
        );
    }
}

#[tokio::test]
async fn wave4_0012_on_a_fresh_db() {
    let (_dir, conn) = fresh_db("migration-0012-fresh");
    assert_wave4_schema(&conn);
}

#[tokio::test]
async fn wave4_0013_on_a_fresh_db() {
    let (_dir, conn) = fresh_db("migration-0013-fresh");
    assert_wave4_schema(&conn);
}

#[tokio::test]
async fn a_db_with_a_tampered_0013_checksum_is_refused() {
    let (dir, conn) = fresh_db("migration-0013-tampered");
    conn.execute(
        "UPDATE schema_migrations SET checksum = 'tampered' WHERE version = 13",
        [],
    )
    .expect("tamper");
    drop(conn);
    match AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_environment(ENV, ENV)
            .with_clock(clock()),
    ) {
        Err(DaemonError::MigrationChecksum {
            version, recorded, ..
        }) => assert_eq!((version, recorded.as_str()), (13, "tampered")),
        Err(other) => panic!("expected a checksum refusal, got {other}"),
        Ok(daemon) => {
            shutdown(daemon);
            panic!("a tampered-0013 database opened");
        }
    }
}

#[tokio::test]
async fn a_db_with_a_tampered_0012_checksum_is_refused() {
    let (dir, conn) = fresh_db("migration-0012-tampered");
    conn.execute(
        "UPDATE schema_migrations SET checksum = 'tampered' WHERE version = 12",
        [],
    )
    .expect("tamper");
    drop(conn);
    match AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_environment(ENV, ENV)
            .with_clock(clock()),
    ) {
        Err(DaemonError::MigrationChecksum {
            version, recorded, ..
        }) => assert_eq!((version, recorded.as_str()), (12, "tampered")),
        Err(other) => panic!("expected a checksum refusal, got {other}"),
        Ok(daemon) => {
            shutdown(daemon);
            panic!("a tampered-0012 database opened");
        }
    }
}

const WAVE4_TABLES: [&str; 12] = [
    "thread_read_grants",
    "account_sources",
    "model_approval_policies",
    "model_approval_bindings",
    "model_approval_grants",
    "update_activations",
    "update_resume_list",
    "rotation_attempts",
    "import_sessions",
    "design_approvals",
    "browser_tab_policies",
    "lane_completion_witnesses",
];

/// `None` means the write must be accepted; `Some(text)` means it must be refused with exactly that constraint.
type Case = (&'static str, Option<&'static str>, String);

fn ok(name: &'static str, sql: &str) -> Case {
    (name, None, sql.to_owned())
}

fn refused(name: &'static str, reason: &'static str, sql: &str) -> Case {
    (name, Some(reason), sql.to_owned())
}

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn grant_row(id: &str, kind: &str, thread: &str) -> String {
    format!(
        "INSERT INTO thread_read_grants (grant_id, grantor_principal, grantee_kind, grantee_id,
           target_thread_id, target_mission_id, created_at_ms)
         VALUES ({id}, 'owner', '{kind}', 'p', '{thread}', 'm', 1)"
    )
}

fn account_row(id: &str, kind: &str, owner: &str, enabled: i64, secret: &str, url: &str) -> String {
    let (home, url) = if kind == "local" {
        ("'/s/accounts/claude/a'".to_owned(), "NULL".to_owned())
    } else {
        ("NULL".to_owned(), format!("'{url}'"))
    };
    format!(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, enabled, refresh_owner, home_path, base_url, secret_ref, created_at_ms, updated_at_ms)
         VALUES ('{id}', 'claude', 'org-1', '{kind}', 0, {enabled}, '{owner}', {home}, {url},
                 '{secret}', 1, 1)"
    )
}

fn binding_row(id: &str, state: &str) -> String {
    let (decided_at, decided_by, used_at) = match state {
        "pending" => ("NULL", "NULL", "NULL"),
        "used" => ("2", "'owner'", "3"),
        _ => ("2", "'owner'", "NULL"),
    };
    format!(
        "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
           reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms,
           decided_at_ms, decided_by, used_at_ms)
         VALUES ('{id}', 'implementer', 'implementer/primary', 'gpt-6.3-astra', 'high', 'a1', 1, 1,
                 '{state}', 1, {decided_at}, {decided_by}, {used_at})"
    )
}

fn import_row(id: &str, kind: &str, state: &str) -> String {
    format!(
        "INSERT INTO import_sessions (import_id, actor, source_kind, source_path, state, created_at_ms,
           updated_at_ms) VALUES ('{id}', 'owner', '{kind}', '/r', '{state}', 1, 1)"
    )
}

fn design_row(node: &str, kind: &str, artifact: &str, state: &str) -> String {
    let decided = if state == "pending" {
        "NULL, NULL"
    } else {
        "'owner', 2"
    };
    format!(
        "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
           content_digest, gate_state, approver, decided_at_ms, created_at_ms)
         VALUES ('p', '{node}', 1, '{kind}', '{artifact}', 'd', '{state}', {decided}, 1)"
    )
}

fn tab_row(id: &str, tab: &str, attachment: &str, approval: &str) -> String {
    format!(
        "INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id, frame_id,
           document_id, origin, attachment, external_origin_approval, created_at_ms)
         VALUES ('{id}', 'agent', 'm', 'prof', '{tab}', '0', 'doc', 'https://a.test', '{attachment}',
                 '{approval}', 1)"
    )
}

fn witness_row(attempt: i64, test_ids: &str, red_sha: &str, red_excerpt: &str) -> String {
    format!(
        "INSERT INTO lane_completion_witnesses (plan_id, node_id, attempt, test_command, test_ids,
           red_at_sha, red_exit_code, red_output_digest, red_excerpt, green_at_sha, green_exit_code,
           green_output_digest, green_excerpt, head_sha, diffstat, tests_passed, tests_failed, recorded_at)
         VALUES ('p', 'n', {attempt}, 'cargo test', '{test_ids}', '{red_sha}', 101, 'dr', {red_excerpt},
                 '{SHA_A}', 0, 'dg', 'ok', '{SHA_A}', '1 file', 1, 0, 1)"
    )
}

fn wave4_cases() -> Vec<Case> {
    let a =
        |id, kind, owner, enabled, secret, url| account_row(id, kind, owner, enabled, secret, url);
    vec![
        ok("a read grant", &grant_row("'g1'", "principal", "t")),
        refused(
            "a grant inserted revoked",
            "a read grant starts active",
            "INSERT INTO thread_read_grants (grant_id, grantor_principal, grantee_kind, grantee_id, target_thread_id, target_mission_id, created_at_ms, revoked_at_ms, revoked_by) VALUES ('g5', 'owner', 'agent', 'q', 't', 'm', 1, 2, 'owner')",
        ),
        refused(
            "a second active grant for one pair",
            "thread_read_grants rows are never replaced",
            &grant_row("'g2'", "principal", "t"),
        ),
        refused(
            "an unknown grantee kind",
            "thread_read_grants_grantee_kind",
            &grant_row("'g3'", "device", "t3"),
        ),
        refused(
            "a NULL grant id",
            "NOT NULL constraint failed: thread_read_grants.grant_id",
            &grant_row("NULL", "principal", "t4"),
        ),
        refused(
            "a revocation without its revoker",
            "thread_read_grants_revoker",
            "UPDATE thread_read_grants SET revoked_at_ms = 2 WHERE grant_id = 'g1'",
        ),
        refused(
            "retargeting a grant",
            "a read grant is immutable",
            "UPDATE thread_read_grants SET target_thread_id = 'other' WHERE grant_id = 'g1'",
        ),
        refused(
            "renaming a grant",
            "a read grant is immutable",
            "UPDATE thread_read_grants SET grant_id = 'g9' WHERE grant_id = 'g1'",
        ),
        ok(
            "revoking it",
            "UPDATE thread_read_grants SET revoked_at_ms = 2, revoked_by = 'owner' WHERE grant_id = 'g1'",
        ),
        refused(
            "reviving a revoked grant",
            "a read grant is immutable",
            "UPDATE thread_read_grants SET revoked_at_ms = NULL, revoked_by = NULL WHERE grant_id = 'g1'",
        ),
        ok(
            "a local source",
            &a("a1", "local", "local_harness", 1, "keychain:a1", ""),
        ),
        refused(
            "a second enabled refresh owner for one provider account",
            "account_sources rows are never replaced",
            &a(
                "a2",
                "cliproxy",
                "cliproxy",
                1,
                "keychain:proxy",
                "https://proxy.test",
            ),
        ),
        ok(
            "the same provider account disabled behind the proxy",
            &a(
                "a2",
                "cliproxy",
                "cliproxy",
                0,
                "keychain:proxy",
                "https://proxy.test",
            ),
        ),
        refused(
            "enabling the second owner",
            "account_sources rows are never replaced",
            "UPDATE account_sources SET enabled = 1 WHERE account_id = 'a2'",
        ),
        refused(
            "an unknown source kind",
            "account_sources_source_kind",
            &a("a3", "remote", "none", 0, "vault:r", "https://r.test"),
        ),
        refused(
            "an unknown provider",
            "account_sources_provider",
            &a("a3", "custom", "none", 0, "vault:r", "https://r.test")
                .replace("'claude'", "'anthropic'"),
        ),
        refused(
            "a raw key in secret_ref",
            "account_sources_secret_ref",
            &a(
                "a4",
                "custom",
                "none",
                0,
                "sk-ant-raw",
                "https://gw.test/v1",
            ),
        ),
        refused(
            "credentials in the base url",
            "account_sources_base_url",
            &a(
                "a4",
                "custom",
                "none",
                0,
                "vault:gw",
                "https://user:pass@gw.test/v1",
            ),
        ),
        refused(
            "a non-http base url",
            "account_sources_base_url",
            &a("a4", "custom", "none", 0, "vault:gw", "file:///etc/passwd"),
        ),
        ok(
            "a custom source with a vault ref",
            &a("a4", "custom", "none", 0, "vault:gw", "https://gw.test/v1"),
        ),
        refused(
            "a local source without its isolated home",
            "account_sources_local_home",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, enabled, refresh_owner, created_at_ms, updated_at_ms) VALUES ('a5', 'codex', 'u5', 'local', 0, 0, 'local_harness', 1, 1)",
        ),
        refused(
            "a cliproxy source refreshed by the local harness",
            "account_sources_local_owner",
            &a(
                "a6",
                "cliproxy",
                "local_harness",
                0,
                "keychain:p",
                "https://proxy.test",
            ),
        ),
        ok(
            "bumping a generation",
            "UPDATE account_sources SET generation = 2 WHERE account_id = 'a1'",
        ),
        refused(
            "a generation that goes backwards",
            "account generation never decreases",
            "UPDATE account_sources SET generation = 1 WHERE account_id = 'a1'",
        ),
        refused(
            "an endpoint change without a bump",
            "an account binding change must bump its generation",
            "UPDATE account_sources SET base_url = 'https://gw2.test/v1' WHERE account_id = 'a4'",
        ),
        refused(
            "a secret change without a bump",
            "an account binding change must bump its generation",
            "UPDATE account_sources SET secret_ref = 'vault:gw2' WHERE account_id = 'a4'",
        ),
        ok(
            "an endpoint change with a bump",
            "UPDATE account_sources SET base_url = 'https://gw2.test/v1', generation = 2 WHERE account_id = 'a4'",
        ),
        refused(
            "a query string in the base url",
            "account_sources_base_url",
            &a(
                "a7",
                "custom",
                "none",
                0,
                "vault:gw",
                "https://gw.test/v1?key=raw",
            ),
        ),
        refused(
            "a fragment in the base url",
            "account_sources_base_url",
            &a(
                "a7",
                "custom",
                "none",
                0,
                "vault:gw",
                "https://gw.test/v1#raw",
            ),
        ),
        ok(
            "a Windows drive-letter home",
            r"INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, enabled, refresh_owner, home_path, created_at_ms, updated_at_ms) VALUES ('w1', 'codex', 'w1', 'local', 0, 1, 'local_harness', 'C:\Users\me\akort\w1', 1, 1)",
        ),
        ok(
            "a Windows UNC home",
            r"INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, enabled, refresh_owner, home_path, created_at_ms, updated_at_ms) VALUES ('w2', 'codex', 'w2', 'local', 0, 1, 'local_harness', '\\server\share\w2', 1, 1)",
        ),
        refused(
            "an empty home",
            "account_sources_home_path",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, enabled, refresh_owner, home_path, created_at_ms, updated_at_ms) VALUES ('w3', 'codex', 'w3', 'local', 0, 1, 'local_harness', '', 1, 1)",
        ),
        refused(
            "deleting an account",
            "accounts are disabled, never deleted",
            "DELETE FROM account_sources WHERE account_id = 'a4'",
        ),
        ok(
            "an approval policy",
            "INSERT INTO model_approval_policies (role, model, require_owner_approval, min_remaining_quota_pct, policy_revision, updated_at_ms) VALUES ('implementer', 'gpt-6.3-astra', 1, 20, 1, 1)",
        ),
        refused(
            "a quota floor over 100%",
            "model_approval_policies_quota_pct",
            "INSERT INTO model_approval_policies (role, model, require_owner_approval, min_remaining_quota_pct, policy_revision, updated_at_ms) VALUES ('lead', 'm', 0, 101, 1, 1)",
        ),
        refused(
            "a policy change without a bump",
            "a policy change must bump its revision",
            "UPDATE model_approval_policies SET require_owner_approval = 0 WHERE role = 'implementer'",
        ),
        ok(
            "a policy change with a bump",
            "UPDATE model_approval_policies SET require_owner_approval = 0, policy_revision = 2 WHERE role = 'implementer'",
        ),
        refused(
            "deleting a policy",
            "policies are relaxed by a revision bump, never deleted",
            "DELETE FROM model_approval_policies WHERE role = 'implementer'",
        ),
        ok("a pending binding", &binding_row("ap1", "pending")),
        refused(
            "a second live binding for the exact tuple",
            "model_approval_bindings rows are never replaced",
            &binding_row("ap2", "pending"),
        ),
        refused(
            "an unknown binding state",
            "model_approval_bindings_state",
            &format!(
                "DROP TRIGGER model_approval_bindings_insert_pending; {}",
                binding_row("ap3", "expired").replace("'high'", "'low'")
            ),
        ),
        refused(
            "a binding inserted approved",
            "an approval binding starts pending",
            &binding_row("ap3", "approved").replace("'high'", "'low'"),
        ),
        refused(
            "using a pending binding",
            "approval bindings move pending -> approved|denied -> used only",
            "UPDATE model_approval_bindings SET state = 'used', decided_at_ms = 2, decided_by = 'owner', used_at_ms = 3 WHERE approval_id = 'ap1'",
        ),
        ok(
            "approving it",
            "UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = 2, decided_by = 'owner' WHERE approval_id = 'ap1'",
        ),
        ok(
            "using it",
            "UPDATE model_approval_bindings SET state = 'used', used_at_ms = 3 WHERE approval_id = 'ap1'",
        ),
        refused(
            "reusing a used binding",
            "approval bindings move pending -> approved|denied -> used only",
            "UPDATE model_approval_bindings SET state = 'approved', used_at_ms = NULL WHERE approval_id = 'ap1'",
        ),
        ok(
            "a new binding once the old one is used",
            &binding_row("ap2", "pending"),
        ),
        refused(
            "rebinding to another account generation",
            "an approval binding tuple is immutable",
            "UPDATE model_approval_bindings SET account_generation = 2 WHERE approval_id = 'ap2'",
        ),
        ok(
            "an update",
            "INSERT INTO update_activations (update_id, listed_at_ms) VALUES ('u1', 1); INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms) VALUES ('u1', 'agent', 1)",
        ),
        refused(
            "an activation inserted committed",
            "an activation starts uncommitted",
            "INSERT INTO update_activations (update_id, listed_at_ms, activation_committed, activation_committed_at_ms) VALUES ('u2', 1, 1, 1)",
        ),
        refused(
            "a resume entry inserted resumed",
            "a resume entry starts unresumed",
            "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms, resumed_at_ms) VALUES ('u1', 'agent-2', 1, 2)",
        ),
        refused(
            "a NULL update id",
            "NOT NULL constraint failed: update_activations.update_id",
            "INSERT INTO update_activations (update_id, listed_at_ms) VALUES (NULL, 1)",
        ),
        refused(
            "a resume entry for an unknown update",
            "FOREIGN KEY constraint failed",
            "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms) VALUES ('u-none', 'agent', 1)",
        ),
        refused(
            "resuming before the activation commits",
            "agents resume only after the activation commits",
            "UPDATE update_resume_list SET resumed_at_ms = 2 WHERE update_id = 'u1'",
        ),
        refused(
            "a committed flag without its timestamp",
            "update_activations_committed_at",
            "UPDATE update_activations SET activation_committed = 1 WHERE update_id = 'u1'",
        ),
        ok(
            "committing the activation",
            "UPDATE update_activations SET activation_committed = 1, activation_committed_at_ms = 2 WHERE update_id = 'u1'",
        ),
        refused(
            "uncommitting it",
            "a committed activation is final",
            "UPDATE update_activations SET activation_committed = 0, activation_committed_at_ms = NULL WHERE update_id = 'u1'",
        ),
        ok(
            "resuming the agent",
            "UPDATE update_resume_list SET resumed_at_ms = 3 WHERE update_id = 'u1'",
        ),
        refused(
            "resuming it twice",
            "an agent resumes once per update",
            "UPDATE update_resume_list SET resumed_at_ms = 4 WHERE update_id = 'u1'",
        ),
        ok(
            "a rotation attempt",
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id, to_account_id, reason, outcome, started_at_ms) VALUES ('r1', 'agent', 'claude', 'a1', 'a2', 'rate_limited', 'pending', 1)",
        ),
        refused(
            "an attempt inserted finished",
            "a rotation attempt starts pending",
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, reason, outcome, started_at_ms, finished_at_ms) VALUES ('r2', 'agent', 'claude', 'x', 'switched', 1, 2)",
        ),
        ok(
            "an attempt with no target yet",
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id, reason, outcome, started_at_ms) VALUES ('r3', 'agent', 'claude', 'a1', 'cooldown', 'pending', 1)",
        ),
        ok(
            "assigning the target while switching",
            "UPDATE rotation_attempts SET to_account_id = 'a4', outcome = 'switched', finished_at_ms = 2 WHERE attempt_id = 'r3'",
        ),
        refused(
            "an unknown outcome",
            "rotation_attempts_outcome",
            "DROP TRIGGER rotation_attempts_insert_pending; INSERT INTO rotation_attempts (attempt_id, agent_id, provider, reason, outcome, started_at_ms, finished_at_ms) VALUES ('r2', 'agent', 'claude', 'x', 'maybe', 1, 2)",
        ),
        refused(
            "a finished attempt without its end",
            "rotation_attempts_finished_at",
            "UPDATE rotation_attempts SET outcome = 'switched' WHERE attempt_id = 'r1'",
        ),
        ok(
            "finishing it",
            "UPDATE rotation_attempts SET outcome = 'switched', finished_at_ms = 2 WHERE attempt_id = 'r1'",
        ),
        refused(
            "retargeting a pending attempt",
            "a rotation attempt is immutable once finished",
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, to_account_id, reason, outcome, started_at_ms) VALUES ('r4', 'agent', 'claude', 'a1', 'x', 'pending', 1); UPDATE rotation_attempts SET to_account_id = 'a4' WHERE attempt_id = 'r4'",
        ),
        refused(
            "reopening a finished attempt",
            "a rotation attempt is immutable once finished",
            "UPDATE rotation_attempts SET outcome = 'pending', finished_at_ms = NULL WHERE attempt_id = 'r1'",
        ),
        ok("an import preview", &import_row("i1", "repo", "previewed")),
        refused(
            "an unknown import state",
            "import_sessions_state",
            &format!(
                "DROP TRIGGER import_sessions_insert_previewed; {}",
                import_row("i2", "repo", "imported")
            ),
        ),
        refused(
            "an import inserted committed",
            "an import starts previewed",
            &import_row("i2", "repo", "committed"),
        ),
        refused(
            "an unknown import source",
            "import_sessions_source_kind",
            &import_row("i2", "tarball", "previewed"),
        ),
        refused(
            "committing an unstaged import",
            "import sessions move previewed -> staged -> committed -> removed",
            "UPDATE import_sessions SET state = 'committed' WHERE import_id = 'i1'",
        ),
        refused(
            "moving an import to another path",
            "an import identity is immutable",
            "UPDATE import_sessions SET source_path = '/other' WHERE import_id = 'i1'",
        ),
        ok(
            "staging",
            "UPDATE import_sessions SET state = 'staged' WHERE import_id = 'i1'",
        ),
        ok(
            "committing",
            "UPDATE import_sessions SET state = 'committed' WHERE import_id = 'i1'",
        ),
        refused(
            "cancelling a committed import",
            "import sessions move previewed -> staged -> committed -> removed",
            "UPDATE import_sessions SET state = 'cancelled' WHERE import_id = 'i1'",
        ),
        ok(
            "removing it",
            "UPDATE import_sessions SET state = 'removed' WHERE import_id = 'i1'",
        ),
        refused(
            "reviving a removed import",
            "import sessions move previewed -> staged -> committed -> removed",
            "UPDATE import_sessions SET state = 'staged' WHERE import_id = 'i1'",
        ),
        ok(
            "a pending design",
            &design_row("n", "akort_design", "ui/home.akort.design.json", "pending"),
        ),
        refused(
            "a native design under another extension",
            "design_approvals_native_ext",
            &design_row("n2", "akort_design", "ui/home.json", "pending"),
        ),
        refused(
            "an unknown artifact kind",
            "design_approvals_artifact_kind",
            &design_row("n2", "sketch", "ui/home.sketch", "pending"),
        ),
        refused(
            "a design inserted approved",
            "a design revision starts pending or waived",
            &design_row("n2", "external_fig", "figma://f", "approved"),
        ),
        refused(
            "an over-long design digest",
            "design_approvals_digest_len",
            &design_row("n2", "external_fig", "figma://f", "pending")
                .replace("'d'", "substr(hex(zeroblob(129)), 1, 129)"),
        ),
        refused(
            "an unknown gate state",
            "design_approvals_gate_state",
            &format!(
                "DROP TRIGGER design_approvals_insert_initial; {}",
                design_row("n2", "external_fig", "figma://f", "skipped")
            ),
        ),
        refused(
            "an approval without an approver",
            "design_approvals_approver",
            "UPDATE design_approvals SET gate_state = 'approved', decided_at_ms = 2 WHERE node_id = 'n'",
        ),
        refused(
            "swapping a pending artifact",
            "a design revision is immutable",
            "UPDATE design_approvals SET content_digest = 'd2' WHERE node_id = 'n'",
        ),
        refused(
            "moving a design to another node",
            "a design revision is immutable",
            "UPDATE design_approvals SET node_id = 'n9' WHERE node_id = 'n'",
        ),
        ok(
            "approving",
            "UPDATE design_approvals SET gate_state = 'approved', approver = 'owner', decided_at_ms = 2 WHERE node_id = 'n'",
        ),
        refused(
            "reopening an approved design",
            "a design gate decision is final",
            "UPDATE design_approvals SET gate_state = 'pending', approver = NULL, decided_at_ms = NULL WHERE node_id = 'n'",
        ),
        refused(
            "a waiver without a reason",
            "design_approvals_waiver",
            "INSERT INTO design_approvals (plan_id, node_id, revision, gate_state, approver, decided_at_ms, created_at_ms) VALUES ('p', 'w', 1, 'waived', 'owner', 1, 1)",
        ),
        ok(
            "a waiver with a reason and no artifact",
            "INSERT INTO design_approvals (plan_id, node_id, revision, gate_state, approver, decided_at_ms, waiver_reason, created_at_ms) VALUES ('p', 'w', 1, 'waived', 'owner', 1, 'backend only', 1)",
        ),
        refused(
            "a pending gate without an artifact",
            "design_approvals_needs_artifact",
            "INSERT INTO design_approvals (plan_id, node_id, revision, gate_state, created_at_ms) VALUES ('p', 'x', 1, 'pending', 1)",
        ),
        ok(
            "a tab binding",
            &tab_row("b1", "7", "akort_tab_group", "pending"),
        ),
        refused(
            "a duplicate active binding",
            "browser_tab_policies rows are never replaced",
            &tab_row("b2", "7", "akort_tab_group", "pending"),
        ),
        refused(
            "an unattached tab",
            "browser_tab_policies_attachment",
            &tab_row("b3", "8", "any_tab", "not_required"),
        ),
        refused(
            "a binding inserted approved",
            "a browser binding starts live and undecided",
            &tab_row("b3", "8", "user_attached", "approved"),
        ),
        refused(
            "a binding inserted revoked",
            "a browser binding starts live and undecided",
            &tab_row("b3", "8", "user_attached", "pending")
                .replace("created_at_ms)", "created_at_ms, revoked_at_ms)")
                .replace("'pending', 1)", "'pending', 1, 2)"),
        ),
        refused(
            "an unknown approval state",
            "browser_tab_policies_approval",
            &format!(
                "DROP TRIGGER browser_tab_policies_insert_initial; {}",
                tab_row("b3", "8", "user_attached", "granted")
            ),
        ),
        refused(
            "a NULL binding id",
            "NOT NULL constraint failed: browser_tab_policies.binding_id",
            &tab_row("b3", "8", "user_attached", "pending").replace("'b3'", "NULL"),
        ),
        refused(
            "moving a binding to another document",
            "a browser binding is immutable",
            "UPDATE browser_tab_policies SET document_id = 'doc2' WHERE binding_id = 'b1'",
        ),
        ok(
            "approving the external origin",
            "UPDATE browser_tab_policies SET external_origin_approval = 'approved' WHERE binding_id = 'b1'",
        ),
        refused(
            "flipping an approved origin back",
            "external origin approval moves pending -> approved|denied only",
            "UPDATE browser_tab_policies SET external_origin_approval = 'pending' WHERE binding_id = 'b1'",
        ),
        ok(
            "revoking the binding",
            "UPDATE browser_tab_policies SET revoked_at_ms = 2 WHERE binding_id = 'b1'",
        ),
        refused(
            "reviving a revoked binding",
            "a revoked browser binding is final",
            "UPDATE browser_tab_policies SET revoked_at_ms = NULL WHERE binding_id = 'b1'",
        ),
        ok(
            "rebinding after revocation",
            &tab_row("b2", "7", "akort_tab_group", "pending"),
        ),
        ok("a witness", &witness_row(1, "[\"t\"]", SHA_A, "'fail'")),
        refused(
            "test ids that are not a JSON array",
            "lane_completion_witnesses_test_ids",
            &witness_row(2, "t", SHA_A, "'fail'"),
        ),
        refused(
            "test ids that are not strings",
            "test_ids is a JSON array of strings",
            &witness_row(2, "[1]", SHA_A, "'fail'"),
        ),
        refused(
            "an over-long output digest",
            "lane_completion_witnesses_red_digest",
            &witness_row(2, "[]", SHA_A, "'fail'")
                .replace("'dr'", "substr(hex(zeroblob(129)), 1, 129)"),
        ),
        refused(
            "a non-hex sha",
            "lane_completion_witnesses_red_sha",
            &witness_row(2, "[]", "HEAD", "'fail'"),
        ),
        refused(
            "an over-long excerpt",
            "lane_completion_witnesses_red_excerpt",
            &witness_row(2, "[]", SHA_A, "substr(hex(zeroblob(4097)), 1, 4097)"),
        ),
        refused(
            "rewriting a witness",
            "a lane completion witness is immutable",
            "UPDATE lane_completion_witnesses SET tests_failed = 1 WHERE plan_id = 'p'",
        ),
    ]
}

fn requester_binding_row(id: &str, mission: &str, agent: &str, scope: &str) -> String {
    format!(
        "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
           reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms,
           requester_mission_id, requester_agent_id, scope)
         VALUES ('{id}', 'f224-role', 'f224/route', 'f224-model', 'high', 'f224-acct', 1, 1,
                 'pending', 1, '{mission}', '{agent}', '{scope}')"
    )
}

fn approval_grant_row(id: &str, scope: &str, mission: &str) -> String {
    format!(
        "INSERT INTO model_approval_grants (grant_id, scope, mission_id, role, route_spec,
           selected_model, reasoning_effort, account_id, account_generation, policy_revision,
           granted_by, granted_at_ms)
         VALUES ('{id}', '{scope}', {mission}, 'f224-grant-role', 'f224/grant', 'f224-model',
                 'high', 'f224-acct', 1, 1, 'owner', 1)"
    )
}

fn witness_expr(plan: &str, node: &str, attempt: i64, test_ids: &str) -> String {
    format!(
        "INSERT INTO lane_completion_witnesses (plan_id, node_id, attempt, test_command, test_ids,
           red_at_sha, red_exit_code, red_output_digest, red_excerpt, green_at_sha, green_exit_code,
           green_output_digest, green_excerpt, head_sha, diffstat, tests_passed, tests_failed, recorded_at)
         VALUES ({plan}, {node}, {attempt}, 'cargo test', {test_ids}, '{SHA_A}', 101, 'red-digest',
                 'red', '{SHA_A}', 0, 'green-digest', 'green', '{SHA_A}', '1 file', 1, 0, 1)"
    )
}

fn wave4_0013_cases() -> Vec<Case> {
    let mut cases = vec![
        ok(
            "F202 executed_model_mismatch is a guardrail kind",
            "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
             VALUES ('f202-mismatch', 'm-f202', 'executed_model_mismatch', '2026-12-01T00:00:00Z')",
        ),
        refused(
            "F202 an unknown guardrail kind",
            "guardrail_events_kind",
            "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
             VALUES ('f202-bad-kind', 'm-f202', 'lead_direct_work', '2026-12-01T00:00:00Z')",
        ),
        refused(
            "F202 a NULL guardrail event id",
            "NOT NULL constraint failed: guardrail_events.event_id",
            "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
             VALUES (NULL, 'm-f202', 'stale_sha_blocked', '2026-12-01T00:00:00Z')",
        ),
        refused(
            "F202 an empty guardrail event id",
            "guardrail_events_event_id",
            "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
             VALUES ('', 'm-f202', 'stale_sha_blocked', '2026-12-01T00:00:00Z')",
        ),
        refused(
            "F202 a BLOB guardrail event id",
            "guardrail_events_event_id",
            "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
             VALUES (X'0102', 'm-f202', 'stale_sha_blocked', '2026-12-01T00:00:00Z')",
        ),
        // F224: once bindings are scoped to their requester and approval may widen the scope once.
        ok(
            "F224 first requester holds a pending once binding",
            &requester_binding_row("f224-b1", "m1", "a1", "once"),
        ),
        ok(
            "F224 second requester holds its own pending once binding",
            &requester_binding_row("f224-b2", "m2", "a2", "once"),
        ),
        refused(
            "F224 same requester duplicate live once binding",
            "model_approval_bindings rows are never replaced",
            &requester_binding_row("f224-b3", "m1", "a1", "once"),
        ),
        refused(
            "F224 pending binding scope change to mission",
            "an approval binding scope changes only when it is approved",
            "UPDATE model_approval_bindings SET scope = 'mission' WHERE approval_id = 'f224-b1'",
        ),
        refused(
            "F224 pending binding scope change to role",
            "an approval binding scope changes only when it is approved",
            "UPDATE model_approval_bindings SET scope = 'role' WHERE approval_id = 'f224-b1'",
        ),
        refused(
            "F224 requester_mission_id is immutable",
            "an approval binding requester is immutable",
            "UPDATE model_approval_bindings SET requester_mission_id = 'm9' WHERE approval_id = 'f224-b1'",
        ),
        refused(
            "F224 requester_agent_id is immutable",
            "an approval binding requester is immutable",
            "UPDATE model_approval_bindings SET requester_agent_id = 'a9' WHERE approval_id = 'f224-b1'",
        ),
        refused(
            "F224 an unknown binding scope",
            "model_approval_bindings_scope",
            &requester_binding_row("f224-badscope", "m8", "a8", "galaxy"),
        ),
        refused(
            "F400 a pending mission-scope binding is refused",
            "an approval binding starts with once scope",
            &requester_binding_row("f400-mission", "m7", "a7", "mission"),
        ),
        refused(
            "F400 a pending role-scope binding is refused",
            "an approval binding starts with once scope",
            &requester_binding_row("f400-role", "m7", "a7", "role"),
        ),
        refused(
            "F400 an invalid binding scope still reports the constraint",
            "model_approval_bindings_scope",
            &requester_binding_row("f400-forever", "m7", "a7", "forever"),
        ),
        ok(
            "F224 approval widens a once binding to the mission",
            "UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = 2,
               decided_by = 'owner', scope = 'mission' WHERE approval_id = 'f224-b1'",
        ),
        ok(
            "F224 approval widens a once binding to the role",
            "UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = 2,
               decided_by = 'owner', scope = 'role' WHERE approval_id = 'f224-b2'",
        ),
        refused(
            "F224 decided_by is final on an approved binding",
            "an approval decision is final",
            "UPDATE model_approval_bindings SET decided_by = 'mallory' WHERE approval_id = 'f224-b1'",
        ),
        ok(
            "F224 using the approved binding",
            "UPDATE model_approval_bindings SET state = 'used', used_at_ms = 3 WHERE approval_id = 'f224-b1'",
        ),
        refused(
            "F224 scope change on a used binding",
            "a denied or used approval binding is immutable",
            "UPDATE model_approval_bindings SET scope = 'role' WHERE approval_id = 'f224-b1'",
        ),
        refused(
            "F224 decided_by change on a used binding",
            "a denied or used approval binding is immutable",
            "UPDATE model_approval_bindings SET decided_by = 'mallory' WHERE approval_id = 'f224-b1'",
        ),
        refused(
            "F224 decided_at change on a used binding",
            "a denied or used approval binding is immutable",
            "UPDATE model_approval_bindings SET decided_at_ms = 9 WHERE approval_id = 'f224-b1'",
        ),
        ok(
            "F224 a binding to deny",
            &requester_binding_row("f224-b4", "m3", "a3", "once"),
        ),
        ok(
            "F224 denying the binding",
            "UPDATE model_approval_bindings SET state = 'denied', decided_at_ms = 2,
               decided_by = 'owner' WHERE approval_id = 'f224-b4'",
        ),
        refused(
            "F224 scope change on a denied binding",
            "a denied or used approval binding is immutable",
            "UPDATE model_approval_bindings SET scope = 'mission' WHERE approval_id = 'f224-b4'",
        ),
        refused(
            "F224 decided_by change on a denied binding",
            "a denied or used approval binding is immutable",
            "UPDATE model_approval_bindings SET decided_by = 'mallory' WHERE approval_id = 'f224-b4'",
        ),
        refused(
            "F224 decided_at change on a denied binding",
            "a denied or used approval binding is immutable",
            "UPDATE model_approval_bindings SET decided_at_ms = 9 WHERE approval_id = 'f224-b4'",
        ),
        refused(
            "F224 deleting a used binding",
            "model_approval_bindings rows are never deleted",
            "DELETE FROM model_approval_bindings WHERE approval_id = 'f224-b1'",
        ),
        refused(
            "F224 deleting a denied binding",
            "model_approval_bindings rows are never deleted",
            "DELETE FROM model_approval_bindings WHERE approval_id = 'f224-b4'",
        ),
        refused(
            "F224 an unknown grant scope",
            "model_approval_grants_scope",
            &approval_grant_row("f224-g-badscope", "galaxy", "NULL"),
        ),
        refused(
            "F224 a mission grant needs a mission",
            "model_approval_grants_mission",
            &approval_grant_row("f224-g-null", "mission", "NULL"),
        ),
        refused(
            "F224 a mission grant needs a non-empty mission",
            "model_approval_grants_mission_id",
            &approval_grant_row("f224-g-empty", "mission", "''"),
        ),
        refused(
            "F224 a role grant refuses a mission",
            "model_approval_grants_mission",
            &approval_grant_row("f224-g-rolem", "role", "'m-f224'"),
        ),
        ok(
            "F224 a mission grant",
            &approval_grant_row("f224-g1", "mission", "'m-f224'"),
        ),
        ok(
            "F224 a role grant",
            &approval_grant_row("f224-g2", "role", "NULL"),
        ),
        refused(
            "F224 an active duplicate mission grant",
            "model_approval_grants rows are never replaced",
            &approval_grant_row("f224-g3", "mission", "'m-f224'"),
        ),
        refused(
            "F224 an active duplicate role grant",
            "model_approval_grants rows are never replaced",
            &approval_grant_row("f224-g4", "role", "NULL"),
        ),
        refused(
            "F224 a duplicate grant id",
            "model_approval_grants rows are never replaced",
            &approval_grant_row("f224-g1", "mission", "'m-other'"),
        ),
        refused(
            "F224 a grant inserted revoked",
            "a model approval grant starts active",
            "INSERT INTO model_approval_grants (grant_id, scope, mission_id, role, route_spec,
               selected_model, reasoning_effort, account_id, account_generation, policy_revision,
               granted_by, granted_at_ms, revoked_at_ms, revoked_by)
             VALUES ('f224-g-revoked', 'role', NULL, 'f224-grant-role-r', 'f224/grant-r', 'f224-model',
                     'high', 'f224-acct', 1, 1, 'owner', 1, 2, 'owner')",
        ),
        refused(
            "F224 a grant binding field is immutable",
            "a model approval grant is immutable once issued and revocation is final",
            "UPDATE model_approval_grants SET account_generation = 2 WHERE grant_id = 'f224-g1'",
        ),
        refused(
            "F224 a grant role is immutable",
            "a model approval grant is immutable once issued and revocation is final",
            "UPDATE model_approval_grants SET role = 'f224-other' WHERE grant_id = 'f224-g1'",
        ),
        refused(
            "F224 a grant mission is immutable",
            "a model approval grant is immutable once issued and revocation is final",
            "UPDATE model_approval_grants SET mission_id = 'm-other' WHERE grant_id = 'f224-g1'",
        ),
        refused(
            "F224 revocation needs its revoker",
            "model_approval_grants_revoker",
            "UPDATE model_approval_grants SET revoked_at_ms = 2 WHERE grant_id = 'f224-g1'",
        ),
        ok(
            "F224 revoking the mission grant",
            "UPDATE model_approval_grants SET revoked_at_ms = 2, revoked_by = 'owner'
             WHERE grant_id = 'f224-g1'",
        ),
        refused(
            "F224 reviving a revoked grant",
            "a model approval grant is immutable once issued and revocation is final",
            "UPDATE model_approval_grants SET revoked_at_ms = NULL, revoked_by = NULL
             WHERE grant_id = 'f224-g1'",
        ),
        refused(
            "F224 mutating a revoked grant",
            "a model approval grant is immutable once issued and revocation is final",
            "UPDATE model_approval_grants SET revoked_at_ms = 3 WHERE grant_id = 'f224-g1'",
        ),
        refused(
            "F224 mutating a revoked grant's binding",
            "a model approval grant is immutable once issued and revocation is final",
            "UPDATE model_approval_grants SET account_id = 'f224-acct2' WHERE grant_id = 'f224-g1'",
        ),
        ok(
            "F224 re-granting after revocation",
            &approval_grant_row("f224-g5", "mission", "'m-f224'"),
        ),
        refused(
            "F224 deleting a mission grant",
            "model_approval_grants rows are never deleted",
            "DELETE FROM model_approval_grants WHERE grant_id = 'f224-g1'",
        ),
        refused(
            "F224 deleting a role grant",
            "model_approval_grants rows are never deleted",
            "DELETE FROM model_approval_grants WHERE grant_id = 'f224-g2'",
        ),
        // F292: local homes pin once and a re-pin must bump the generation.
        ok(
            "F292 an unpinned local account",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, created_at_ms, updated_at_ms)
             VALUES ('f292-local', 'codex', 'f292-local-acct', 'local', 0, 0, 'local_harness',
                     '/s/f292', 1, 1)",
        ),
        ok(
            "F292 initial home pin without a bump",
            "UPDATE account_sources SET home_dev = 10, home_ino = 20,
               home_chain_pins = '[[1,2],[10,20]]' WHERE account_id = 'f292-local'",
        ),
        refused(
            "F292 re-pinning home_ino without a bump",
            "an account binding change must bump its generation",
            "UPDATE account_sources SET home_ino = 21 WHERE account_id = 'f292-local'",
        ),
        refused(
            "F292 re-pinning chain pins without a bump",
            "an account binding change must bump its generation",
            "UPDATE account_sources SET home_chain_pins = '[]' WHERE account_id = 'f292-local'",
        ),
        ok(
            "F292 re-pinning home_ino with a bump",
            "UPDATE account_sources SET home_dev = 10, home_ino = 21,
               home_chain_pins = '[[1,2],[10,21]]', generation = 2 WHERE account_id = 'f292-local'",
        ),
        ok(
            "F292 re-pinning chain pins with a bump",
            "UPDATE account_sources SET home_dev = 10, home_ino = 22,
               home_chain_pins = '[[1,2],[10,22]]', generation = 3
             WHERE account_id = 'f292-local'",
        ),
        refused(
            "F292 unpinning a local home",
            "a pinned local account home is never unpinned",
            "UPDATE account_sources SET home_dev = NULL, home_ino = NULL, generation = 4
             WHERE account_id = 'f292-local'",
        ),
        refused(
            "F292 unpinning local chain pins",
            "a pinned local account home is never unpinned",
            "UPDATE account_sources SET home_chain_pins = NULL, generation = 4
             WHERE account_id = 'f292-local'",
        ),
        refused(
            "F292 unpaired home_dev update",
            "a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account",
            "UPDATE account_sources SET home_dev = 11, home_ino = NULL, generation = 4
             WHERE account_id = 'f292-local'",
        ),
        refused(
            "F292 non-array home_chain_pins",
            "account_sources_home_chain_pins",
            "UPDATE account_sources SET home_chain_pins = '{}', generation = 4
             WHERE account_id = 'f292-local'",
        ),
        refused(
            "F292 BLOB home_chain_pins",
            "account_sources_home_chain_pins",
            "UPDATE account_sources SET home_chain_pins = CAST('[]' AS BLOB), generation = 4
             WHERE account_id = 'f292-local'",
        ),
        refused(
            "F292 unpaired home_dev insertion",
            "a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, home_dev, created_at_ms, updated_at_ms)
             VALUES ('f292-unpaired', 'codex', 'f292-unpaired-acct', 'local', 0, 0, 'local_harness',
                     '/s/unpaired', 1, 1, 1)",
        ),
        ok(
            "F292 a local account inserted pinned",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, home_dev, home_ino, home_chain_pins,
               created_at_ms, updated_at_ms)
             VALUES ('f292-pinned', 'codex', 'f292-pinned-acct', 'local', 0, 0, 'local_harness',
                     '/s/pinned', 10, 20, '[[1,2],[10,20]]', 1, 1)",
        ),
        ok(
            "F292 a non-local account for pin checks",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('f292-custom', 'claude', 'f292-custom-acct', 'custom', 0, 0, 'none',
                     'https://f292.test', 'vault:f292', 1, 1)",
        ),
        refused(
            "F292 pinning a non-local account",
            "a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account",
            "UPDATE account_sources SET home_dev = 1, home_ino = 2 WHERE account_id = 'f292-custom'",
        ),
        // F401: complete pins with a non-empty integer pair chain whose leaf matches the home.
        refused(
            "F401 partial pin with dev and ino but no chain",
            "a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, home_dev, home_ino, created_at_ms, updated_at_ms)
             VALUES ('f401-partial', 'codex', 'f401-partial', 'local', 0, 0, 'local_harness',
                     '/s/partial', 10, 20, 1, 1)",
        ),
        refused(
            "F401 partial pin with chain but no dev or ino",
            "a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, home_chain_pins, created_at_ms, updated_at_ms)
             VALUES ('f401-chain-only', 'codex', 'f401-chain-only', 'local', 0, 0, 'local_harness',
                     '/s/chain-only', '[[1,2],[10,20]]', 1, 1)",
        ),
        refused(
            "F401 empty chain pin",
            "a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account",
            "UPDATE account_sources SET home_dev = 10, home_ino = 20, home_chain_pins = '[]',
               generation = 5 WHERE account_id = 'f292-local'",
        ),
        refused(
            "F401 malformed chain element pin",
            "a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account",
            "UPDATE account_sources SET home_dev = 1, home_ino = 2, home_chain_pins = '[[1,\"2\"]]',
               generation = 5 WHERE account_id = 'f292-local'",
        ),
        refused(
            "F401 chain leaf mismatch pin",
            "a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account",
            "UPDATE account_sources SET home_dev = 10, home_ino = 20,
               home_chain_pins = '[[1,2],[99,99]]', generation = 5 WHERE account_id = 'f292-local'",
        ),
        // F397: implicit rowids are never replaced, nonpositive or rewritten.
        ok(
            "F397 a design row for rowid checks",
            "INSERT INTO design_approvals (rowid, plan_id, node_id, revision, artifact_kind,
               artifact_ref, content_digest, gate_state, created_at_ms)
             VALUES (5, 'f397-plan', 'f397-node', 1, 'external_fig', 'figma://f397', 'd', 'pending', 1)",
        ),
        refused(
            "F397 REPLACE colliding with an existing design rowid",
            "design_approvals rows are never replaced",
            "INSERT OR REPLACE INTO design_approvals (rowid, plan_id, node_id, revision,
               artifact_kind, artifact_ref, content_digest, gate_state, created_at_ms)
             VALUES (5, 'f397-plan', 'f397-other', 1, 'external_fig', 'figma://f397', 'd', 'pending', 1)",
        ),
        refused(
            "F397 rewriting a design rowid",
            "design_approvals rowid is immutable",
            "UPDATE design_approvals SET rowid = 99 WHERE node_id = 'f397-node'",
        ),
        refused(
            "F397 nonpositive design rowid",
            "design_approvals rowid -1 is reserved",
            "INSERT INTO design_approvals (rowid, plan_id, node_id, revision, artifact_kind,
               artifact_ref, content_digest, gate_state, created_at_ms)
             VALUES (-1, 'f397-plan', 'f397-neg', 1, 'external_fig', 'figma://f397', 'd', 'pending', 1)",
        ),
        // F255(3): a plain host[:port] authority.
        refused(
            "F255 a secret-looking port",
            "account_sources_base_url",
            &account_row("f255-1", "custom", "none", 0, "vault:f255", "https://host:sk-ant-raw/v1"),
        ),
        refused(
            "F255 port zero",
            "account_sources_base_url",
            &account_row("f255-2", "custom", "none", 0, "vault:f255", "https://host:0/v1"),
        ),
        refused(
            "F255 a leading-zero port",
            "account_sources_base_url",
            &account_row("f255-3", "custom", "none", 0, "vault:f255", "https://host:08080/v1"),
        ),
        refused(
            "F399 a bracketed host of only colons",
            "account_sources_base_url",
            &account_row("f399-1", "custom", "none", 0, "vault:f399", "https://[:::]"),
        ),
        refused(
            "F399 two compressed groups",
            "account_sources_base_url",
            &account_row("f399-2", "custom", "none", 0, "vault:f399", "https://[1::2::3]/v1"),
        ),
        refused(
            "F399 an IPv6 host with too few groups",
            "account_sources_base_url",
            &account_row("f399-3", "custom", "none", 0, "vault:f399", "https://[1:2]/v1"),
        ),
        refused(
            "F399 an IPv6 host with too many groups",
            "account_sources_base_url",
            &account_row(
                "f399-4",
                "custom",
                "none",
                0,
                "vault:f399",
                "https://[1:2:3:4:5:6:7::8]/v1",
            ),
        ),
        refused(
            "F399 a double-dot DNS host",
            "account_sources_base_url",
            &account_row("f399-5", "custom", "none", 0, "vault:f399", "https://example..test/v1"),
        ),
        refused(
            "F399 a leading-dot DNS host",
            "account_sources_base_url",
            &account_row("f399-6", "custom", "none", 0, "vault:f399", "https://.example.test/v1"),
        ),
        ok(
            "F406 a trailing-dot DNS host",
            &account_row("f399-ok-root", "custom", "none", 0, "vault:f399", "https://example.test./v1"),
        ),
        ok(
            "F406 a trailing-dot DNS host with an explicit port",
            &account_row(
                "f399-ok-root-port",
                "custom",
                "none",
                0,
                "vault:f399",
                "https://proxy.test.:443/v1",
            ),
        ),
        refused(
            "F406 a root-only DNS host",
            "account_sources_base_url",
            &account_row("f399-11", "custom", "none", 0, "vault:f399", "https://./v1"),
        ),
        refused(
            "F406 a root-only DNS host with a port",
            "account_sources_base_url",
            &account_row("f399-12", "custom", "none", 0, "vault:f399", "https://.:443/v1"),
        ),
        refused(
            "F406 a double trailing dot DNS host",
            "account_sources_base_url",
            &account_row("f399-13", "custom", "none", 0, "vault:f399", "https://example.test../v1"),
        ),
        refused(
            "F406 a leading and trailing dot DNS host",
            "account_sources_base_url",
            &account_row("f399-14", "custom", "none", 0, "vault:f399", "https://.example.test./v1"),
        ),
        refused(
            "F399 a DNS label starting with a hyphen",
            "account_sources_base_url",
            &account_row("f399-8", "custom", "none", 0, "vault:f399", "https://-bad.test/v1"),
        ),
        refused(
            "F399 a DNS label ending with a hyphen",
            "account_sources_base_url",
            &account_row("f399-9", "custom", "none", 0, "vault:f399", "https://bad-.test/v1"),
        ),
        refused(
            "F399 a DNS label over 63 characters",
            "account_sources_base_url",
            &account_row(
                "f399-10",
                "custom",
                "none",
                0,
                "vault:f399",
                &format!("https://{}.test/v1", "a".repeat(64)),
            ),
        ),
        ok(
            "F399 an IPv6 authority with a compressed group",
            &account_row(
                "f399-ok-1",
                "custom",
                "none",
                0,
                "vault:f399",
                "https://[::1:2:3:4:5:6:7]/v1",
            ),
        ),
        ok(
            "F399 a full eight-group IPv6 authority",
            &account_row(
                "f399-ok-2",
                "custom",
                "none",
                0,
                "vault:f399",
                "https://[1:2:3:4:5:6:7:8]/v1",
            ),
        ),
        refused(
            "F255 a non-hex bracketed host",
            "account_sources_base_url",
            &account_row("f255-4", "custom", "none", 0, "vault:f255", "https://[deadbeef]/v1"),
        ),
        refused(
            "F255 whitespace in the authority",
            "account_sources_base_url",
            &account_row("f255-5", "custom", "none", 0, "vault:f255", "https://a b.test/v1"),
        ),
        refused(
            "F255 a tab in the authority",
            "account_sources_base_url",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('f255-6', 'claude', 'org-1', 'custom', 0, 0, 'none',
                     'https://host' || char(9) || '.test/v1', 'vault:f255', 1, 1)",
        ),
        refused(
            "F255 a NUL in the authority",
            "account_sources_base_url",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('f255-7', 'claude', 'org-1', 'custom', 0, 0, 'none',
                     'https://host' || char(0) || '.test/v1', 'vault:f255', 1, 1)",
        ),
        ok(
            "F255 an IPv6 loopback authority",
            &account_row("f255-ok", "custom", "none", 0, "vault:f255", "https://[::1]:8443/v1"),
        ),
        // F171: append-only design, browser and rotation history.
        ok(
            "F171 a pending design",
            &design_row("f171-n", "external_fig", "figma://f171", "pending"),
        ),
        refused(
            "F171 pending design cannot be waived in place",
            "a pending design moves to approved or revise only; a waiver is a new revision",
            "UPDATE design_approvals SET gate_state = 'waived', approver = 'owner',
               decided_at_ms = 2, waiver_reason = 'skip' WHERE node_id = 'f171-n'",
        ),
        refused(
            "F171 deleting a design approval",
            "design_approvals rows are never deleted",
            "DELETE FROM design_approvals WHERE node_id = 'f171-n'",
        ),
        ok(
            "F171 a browser tab binding",
            &tab_row("f171-tab", "f171-tab", "akort_tab_group", "pending"),
        ),
        refused(
            "F171 deleting a browser tab binding",
            "browser_tab_policies rows are never deleted",
            "DELETE FROM browser_tab_policies WHERE binding_id = 'f171-tab'",
        ),
        ok(
            "F171 a pending rotation attempt",
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               reason, outcome, started_at_ms)
             VALUES ('f171-rot', 'agent', 'claude', 'a1', 'cooldown', 'pending', 1)",
        ),
        refused(
            "F171 a switched rotation attempt needs a target",
            "a switched rotation attempt names a non-empty target account",
            "UPDATE rotation_attempts SET outcome = 'switched', finished_at_ms = 2
             WHERE attempt_id = 'f171-rot'",
        ),
        refused(
            "F171 deleting a rotation attempt",
            "rotation_attempts rows are never deleted",
            "DELETE FROM rotation_attempts WHERE attempt_id = 'f171-rot'",
        ),
        // F172: text keys refuse BLOBs and empty strings.
        refused(
            "F172 empty thread_read_grants grant_id",
            "thread_read_grants keys are non-empty text",
            &grant_row("''", "agent", "f172-empty"),
        ),
        refused(
            "F172 BLOB thread_read_grants grant_id",
            "thread_read_grants keys are non-empty text",
            &grant_row("X'6731'", "agent", "f172-blob"),
        ),
        refused(
            "F172 empty account_sources account_id",
            "account_sources keys are non-empty text",
            &account_row("", "custom", "none", 0, "vault:pk", "https://f172.test"),
        ),
        refused(
            "F172 BLOB account_sources account_id",
            "account_sources keys are non-empty text",
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES (X'6731', 'claude', 'f172-blob-acct', 'custom', 0, 0, 'none',
                     'https://f172.test', 'vault:pk', 1, 1)",
        ),
        refused(
            "F172 empty model_approval_policies role",
            "model_approval_policies keys are non-empty text",
            "INSERT INTO model_approval_policies (role, model, require_owner_approval,
               min_remaining_quota_pct, policy_revision, updated_at_ms)
             VALUES ('', 'f172-model', 1, 20, 1, 1)",
        ),
        refused(
            "F172 BLOB model_approval_policies role",
            "model_approval_policies keys are non-empty text",
            "INSERT INTO model_approval_policies (role, model, require_owner_approval,
               min_remaining_quota_pct, policy_revision, updated_at_ms)
             VALUES (X'72', 'f172-model-b', 1, 20, 1, 1)",
        ),
        refused(
            "F172 empty model_approval_policies model",
            "model_approval_policies keys are non-empty text",
            "INSERT INTO model_approval_policies (role, model, require_owner_approval,
               min_remaining_quota_pct, policy_revision, updated_at_ms)
             VALUES ('f172-role', '', 1, 20, 1, 1)",
        ),
        refused(
            "F172 BLOB model_approval_policies model",
            "model_approval_policies keys are non-empty text",
            "INSERT INTO model_approval_policies (role, model, require_owner_approval,
               min_remaining_quota_pct, policy_revision, updated_at_ms)
             VALUES ('f172-role-b', X'6d', 1, 20, 1, 1)",
        ),
        refused(
            "F172 empty model_approval_bindings approval_id",
            "model_approval_bindings keys are non-empty text",
            "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
               reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms)
             VALUES ('', 'f172-b-role', 'f172/route', 'f172-model', 'high', 'f172-acct', 1, 1,
                     'pending', 1)",
        ),
        refused(
            "F172 BLOB model_approval_bindings approval_id",
            "model_approval_bindings keys are non-empty text",
            "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
               reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms)
             VALUES (X'62', 'f172-b-role-b', 'f172/route-b', 'f172-model', 'high', 'f172-acct', 1, 1,
                     'pending', 1)",
        ),
        refused(
            "F172 empty model_approval_grants grant_id",
            "model_approval_grants_text",
            "INSERT INTO model_approval_grants (grant_id, scope, mission_id, role, route_spec,
               selected_model, reasoning_effort, account_id, account_generation, policy_revision,
               granted_by, granted_at_ms)
             VALUES ('', 'role', NULL, 'f172-g-role', 'f172/grant', 'f172-model', 'high', 'f172-acct',
                     1, 1, 'owner', 1)",
        ),
        refused(
            "F172 BLOB model_approval_grants grant_id",
            "model_approval_grants_text",
            "INSERT INTO model_approval_grants (grant_id, scope, mission_id, role, route_spec,
               selected_model, reasoning_effort, account_id, account_generation, policy_revision,
               granted_by, granted_at_ms)
             VALUES (X'6731', 'role', NULL, 'f172-g-role-b', 'f172/grant', 'f172-model', 'high',
                     'f172-acct', 1, 1, 'owner', 1)",
        ),
        refused(
            "F172 empty update_activations update_id",
            "update_activations keys are non-empty text",
            "INSERT INTO update_activations (update_id, listed_at_ms) VALUES ('', 1)",
        ),
        refused(
            "F172 BLOB update_activations update_id",
            "update_activations keys are non-empty text",
            "INSERT INTO update_activations (update_id, listed_at_ms) VALUES (X'7532', 1)",
        ),
        ok(
            "F172 an activation for update_resume_list",
            "INSERT INTO update_activations (update_id, listed_at_ms) VALUES ('f172-act', 1)",
        ),
        refused(
            "F172 empty update_resume_list update_id",
            "update_resume_list keys are non-empty text",
            "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms)
             VALUES ('', 'f172-agent', 1)",
        ),
        refused(
            "F172 BLOB update_resume_list update_id",
            "update_resume_list keys are non-empty text",
            "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms)
             VALUES (X'75', 'f172-agent-b', 1)",
        ),
        refused(
            "F172 empty update_resume_list agent_id",
            "update_resume_list keys are non-empty text",
            "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms)
             VALUES ('f172-act', '', 1)",
        ),
        refused(
            "F172 BLOB update_resume_list agent_id",
            "update_resume_list keys are non-empty text",
            "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms)
             VALUES ('f172-act', X'61', 1)",
        ),
        refused(
            "F172 empty rotation_attempts attempt_id",
            "rotation_attempts keys are non-empty text",
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               reason, outcome, started_at_ms)
             VALUES ('', 'f172-agent', 'claude', 'a1', 'cooldown', 'pending', 1)",
        ),
        refused(
            "F172 BLOB rotation_attempts attempt_id",
            "rotation_attempts keys are non-empty text",
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               reason, outcome, started_at_ms)
             VALUES (X'7239', 'f172-agent', 'claude', 'a1', 'cooldown', 'pending', 1)",
        ),
        refused(
            "F172 empty import_sessions import_id",
            "import_sessions keys are non-empty text",
            &import_row("", "repo", "previewed"),
        ),
        refused(
            "F172 BLOB import_sessions import_id",
            "import_sessions keys are non-empty text",
            "INSERT INTO import_sessions (import_id, actor, source_kind, source_path, state,
               created_at_ms, updated_at_ms) VALUES (X'69', 'owner', 'repo', '/r', 'previewed', 1, 1)",
        ),
        refused(
            "F172 empty design_approvals plan_id",
            "design_approvals keys and approver are non-empty text",
            "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
             VALUES ('', 'f172-node', 1, 'external_fig', 'figma://f172', 'd', 'pending', 1)",
        ),
        refused(
            "F172 BLOB design_approvals plan_id",
            "design_approvals keys and approver are non-empty text",
            "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
             VALUES (X'70', 'f172-node-b', 1, 'external_fig', 'figma://f172', 'd', 'pending', 1)",
        ),
        refused(
            "F172 empty design_approvals node_id",
            "design_approvals keys and approver are non-empty text",
            "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
             VALUES ('f172-plan', '', 1, 'external_fig', 'figma://f172', 'd', 'pending', 1)",
        ),
        refused(
            "F172 BLOB design_approvals node_id",
            "design_approvals keys and approver are non-empty text",
            "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
             VALUES ('f172-plan', X'6e', 1, 'external_fig', 'figma://f172', 'd', 'pending', 1)",
        ),
        refused(
            "F172 empty browser_tab_policies binding_id",
            "browser_tab_policies keys are non-empty text",
            "INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id,
               frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
             VALUES ('', 'agent', 'm', 'prof', 'f172-tab', '0', 'doc', 'https://a.test',
                     'akort_tab_group', 'pending', 1)",
        ),
        refused(
            "F172 BLOB browser_tab_policies binding_id",
            "browser_tab_policies keys are non-empty text",
            "INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id,
               frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
             VALUES (X'6239', 'agent', 'm', 'prof', 'f172-tab-b', '0', 'doc', 'https://a.test',
                     'akort_tab_group', 'pending', 1)",
        ),
        refused(
            "F172 empty lane_completion_witnesses plan_id",
            "lane_completion_witnesses keys and test_ids are non-empty text",
            &witness_expr("''", "'f172-node'", 1, "'[]'"),
        ),
        refused(
            "F172 BLOB lane_completion_witnesses plan_id",
            "lane_completion_witnesses keys and test_ids are non-empty text",
            &witness_expr("X'70'", "'f172-node'", 1, "'[]'"),
        ),
        refused(
            "F172 empty lane_completion_witnesses node_id",
            "lane_completion_witnesses keys and test_ids are non-empty text",
            &witness_expr("'f172-plan'", "''", 1, "'[]'"),
        ),
        refused(
            "F172 BLOB lane_completion_witnesses node_id",
            "lane_completion_witnesses keys and test_ids are non-empty text",
            &witness_expr("'f172-plan'", "X'6e'", 1, "'[]'"),
        ),
        refused(
            "F172 BLOB lane_completion_witnesses test_ids",
            "lane_completion_witnesses keys and test_ids are non-empty text",
            &witness_expr("'f172-plan'", "'f172-node'", 1, "CAST('[\"t\"]' AS BLOB)"),
        ),
        refused(
            "F172 jsonb lane_completion_witnesses test_ids",
            "lane_completion_witnesses keys and test_ids are non-empty text",
            &witness_expr("'f172-plan'", "'f172-node-b'", 1, "jsonb('[\"t\"]')"),
        ),
    ];
    let utf8_128 = "é".repeat(128);
    let utf8_129 = "é".repeat(129);
    cases.push(ok(
        "F172 128 two-byte provider_account_id characters fit 256 bytes",
        &format!(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('f172-mb128', 'claude', '{utf8_128}', 'custom', 0, 0, 'none',
                     'https://f172.test', 'vault:pk', 1, 1)"
        ),
    ));
    cases.push(refused(
        "F172 129 two-byte provider_account_id characters exceed 256 bytes",
        "account_sources_provider_account_id",
        &format!(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('f172-mb129', 'claude', '{utf8_129}', 'custom', 0, 0, 'none',
                     'https://f172.test', 'vault:pk', 1, 1)"
        ),
    ));
    let waived_512 = "é".repeat(512);
    let waived_513 = "é".repeat(513);
    cases.push(ok(
        "F172 512 two-byte waiver_reason characters fit 1024 bytes",
        &format!(
            "INSERT INTO design_approvals (plan_id, node_id, revision, gate_state, approver,
               decided_at_ms, waiver_reason, created_at_ms)
             VALUES ('f172-mb', 'f172-w512', 1, 'waived', 'owner', 1, '{waived_512}', 1)"
        ),
    ));
    cases.push(refused(
        "F172 513 two-byte waiver_reason characters exceed 1024 bytes",
        "waiver_reason IS NULL OR length(CAST(waiver_reason AS BLOB)) BETWEEN 1 AND 1024",
        &format!(
            "INSERT INTO design_approvals (plan_id, node_id, revision, gate_state, approver,
               decided_at_ms, waiver_reason, created_at_ms)
             VALUES ('f172-mb', 'f172-w513', 1, 'waived', 'owner', 1, '{waived_513}', 1)"
        ),
    ));
    // F410: epochs and revisions are integers, never REAL or text.
    cases.push(refused(
        "F410 fractional account_sources generation",
        "account_sources generation must be an integer",
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, enabled, refresh_owner, base_url, secret_ref, generation, created_at_ms, updated_at_ms)
         VALUES ('f410-gen', 'claude', 'f410-gen', 'custom', 0, 0, 'none',
                 'https://f410.test', 'vault:f410', 1.5, 1, 1)",
    ));
    cases.push(refused(
        "F410 fractional model_approval_policies policy_revision",
        "model_approval_policies policy_revision must be an integer",
        "INSERT INTO model_approval_policies (role, model, require_owner_approval,
           min_remaining_quota_pct, policy_revision, updated_at_ms)
         VALUES ('f410-role', 'f410-model', 1, 20, 1.5, 1)",
    ));
    cases.push(refused(
        "F410 fractional model_approval_grants account_generation",
        "CHECK constraint failed: typeof(account_generation) = 'integer'",
        "INSERT INTO model_approval_grants (grant_id, scope, mission_id, role, route_spec,
           selected_model, reasoning_effort, account_id, account_generation, policy_revision,
           granted_by, granted_at_ms)
         VALUES ('f410-grant', 'role', NULL, 'f410-role', 'f410/grant', 'f410-model', 'high',
                 'f410-acct', 1.5, 1, 'owner', 1)",
    ));
    cases
}

fn assert_wave4_schema(conn: &Connection) {
    conn.pragma_update(None, "foreign_keys", "ON")
        .expect("foreign_keys as the daemon runs");
    for table in WAVE4_TABLES {
        assert!(has_object(conn, "table", table), "{table} exists");
    }
    for index in [
        "thread_read_grants_active_idx",
        "account_sources_one_refresh_owner_idx",
        "account_sources_pool_idx",
        "model_approval_bindings_live_idx",
        "model_approval_grants_active_mission_idx",
        "model_approval_grants_active_role_idx",
        "rotation_attempts_agent_idx",
        "browser_tab_policies_active_idx",
        "guardrail_events_mission_idx",
    ] {
        assert!(has_object(conn, "index", index), "{index} exists");
    }
    assert!(
        has_object(conn, "view", "account_sources_base_url_authority"),
        "account_sources_base_url_authority view exists"
    );
    let secret_like: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('account_sources')
             WHERE name <> 'secret_ref'
               AND (name LIKE '%secret%' OR name LIKE '%key%' OR name LIKE '%token%' OR name LIKE '%password%')",
            [],
            |row| row.get(0),
        )
        .expect("pragma");
    assert_eq!(secret_like, 0, "account_sources holds a secret_ref only");
    assert!(has_column(conn, "account_sources", "secret_ref"));
    let failures: Vec<String> = wave4_cases()
        .into_iter()
        .chain(wave4_0013_cases())
        .filter_map(|(name, expected, sql)| {
            conn.execute_batch("SAVEPOINT wave4_case")
                .expect("savepoint");
            let outcome = match conn.execute_batch(&sql) {
                Ok(()) => None,
                Err(rusqlite::Error::SqliteFailure(e, Some(message)))
                    if e.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    Some(message)
                }
                Err(other) => {
                    panic!("{name}: failed for a reason other than a constraint: {other}")
                }
            };
            let undo = if outcome.is_some() || sql.starts_with("DROP TRIGGER") {
                "ROLLBACK TO wave4_case; RELEASE wave4_case"
            } else {
                "RELEASE wave4_case"
            };
            conn.execute_batch(undo).expect("end case");
            match (expected, outcome) {
                (None, None) => None,
                (Some(reason), Some(message)) if message.contains(reason) => None,
                (expected, outcome) => {
                    Some(format!("{name}: expected {expected:?}, got {outcome:?}"))
                }
            }
        })
        .collect();
    assert!(
        failures.is_empty(),
        "wave4 constraints:\n{}",
        failures.join("\n")
    );
}

fn assert_constraint_violation(conn: &Connection, case: &str, sql: &str) {
    match conn.execute_batch(sql) {
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::ConstraintViolation => {}
        other => panic!("{case}: expected a constraint violation, got {other:?}"),
    }
}

#[tokio::test]
async fn upgrade_0014_to_0015_adds_remediation_tables_and_account_label() {
    let dir = TestDir::new("migration-0015-remediation");
    {
        let mut conn = db(&dir);
        migrate_through(&mut conn, 14).expect("migrate through 14");
        conn.execute_batch(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, generation, created_at_ms,
               updated_at_ms)
             VALUES ('acct-0015', 'claude', 'org-0015', 'custom', 1, 1, 'none',
                     'https://gw.test/v1', 'vault:old', 2, 1, 1)",
        )
        .expect("0014-era account source");
        assert!(!has_column(&conn, "account_sources", "label"));
        assert!(!has_object(&conn, "table", "push_tokens"));
    }

    let shipped_0015 = digest_hex(&[MIGRATION_SQLS[14].1.as_bytes()]);
    for pass in ["upgrade", "reopen"] {
        shutdown(open_plain(&dir, ENV, clock()));
        let conn = db(&dir);
        conn.pragma_update(None, "foreign_keys", "ON")
            .expect("foreign_keys");
        let newest: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("newest version");
        assert_eq!(newest, LATEST_SCHEMA_VERSION, "{pass}: newest version");
        assert_eq!(newest, 19, "{pass}: schema is at 19");
        let after = all_rows(&conn, CHECKSUMS);
        assert_eq!(after.len(), 19, "{pass}: 1..=19 are applied once");
        assert_eq!(
            after[14],
            vec![15.into(), shipped_0015.clone().into()],
            "{pass}: 0015 records the shipped sql"
        );

        for table in [
            "push_tokens",
            "pr_changes",
            "pr_hunks",
            "transcript_attachments",
        ] {
            assert!(has_object(&conn, "table", table), "{pass}: {table} exists");
        }
        for index in [
            "push_tokens_owner_idx",
            "pr_changes_pr_path_idx",
            "pr_hunks_file_ordinal_idx",
            "pr_hunks_pr_idx",
            "transcript_attachments_artifact_idx",
        ] {
            assert!(has_object(&conn, "index", index), "{pass}: {index} exists");
        }

        assert_eq!(
            all_rows(&conn, "SELECT account_id, label FROM account_sources"),
            vec![vec!["acct-0015".to_owned().into(), "".to_owned().into()]],
            "{pass}: the legacy account keeps its row with an empty label"
        );
    }

    let conn = db(&dir);
    conn.pragma_update(None, "foreign_keys", "ON")
        .expect("foreign_keys");

    conn.execute_batch(
        "UPDATE account_sources SET label = 'Work account' WHERE account_id = 'acct-0015'",
    )
    .expect("label update passes the existing triggers");
    assert_eq!(
        all_rows(
            &conn,
            "SELECT label, generation, secret_ref FROM account_sources"
        ),
        vec![vec![
            "Work account".to_owned().into(),
            2.into(),
            "vault:old".to_owned().into()
        ]],
        "a label change does not touch the binding"
    );

    conn.execute_batch(
        "INSERT INTO push_tokens (device_id, platform, token_ciphertext_or_opaque, updated_at, owner_principal)
         VALUES ('dev-1', 'ios', 'opaque-token', 1, 'principal-1');
         INSERT INTO pr_changes (file_id, pr_id, path, old_path, change_kind, additions, deletions,
           hunk_count, updated_at_ms)
         VALUES ('file-1', 'pr-1', 'src/b.rs', 'src/a.rs', 'renamed', 3, 1, 1, 1);
         INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start,
           new_lines, updated_at_ms)
         VALUES ('hunk-1', 'file-1', 'pr-1', 0, 1, 2, 1, 4, 1);
         INSERT INTO transcript_attachments (item_id, ordinal, artifact_id, media_type, size_bytes,
           sha256, created_at_ms)
         VALUES ('item-1', 0, 'artifact-1', 'image/png', 10,
                 '0000000000000000000000000000000000000000000000000000000000000000', 1);",
    )
    .expect("valid rows");
    assert_eq!(
        all_rows(
            &conn,
            "SELECT endpoint, topic FROM push_tokens WHERE device_id = 'dev-1'"
        ),
        vec![vec!["".to_owned().into(), "".to_owned().into()]],
        "push token defaults"
    );
    assert_eq!(
        all_rows(
            &conn,
            "SELECT revision, body_ref_kind, body_ref_id FROM pr_hunks WHERE hunk_id = 'hunk-1'"
        ),
        vec![vec![1.into(), "".to_owned().into(), "".to_owned().into()]],
        "hunk defaults"
    );

    for (case, sql) in [
        (
            "push platform",
            "INSERT INTO push_tokens (device_id, platform, token_ciphertext_or_opaque, updated_at, owner_principal) VALUES ('dev-2', 'web', 't', 1, 'p')",
        ),
        (
            "push empty token",
            "INSERT INTO push_tokens (device_id, platform, token_ciphertext_or_opaque, updated_at, owner_principal) VALUES ('dev-3', 'ios', '', 1, 'p')",
        ),
        (
            "push duplicate device",
            "INSERT INTO push_tokens (device_id, platform, token_ciphertext_or_opaque, updated_at, owner_principal) VALUES ('dev-1', 'ios', 't', 1, 'p')",
        ),
        (
            "pr change kind",
            "INSERT INTO pr_changes (file_id, pr_id, path, change_kind, updated_at_ms) VALUES ('file-2', 'pr-1', 'x', 'copied', 1)",
        ),
        (
            "pr change revision",
            "INSERT INTO pr_changes (file_id, pr_id, path, change_kind, revision, updated_at_ms) VALUES ('file-3', 'pr-1', 'x', 'added', 0, 1)",
        ),
        (
            "orphan hunk file",
            "INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines, updated_at_ms) VALUES ('hunk-2', 'file-missing', 'pr-1', 0, 1, 1, 1, 1, 1)",
        ),
        (
            "hunk pr_id drifts from its file's pr_id",
            "INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines, updated_at_ms) VALUES ('hunk-drift', 'file-1', 'pr-2', 5, 1, 1, 1, 1, 1)",
        ),
        (
            "hunk body ref kind without id",
            "INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines, body_ref_kind, body_ref_id, updated_at_ms) VALUES ('hunk-kind', 'file-1', 'pr-1', 6, 1, 1, 1, 1, 'blob', '', 1)",
        ),
        (
            "hunk body ref id without kind",
            "INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines, body_ref_kind, body_ref_id, updated_at_ms) VALUES ('hunk-id', 'file-1', 'pr-1', 7, 1, 1, 1, 1, '', 'ref-1', 1)",
        ),
        (
            "attachment sha256 uppercase",
            "INSERT INTO transcript_attachments (item_id, ordinal, artifact_id, media_type, size_bytes, sha256, created_at_ms) VALUES ('item-upper', 0, 'a', 'text/plain', 1, 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA', 1)",
        ),
        (
            "attachment sha256 non-hex",
            "INSERT INTO transcript_attachments (item_id, ordinal, artifact_id, media_type, size_bytes, sha256, created_at_ms) VALUES ('item-nonhex', 0, 'a', 'text/plain', 1, 'gggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggg', 1)",
        ),
        (
            "account label over 256 bytes",
            "UPDATE account_sources SET label = printf('%0257d', 0) WHERE account_id = 'acct-0015'",
        ),
        (
            "duplicate hunk ordinal",
            "INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines, updated_at_ms) VALUES ('hunk-3', 'file-1', 'pr-1', 0, 1, 1, 1, 1, 1)",
        ),
        (
            "attachment sha256 length",
            "INSERT INTO transcript_attachments (item_id, ordinal, artifact_id, media_type, size_bytes, sha256, created_at_ms) VALUES ('item-2', 0, 'a', 'text/plain', 1, 'abc', 1)",
        ),
        (
            "attachment duplicate ordinal",
            "INSERT INTO transcript_attachments (item_id, ordinal, artifact_id, media_type, size_bytes, sha256, created_at_ms) VALUES ('item-1', 0, 'a', 'text/plain', 1, '0000000000000000000000000000000000000000000000000000000000000000', 1)",
        ),
    ] {
        assert_constraint_violation(&conn, case, sql);
    }

    conn.execute_batch("DELETE FROM pr_changes WHERE file_id = 'file-1'")
        .expect("delete file");
    assert_eq!(
        all_rows(&conn, "SELECT COUNT(*) FROM pr_hunks"),
        vec![vec![0.into()]],
        "hunks cascade with their file"
    );
    drop(conn);

    shutdown(open_plain(&dir, ENV, clock()));
    let conn = db(&dir);
    assert_eq!(
        all_rows(&conn, "SELECT label FROM account_sources"),
        vec![vec!["Work account".to_owned().into()]],
        "reopening preserves the label"
    );
    assert_eq!(
        all_rows(&conn, "SELECT device_id FROM push_tokens"),
        vec![vec!["dev-1".to_owned().into()]],
        "reopening preserves the push token"
    );
    assert_eq!(
        all_rows(&conn, "SELECT COUNT(*) FROM schema_migrations"),
        vec![vec![LATEST_SCHEMA_VERSION.into()]],
        "reopening does not reapply 0015..=0019"
    );
}

#[tokio::test]
async fn upgrade_0015_to_0016_adds_scheduled_tasks_table() {
    let dir = TestDir::new("migration-0016-scheduled-tasks");
    {
        let mut conn = db(&dir);
        migrate_through(&mut conn, 15).expect("migrate through 15");
        assert!(!has_object(&conn, "table", "scheduled_tasks"));
    }

    let shipped_0016 = digest_hex(&[MIGRATION_SQLS[15].1.as_bytes()]);
    let shipped_0017 = digest_hex(&[MIGRATION_SQLS[16].1.as_bytes()]);
    for pass in ["upgrade", "reopen"] {
        shutdown(open_plain(&dir, ENV, clock()));
        let conn = db(&dir);
        conn.pragma_update(None, "foreign_keys", "ON")
            .expect("foreign_keys");
        let newest: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("newest version");
        assert_eq!(newest, LATEST_SCHEMA_VERSION, "{pass}: newest version");
        assert_eq!(newest, 19, "{pass}: schema is at 19");
        let after = all_rows(&conn, CHECKSUMS);
        assert_eq!(after.len(), 19, "{pass}: 1..=19 are applied once");
        assert_eq!(
            after[15],
            vec![16.into(), shipped_0016.clone().into()],
            "{pass}: 0016 records the shipped sql"
        );
        assert_eq!(
            after[16],
            vec![17.into(), shipped_0017.clone().into()],
            "{pass}: 0017 records the shipped sql"
        );
        assert!(
            has_object(&conn, "table", "scheduled_tasks"),
            "{pass}: scheduled_tasks table exists"
        );
        for index in ["idx_scheduled_tasks_due", "idx_scheduled_tasks_project"] {
            assert!(has_object(&conn, "index", index), "{pass}: {index} exists");
        }
    }

    let conn = db(&dir);
    conn.execute_batch(
        "INSERT INTO scheduled_tasks (
            id, project_id, bound_mission_id, title, enabled, next_run_at_ms,
            run_count, last_run_at_ms, last_run_status, updated_at_ms,
            created_at_ms, client_request_id, body
         ) VALUES (
            'sched-000001', 'proj-1', NULL, 'Daily standup', 1, 1780000000000,
            0, NULL, 0, 1779999000000, 1779999000000, 'req-1', X'0A01'
         );",
    )
    .expect("valid scheduled task row");

    for (case, sql) in [
        (
            "empty id",
            "INSERT INTO scheduled_tasks (id, project_id, title, enabled, run_count, updated_at_ms, created_at_ms, client_request_id, body) VALUES ('', 'proj-1', 'T', 1, 0, 1, 1, 'r', X'01')",
        ),
        (
            "empty title",
            "INSERT INTO scheduled_tasks (id, project_id, title, enabled, run_count, updated_at_ms, created_at_ms, client_request_id, body) VALUES ('s-2', 'proj-1', '', 1, 0, 1, 1, 'r', X'01')",
        ),
        (
            "invalid enabled",
            "INSERT INTO scheduled_tasks (id, project_id, title, enabled, run_count, updated_at_ms, created_at_ms, client_request_id, body) VALUES ('s-3', 'proj-1', 'T', 2, 0, 1, 1, 'r', X'01')",
        ),
        (
            "negative run_count",
            "INSERT INTO scheduled_tasks (id, project_id, title, enabled, run_count, updated_at_ms, created_at_ms, client_request_id, body) VALUES ('s-4', 'proj-1', 'T', 1, -1, 1, 1, 'r', X'01')",
        ),
        (
            "invalid last_run_status",
            "INSERT INTO scheduled_tasks (id, project_id, title, enabled, run_count, last_run_status, updated_at_ms, created_at_ms, client_request_id, body) VALUES ('s-5', 'proj-1', 'T', 1, 0, 9, 1, 1, 'r', X'01')",
        ),
        (
            "empty body blob",
            "INSERT INTO scheduled_tasks (id, project_id, title, enabled, run_count, updated_at_ms, created_at_ms, client_request_id, body) VALUES ('s-6', 'proj-1', 'T', 1, 0, 1, 1, 'r', X'')",
        ),
    ] {
        assert_constraint_violation(&conn, case, sql);
    }
    drop(conn);

    shutdown(open_plain(&dir, ENV, clock()));
    let conn = db(&dir);
    assert_eq!(
        all_rows(&conn, "SELECT id, title FROM scheduled_tasks"),
        vec![vec![
            "sched-000001".to_owned().into(),
            "Daily standup".to_owned().into(),
        ]],
        "reopening preserves scheduled_tasks rows"
    );
}

#[tokio::test]
async fn upgrade_0016_to_0017_adds_project_settings_and_multirepo_tables() {
    let dir = TestDir::new("migration-0017-project-settings");
    {
        let mut conn = db(&dir);
        migrate_through(&mut conn, 16).expect("migrate through 16");
        assert!(has_object(&conn, "table", "scheduled_tasks"));
        assert!(!has_object(&conn, "table", "project_settings"));
        assert!(!has_object(&conn, "table", "project_tracked_folders"));
    }

    let shipped_0017 = digest_hex(&[MIGRATION_SQLS[16].1.as_bytes()]);
    for pass in ["upgrade", "reopen"] {
        shutdown(open_plain(&dir, ENV, clock()));
        let conn = db(&dir);
        let newest: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("newest version");
        assert_eq!(newest, LATEST_SCHEMA_VERSION, "{pass}: newest version");
        assert_eq!(newest, 19, "{pass}: schema is at 19");
        let after = all_rows(&conn, CHECKSUMS);
        assert_eq!(after.len(), 19, "{pass}: 1..=19 are applied once");
        assert_eq!(
            after[16],
            vec![17.into(), shipped_0017.clone().into()],
            "{pass}: 0017 records the shipped sql"
        );
        for table in [
            "scheduled_tasks",
            "project_settings",
            "project_tracked_folders",
        ] {
            assert!(has_object(&conn, "table", table), "{pass}: {table} exists");
        }
        assert!(
            has_object(
                &conn,
                "index",
                "project_tracked_folders_project_ordinal_idx"
            ),
            "{pass}: index exists"
        );
    }

    let conn = db(&dir);
    conn.execute_batch(
        "INSERT INTO project_settings (project_id, icon_kind, icon_value, icon_color, favicon_path, archived, updated_at)
         VALUES ('proj-1', 'lucide', 'rocket', 'indigo', 'favicon.svg', 0, '2026-01-01T00:00:00Z');
         INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name)
         VALUES ('proj-1', 0, '/repos/frontend', 'frontend'),
                ('proj-1', 127, '/repos/backend', 'Backend');",
    )
    .expect("valid 0017 rows");

    for (case, sql) in [
        (
            "invalid icon_color",
            "INSERT INTO project_settings (project_id, icon_kind, icon_value, icon_color, updated_at) VALUES ('p-color', 'lucide', 'rocket', 'neon', 'now')",
        ),
        (
            "invalid icon_kind",
            "INSERT INTO project_settings (project_id, icon_kind, icon_value, icon_color, updated_at) VALUES ('p-kind', 'svg', 'rocket', 'blue', 'now')",
        ),
        (
            "partial icon columns",
            "INSERT INTO project_settings (project_id, icon_kind, icon_value, icon_color, updated_at) VALUES ('p-partial', 'lucide', 'rocket', NULL, 'now')",
        ),
        (
            "archived not in (0, 1)",
            "INSERT INTO project_settings (project_id, archived, updated_at) VALUES ('p-arch', 2, 'now')",
        ),
        (
            "favicon_path with NUL",
            "INSERT INTO project_settings (project_id, favicon_path, updated_at) VALUES ('p-nul', 'a' || char(0) || 'b.svg', 'now')",
        ),
        (
            "ordinal >= 128",
            "INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name) VALUES ('proj-2', 128, '/repos/too-many', 'too-many')",
        ),
        (
            "negative ordinal",
            "INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name) VALUES ('proj-2', -1, '/repos/neg', 'neg')",
        ),
        (
            "duplicate (project_id, folder_path)",
            "INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name) VALUES ('proj-1', 1, '/repos/frontend', 'dup')",
        ),
        (
            "folder_path with NUL",
            "INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name) VALUES ('proj-2', 0, '/repos/' || char(0) || 'x', 'x')",
        ),
    ] {
        assert_constraint_violation(&conn, case, sql);
    }
    drop(conn);

    shutdown(open_plain(&dir, ENV, clock()));
    let conn = db(&dir);
    assert_eq!(
        all_rows(
            &conn,
            "SELECT project_id, icon_kind, icon_color FROM project_settings"
        ),
        vec![vec![
            "proj-1".to_owned().into(),
            "lucide".to_owned().into(),
            "indigo".to_owned().into(),
        ]],
        "reopening preserves project_settings"
    );
    assert_eq!(
        all_rows(&conn, "SELECT COUNT(*) FROM schema_migrations"),
        vec![vec![LATEST_SCHEMA_VERSION.into()]],
        "reopening does not reapply 0017..=0019"
    );
}

#[tokio::test]
async fn upgrade_0018_to_0019_adds_pipelining_tables() {
    const TABLES: [&str; 5] = [
        "plan_edge_policies",
        "node_pipelining",
        "node_upstreams",
        "node_reconcile_baselines",
        "node_reconcile_moves",
    ];
    const EXISTING: [&str; 3] = [
        "SELECT * FROM commit_dag_outcomes",
        "SELECT * FROM project_settings",
        "SELECT * FROM project_tracked_folders",
    ];
    let dir = TestDir::new("migration-0019-pipelining");
    let (before, checksums) = {
        let mut conn = db(&dir);
        migrate_through(&mut conn, 18).expect("migrate through 18");
        for table in TABLES {
            assert!(!has_object(&conn, "table", table), "{table} is new in 0019");
        }
        conn.execute_batch(
            "INSERT INTO commit_dag_outcomes (actor, environment_id, client_request_id, device_id, outcome_json)
             VALUES ('agent-1', 'env-1', 'req-0018', 'dev-1', '{\"nodes\":[]}');
             INSERT INTO project_settings (project_id, icon_kind, icon_value, icon_color, archived, updated_at)
             VALUES ('proj-0018', 'lucide', 'rocket', 'indigo', 0, '2026-01-01T00:00:00Z');
             INSERT INTO project_tracked_folders (project_id, ordinal, folder_path, folder_name)
             VALUES ('proj-0018', 0, '/repos/frontend', 'frontend');",
        )
        .expect("0018-era rows");
        let before = EXISTING.map(|sql| all_rows(&conn, sql));
        assert!(before.iter().all(|rows| rows.len() == 1));
        (before, all_rows(&conn, CHECKSUMS))
    };

    let shipped_0019 = digest_hex(&[MIGRATION_SQLS[18].1.as_bytes()]);
    for pass in ["upgrade", "reopen"] {
        shutdown(open_plain(&dir, ENV, clock()));
        let conn = db(&dir);
        let after = all_rows(&conn, CHECKSUMS);
        assert_eq!(after.len(), 19, "{pass}: 1..=19 are applied once");
        assert_eq!(
            &after[..18],
            checksums.as_slice(),
            "{pass}: 1..=18 keep their checksums"
        );
        assert_eq!(
            after[18],
            vec![19.into(), shipped_0019.clone().into()],
            "{pass}: 0019 records the shipped sql"
        );
        for table in TABLES {
            assert!(has_object(&conn, "table", table), "{pass}: {table} exists");
        }
        assert_eq!(
            all_rows(
                &conn,
                "SELECT m.tbl_name, i.name FROM sqlite_master m, pragma_index_info(m.name) i
                 WHERE m.type = 'index' AND m.name = 'node_upstreams_prerequisite_idx'"
            ),
            vec![vec![
                "node_upstreams".to_owned().into(),
                "prerequisite_id".to_owned().into(),
            ]],
            "{pass}: the prerequisite index exists"
        );
        assert_eq!(
            EXISTING.map(|sql| all_rows(&conn, sql)),
            before,
            "{pass}: 0018-era rows survive"
        );
    }

    let conn = db(&dir);
    conn.execute_batch(&format!(
        "INSERT INTO plan_edge_policies (edge_id, unlock_on) VALUES ('edge-1', 'code_ready');
         INSERT INTO node_pipelining (node_id, code_ready, code_ready_sha, code_ready_branch, final_sha)
         VALUES ('n-1', 1, '{SHA_A}', 'lane/n-1', NULL);"
    ))
    .expect("valid policy and mark");
    assert_pipelining_checks(&conn);
    let written = [
        "SELECT * FROM plan_edge_policies",
        "SELECT * FROM node_pipelining",
    ];
    let kept = written.map(|sql| all_rows(&conn, sql));
    assert!(kept.iter().all(|rows| rows.len() == 1));
    drop(conn);

    shutdown(open_plain(&dir, ENV, clock()));
    assert_eq!(
        written.map(|sql| all_rows(&db(&dir), sql)),
        kept,
        "reopening preserves 0019 rows"
    );
}

/// Each case breaks one CHECK of an otherwise valid row; SQLite must name that CHECK.
fn assert_pipelining_checks(conn: &Connection) {
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    conn.execute_batch(&format!(
        "BEGIN;
         INSERT INTO node_upstreams (dependent_id, prerequisite_id, disposition)
         VALUES ('n-after', 'p', 'after_done');
         INSERT INTO node_upstreams (dependent_id, prerequisite_id, disposition, base_sha,
           consumed_contracts, final_sha, proven_upstream_sha, proven_tip, state, reconciled_sha, needs_json)
         VALUES
           ('n-none', 'p', 'speculative', '{SHA_A}', '[]', NULL, NULL, NULL, 'none', NULL, NULL),
           ('n-clean', 'p', 'speculative', '{SHA_A}', '[]', '{SHA_A}', '{SHA_A}', '{SHA_B}', 'clean', NULL, NULL),
           ('n-needs', 'p', 'speculative', '{SHA_A}', '[]', '{SHA_B}', NULL, NULL, 'needs_reconcile', NULL, '{{}}'),
           ('n-reconciled', 'p', 'speculative', '{SHA_A}', '[]', '{SHA_B}', NULL, NULL, 'reconciled', '{SHA_B}', NULL);
         INSERT INTO node_reconcile_baselines (node_id, baseline_sha, conflicts_json)
         VALUES ('n-1', '{SHA_A}', '[]');
         INSERT INTO node_reconcile_moves (node_id, repo_root, worktree_path, branch, old_tip, new_tip, plan_json)
         VALUES ('n-1', '/repo', '/repo/wt', 'lane/n-1', '{SHA_A}', '{SHA_B}', '{{}}');"
    ))
    .expect("valid 0019 rows");

    for (check, sql) in [
        (
            "edge_id != ''",
            "UPDATE plan_edge_policies SET edge_id = ''",
        ),
        (
            "unlock_on IN ('verified', 'code_ready')",
            "UPDATE plan_edge_policies SET unlock_on = 'merged'",
        ),
        ("node_id != ''", "UPDATE node_pipelining SET node_id = ''"),
        (
            "code_ready IN (0, 1)",
            "UPDATE node_pipelining SET code_ready = 2",
        ),
        (
            "length(code_ready_sha) IN (40, 64)",
            "UPDATE node_pipelining SET code_ready_sha = 'abc'",
        ),
        (
            "code_ready_branch != ''",
            "UPDATE node_pipelining SET code_ready_branch = ''",
        ),
        (
            "length(final_sha) IN (40, 64)",
            "UPDATE node_pipelining SET final_sha = 'abc'",
        ),
        (
            "dependent_id != ''",
            "UPDATE node_upstreams SET dependent_id = '' WHERE dependent_id = 'n-none'",
        ),
        (
            "prerequisite_id != ''",
            "UPDATE node_upstreams SET prerequisite_id = '' WHERE dependent_id = 'n-none'",
        ),
        (
            "disposition IN ('after_done', 'speculative')",
            "UPDATE node_upstreams SET disposition = 'later' WHERE dependent_id = 'n-after'",
        ),
        (
            "length(base_sha) IN (40, 64)",
            "UPDATE node_upstreams SET base_sha = 'abc' WHERE dependent_id = 'n-none'",
        ),
        (
            "length(final_sha) IN (40, 64)",
            "UPDATE node_upstreams SET final_sha = 'abc' WHERE dependent_id = 'n-none'",
        ),
        (
            "state IN ('none', 'clean', 'needs_reconcile', 'reconciled')",
            "UPDATE node_upstreams SET state = 'stale' WHERE dependent_id = 'n-none'",
        ),
        (
            "(base_sha IS NOT NULL)",
            &format!(
                "UPDATE node_upstreams SET base_sha = '{SHA_A}' WHERE dependent_id = 'n-after'"
            ),
        ),
        (
            "(base_sha IS NOT NULL)",
            "UPDATE node_upstreams SET base_sha = NULL WHERE dependent_id = 'n-none'",
        ),
        (
            "(consumed_contracts IS NOT NULL)",
            "UPDATE node_upstreams SET consumed_contracts = '[]' WHERE dependent_id = 'n-after'",
        ),
        (
            "(consumed_contracts IS NOT NULL)",
            "UPDATE node_upstreams SET consumed_contracts = NULL WHERE dependent_id = 'n-none'",
        ),
        (
            "(state IS NOT NULL)",
            "UPDATE node_upstreams SET state = 'none' WHERE dependent_id = 'n-after'",
        ),
        (
            "(state IS NOT NULL)",
            "UPDATE node_upstreams SET state = NULL WHERE dependent_id = 'n-none'",
        ),
        (
            "final_sha IS NULL AND proven_tip IS NULL AND bump_json IS NULL",
            &format!(
                "UPDATE node_upstreams SET final_sha = '{SHA_A}' WHERE dependent_id = 'n-after'"
            ),
        ),
        (
            "final_sha IS NULL AND proven_tip IS NULL AND bump_json IS NULL",
            &format!(
                "UPDATE node_upstreams SET proven_upstream_sha = '{SHA_A}', proven_tip = '{SHA_B}' WHERE dependent_id = 'n-after'"
            ),
        ),
        (
            "final_sha IS NULL AND proven_tip IS NULL AND bump_json IS NULL",
            "UPDATE node_upstreams SET bump_json = '{}' WHERE dependent_id = 'n-after'",
        ),
        (
            "(proven_upstream_sha IS NULL) = (proven_tip IS NULL)",
            "UPDATE node_upstreams SET proven_tip = NULL WHERE dependent_id = 'n-clean'",
        ),
        (
            "(proven_upstream_sha IS NULL) = (proven_tip IS NULL)",
            "UPDATE node_upstreams SET proven_upstream_sha = NULL WHERE dependent_id = 'n-clean'",
        ),
        (
            "(state IS 'reconciled') = (reconciled_sha IS NOT NULL)",
            "UPDATE node_upstreams SET reconciled_sha = NULL WHERE dependent_id = 'n-reconciled'",
        ),
        (
            "(state IS 'reconciled') = (reconciled_sha IS NOT NULL)",
            &format!(
                "UPDATE node_upstreams SET reconciled_sha = '{SHA_A}' WHERE dependent_id = 'n-none'"
            ),
        ),
        (
            "(state IS 'needs_reconcile') = (needs_json IS NOT NULL)",
            "UPDATE node_upstreams SET needs_json = NULL WHERE dependent_id = 'n-needs'",
        ),
        (
            "(state IS 'needs_reconcile') = (needs_json IS NOT NULL)",
            "UPDATE node_upstreams SET needs_json = '{}' WHERE dependent_id = 'n-none'",
        ),
        (
            "state IS NOT 'clean' OR final_sha IS base_sha",
            &format!(
                "UPDATE node_upstreams SET final_sha = '{SHA_B}' WHERE dependent_id = 'n-clean'"
            ),
        ),
        (
            "state IS NOT 'clean' OR final_sha IS base_sha",
            "UPDATE node_upstreams SET final_sha = NULL WHERE dependent_id = 'n-clean'",
        ),
        (
            "state IS NOT 'reconciled' OR final_sha IS NOT NULL",
            "UPDATE node_upstreams SET final_sha = NULL WHERE dependent_id = 'n-reconciled'",
        ),
        (
            "node_id != ''",
            "UPDATE node_reconcile_baselines SET node_id = ''",
        ),
        (
            "length(baseline_sha) IN (40, 64)",
            "UPDATE node_reconcile_baselines SET baseline_sha = 'abc'",
        ),
        (
            "node_id != ''",
            "UPDATE node_reconcile_moves SET node_id = ''",
        ),
        (
            "repo_root != ''",
            "UPDATE node_reconcile_moves SET repo_root = ''",
        ),
        (
            "worktree_path != ''",
            "UPDATE node_reconcile_moves SET worktree_path = ''",
        ),
        (
            "branch != ''",
            "UPDATE node_reconcile_moves SET branch = ''",
        ),
        (
            "length(old_tip) IN (40, 64)",
            "UPDATE node_reconcile_moves SET old_tip = 'abc'",
        ),
        (
            "length(new_tip) IN (40, 64)",
            "UPDATE node_reconcile_moves SET new_tip = 'abc'",
        ),
        (
            "old_tip != new_tip",
            "UPDATE node_reconcile_moves SET new_tip = old_tip",
        ),
    ] {
        assert_constraint_violation(conn, check, sql);
        let error = conn.execute_batch(sql).expect_err(check).to_string();
        assert!(
            error.contains(check),
            "{sql}: expected {check}, got {error}"
        );
    }
    conn.execute_batch("ROLLBACK").expect("drop the case rows");
}

#[tokio::test]
async fn project_settings_sqlite_failure_rolls_back_entities_and_tables() {
    let dir = TestDir::new("migration-0016-tx-rollback");
    let work = TestDir::new("migration-0016-tx-work");
    let base =
        akort_daemon::import::strip_windows_verbatim(&std::fs::canonicalize(work.path()).unwrap());
    let (repo_a, repo_b) = (base.join("repo-a"), base.join("repo-b"));
    std::fs::create_dir(&repo_a).unwrap();
    std::fs::create_dir(&repo_b).unwrap();
    let repo_a_str = repo_a.to_string_lossy().into_owned();
    let repo_b_str = repo_b.to_string_lossy().into_owned();

    let daemon = open_plain(&dir, ENV, clock());
    let target = |pid: &str| v1::Target {
        environment_id: ENV.into(),
        project_id: Some(pid.into()),
        ..Default::default()
    };
    let created = daemon
        .submit(
            &Actor::owner(),
            v1::UpsertProjectRequest {
                meta: meta(target("proj-rb-1"), 0),
                name: "Before".into(),
                workspace_ref: None,
                settings: Some(v1::ProjectSettings {
                    tracked_folders: vec![v1::TrackedFolder {
                        path: repo_a_str.clone(),
                        name: "A".into(),
                    }],
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("initial upsert");
    assert_accepted(&created);

    daemon
        .host(|tx| {
            tx.sql()
                .execute_batch(
                    "CREATE TRIGGER fail_project_tracked_folders BEFORE INSERT ON project_tracked_folders
                     BEGIN SELECT RAISE(ABORT, 'injected tracked folder failure'); END;",
                )
                .unwrap();
            Ok(())
        })
        .await
        .expect("host trigger")
        .expect("ok");

    let failed_insert = daemon
        .submit(
            &Actor::owner(),
            v1::UpsertProjectRequest {
                meta: meta(target("proj-rb-new"), 0),
                name: "Should Roll Back".into(),
                workspace_ref: None,
                settings: Some(v1::ProjectSettings {
                    tracked_folders: vec![v1::TrackedFolder {
                        path: repo_b_str.clone(),
                        name: "B".into(),
                    }],
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("rejected insert");
    assert_rejected(&failed_insert, v1::IssueCode::Unsupported);
    assert!(daemon.read(|s| s.get::<v1::Project>("proj-rb-new").is_none()));
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM entities WHERE kind = 'projects' AND id = 'proj-rb-new'"
        ),
        0
    );
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM project_settings WHERE project_id = 'proj-rb-new'"
        ),
        0
    );

    let failed_update = daemon
        .submit(
            &Actor::owner(),
            v1::UpdateProjectRequest {
                meta: meta(target("proj-rb-1"), created.revision),
                name: Some("Mutated".into()),
                archived: Some(true),
                set_tracked_folders: true,
                tracked_folders: vec![v1::TrackedFolder {
                    path: repo_b_str,
                    name: "B".into(),
                }],
                ..Default::default()
            },
        )
        .await
        .expect("rejected update");
    assert_rejected(&failed_update, v1::IssueCode::Unsupported);

    daemon.read(|s| {
        let p = s.get::<v1::Project>("proj-rb-1").unwrap();
        assert_eq!(p.name, "Before");
        assert_eq!(p.r#ref.as_ref().unwrap().revision, 1);
        let settings = p.settings.as_ref().unwrap();
        assert!(!settings.archived);
        assert_eq!(settings.tracked_folders.len(), 1);
        assert_eq!(settings.tracked_folders[0].path, repo_a_str);
    });
    let sql_settings = daemon
        .query_ledger(|conn| {
            Ok(akort_daemon::projects::read_project_settings(
                conn,
                "proj-rb-1",
            )?)
        })
        .await
        .expect("query settings")
        .expect("settings exist");
    assert!(!sql_settings.archived);
    assert_eq!(sql_settings.tracked_folders.len(), 1);
    assert_eq!(sql_settings.tracked_folders[0].path, repo_a_str);
    shutdown(daemon);

    let reopened = open_plain(&dir, ENV, clock());
    reopened.read(|s| {
        assert!(s.get::<v1::Project>("proj-rb-new").is_none());
        let p = s.get::<v1::Project>("proj-rb-1").unwrap();
        assert_eq!(p.name, "Before");
        assert_eq!(
            p.settings.as_ref().unwrap().tracked_folders[0].path,
            repo_a_str
        );
    });
    shutdown(reopened);
}
