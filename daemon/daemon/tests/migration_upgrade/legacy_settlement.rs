use akort_daemon::mission::{
    AgentDispatch, AgentRunner, DispatchAck, DispatchError, OUTBOX_KIND_RESTART_AGENT,
    OUTBOX_KIND_STEER, ReconcileOutcome,
};
use akort_daemon::state::{AgentMeta, InternalState, MissionMeta};
use akort_daemon::storage::{CREDENTIAL_VERIFIER_VERSION, DATABASE_FILE, RECEIPT_FORMAT_VERSION};
use akort_daemon::{Actor, AkortDaemon, Io, v1};
use prost::Message;
use rusqlite::{Connection, params};

use crate::common::*;
use crate::support::{
    AGENT_ROOT, AGENT_WORKER, DEVICE_A, DEVICE_B, ENV, MISSION_ID, PRINCIPAL_SHARED, PROJECT_ID,
    STREAM_EPOCH, insert_0004_receipt, read_receipt_row, seed_0004_schema,
};
use akort_daemon::Command;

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
