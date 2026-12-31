use akort_daemon_kernel::identity::Actor;
use akort_proto::v1;
use prost::Message;
use rusqlite::params;

use super::roles::{agent_actor, spawn_tree};
use crate::authz::actions::{CommandAction, ReadScope};
use crate::authz::command::{
    AgentCall, ReplayContext, authorize_agent_command, authorize_command_with_replay,
    authorize_command_with_sql,
};
use crate::authz::read::authorize_read;
use crate::authz::roles::CanonicalRole;
use crate::authz::visibility::Viewer;
use crate::identity::{ActorKind, agent_device_id};

fn unlink_receipt_ledger() -> rusqlite::Connection {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE receipts (
             actor TEXT NOT NULL,
             device_id TEXT NOT NULL,
             environment_id TEXT NOT NULL,
             client_request_id TEXT NOT NULL,
             method TEXT NOT NULL,
             request BLOB NOT NULL,
             receipt BLOB NOT NULL,
             owner_epoch TEXT NOT NULL
                 CHECK (length(owner_epoch) > 0 AND owner_epoch NOT GLOB '*[^0-9]*'),
             command_digest BLOB NOT NULL
         );",
    )
    .unwrap();
    conn
}

#[test]
fn pr_mutate_accepts_own_recorded_unlink_pr_receipt_and_rejects_foreign_or_stale_epoch() {
    let state = spawn_tree(&[]);
    let conn = unlink_receipt_ledger();

    let target = v1::Target {
        environment_id: "env-1".into(),
        entity_id: Some("pr-1".into()),
        node_id: Some("lane-1".into()),
        owner_epoch: 2,
        ..Default::default()
    };
    let req = v1::UnlinkPrRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: "cid-1".into(),
            target: Some(target.clone()),
            expected_revision: 1,
            device_id: agent_device_id("lead"),
        }),
    };
    let req_bytes = req.encode_to_vec();
    let digest = crate::storage::command_digest("UnlinkPrRequest", &req_bytes);
    let completed = v1::Receipt {
        phase: Some(v1::ReceiptPhase::Completed as i32),
        result: Some(v1::Ref {
            kind: "prs".into(),
            id: "pr-1".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let rejected = v1::Receipt {
        phase: Some(v1::ReceiptPhase::Rejected as i32),
        result: None,
        ..Default::default()
    };

    // Rejected UnlinkPr receipt must NEVER authorize replay.
    conn.execute(
        "INSERT INTO receipts (actor, device_id, environment_id, client_request_id, method, request, receipt, command_digest, owner_epoch)
         VALUES (?1, ?2, ?3, 'cid-rej', 'UnlinkPrRequest', ?4, ?5, ?6, 2)",
        params![
            "agent:lead",
            agent_device_id("lead"),
            "env-1",
            req_bytes,
            rejected.encode_to_vec(),
            digest
        ],
    )
    .unwrap();
    let action = CommandAction::PrMutate {
        pr_id: Some("pr-1".into()),
        thread_id: None,
    };
    assert_eq!(
        authorize_agent_command(&AgentCall {
            sql: Some(&conn),
            state: &state,
            role: CanonicalRole::Lead,
            agent_id: "lead",
            mission_id: "m1",
            actor_principal: "agent:lead",
            actor_device: &agent_device_id("lead"),
            action: &action,
            target: &target,
            replay: Some(ReplayContext {
                method: "UnlinkPrRequest",
                client_request_id: "cid-rej",
                request_bytes: &req_bytes,
            }),
        })
        .unwrap_err()
        .code(),
        tonic::Code::PermissionDenied
    );

    // Completed UnlinkPr receipt with matching key + command_digest passes.
    conn.execute(
        "INSERT INTO receipts (actor, device_id, environment_id, client_request_id, method, request, receipt, command_digest, owner_epoch)
         VALUES (?1, ?2, ?3, 'cid-1', 'UnlinkPrRequest', ?4, ?5, ?6, 2)",
        params![
            "agent:lead",
            agent_device_id("lead"),
            "env-1",
            req_bytes,
            completed.encode_to_vec(),
            digest
        ],
    )
    .unwrap();
    assert!(
        authorize_agent_command(&AgentCall {
            sql: Some(&conn),
            state: &state,
            role: CanonicalRole::Lead,
            agent_id: "lead",
            mission_id: "m1",
            actor_principal: "agent:lead",
            actor_device: &agent_device_id("lead"),
            action: &action,
            target: &target,
            replay: Some(ReplayContext {
                method: "UnlinkPrRequest",
                client_request_id: "cid-1",
                request_bytes: &req_bytes,
            }),
        })
        .is_ok()
    );

    // Other PR methods, fresh client_request_id, and mismatched request bytes are denied.
    for bad_replay in [
        ReplayContext {
            method: "GenerateGuideRequest",
            client_request_id: "cid-1",
            request_bytes: &req_bytes,
        },
        ReplayContext {
            method: "WithdrawMergeRequest",
            client_request_id: "cid-1",
            request_bytes: &req_bytes,
        },
        ReplayContext {
            method: "UnlinkPrRequest",
            client_request_id: "cid-fresh",
            request_bytes: &req_bytes,
        },
        ReplayContext {
            method: "UnlinkPrRequest",
            client_request_id: "cid-1",
            request_bytes: b"tampered-bytes",
        },
    ] {
        assert_eq!(
            authorize_agent_command(&AgentCall {
                sql: Some(&conn),
                state: &state,
                role: CanonicalRole::Lead,
                agent_id: "lead",
                mission_id: "m1",
                actor_principal: "agent:lead",
                actor_device: &agent_device_id("lead"),
                action: &action,
                target: &target,
                replay: Some(bad_replay),
            })
            .unwrap_err()
            .code(),
            tonic::Code::PermissionDenied
        );
    }

    // Mismatched target owner_epoch is denied.
    let stale_target = v1::Target {
        owner_epoch: 3,
        ..target.clone()
    };
    assert_eq!(
        authorize_agent_command(&AgentCall {
            sql: Some(&conn),
            state: &state,
            role: CanonicalRole::Lead,
            agent_id: "lead",
            mission_id: "m1",
            actor_principal: "agent:lead",
            actor_device: &agent_device_id("lead"),
            action: &action,
            target: &stale_target,
            replay: Some(ReplayContext {
                method: "UnlinkPrRequest",
                client_request_id: "cid-1",
                request_bytes: &req_bytes,
            }),
        })
        .unwrap_err()
        .code(),
        tonic::Code::PermissionDenied
    );

    // Different agent is denied.
    assert_eq!(
        authorize_agent_command(&AgentCall {
            sql: Some(&conn),
            state: &state,
            role: CanonicalRole::Root,
            agent_id: "root",
            mission_id: "m1",
            actor_principal: "agent:root",
            actor_device: &agent_device_id("root"),
            action: &action,
            target: &target,
            replay: Some(ReplayContext {
                method: "UnlinkPrRequest",
                client_request_id: "cid-1",
                request_bytes: &req_bytes,
            }),
        })
        .unwrap_err()
        .code(),
        tonic::Code::PermissionDenied
    );
}

#[test]
fn authorize_command_with_sql_denies_post_unlink_pr_retry_despite_completed_receipt() {
    let mut state = spawn_tree(&[]);
    state.internal.missions.insert(
        "m1".into(),
        crate::state::MissionMeta {
            owner_epoch: 2,
            ..Default::default()
        },
    );
    state.tables.pins.insert(
        "lead".into(),
        v1::Pin {
            agent_id: "lead".into(),
            ..Default::default()
        },
    );
    let conn = unlink_receipt_ledger();
    let target = v1::Target {
        environment_id: "env-1".into(),
        entity_id: Some("pr-1".into()),
        node_id: Some("lane-1".into()),
        owner_epoch: 2,
        ..Default::default()
    };
    let req_bytes = v1::UnlinkPrRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: "cid-1".into(),
            target: Some(target.clone()),
            expected_revision: 1,
            device_id: agent_device_id("lead"),
        }),
    }
    .encode_to_vec();
    let completed = v1::Receipt {
        phase: Some(v1::ReceiptPhase::Completed as i32),
        result: Some(v1::Ref {
            kind: "prs".into(),
            id: "pr-1".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    conn.execute(
        "INSERT INTO receipts (actor, device_id, environment_id, client_request_id, method, request, receipt, command_digest, owner_epoch)
         VALUES (?1, ?2, ?3, 'cid-1', 'UnlinkPrRequest', ?4, ?5, ?6, 2)",
        params![
            "agent:lead",
            agent_device_id("lead"),
            "env-1",
            req_bytes,
            completed.encode_to_vec(),
            crate::storage::command_digest("UnlinkPrRequest", &req_bytes)
        ],
    )
    .unwrap();
    let mut actor = agent_actor("lead", "lead");
    actor.principal = "agent:lead".into();
    actor.device = agent_device_id("lead");
    if let ActorKind::Agent { owner_epoch, .. } = &mut actor.kind {
        *owner_epoch = 2;
    }
    let action = CommandAction::PrMutate {
        pr_id: Some("pr-1".into()),
        thread_id: None,
    };

    assert!(
        authorize_command_with_replay(
            Some(&conn),
            &state,
            &actor,
            &action,
            &target,
            Some(ReplayContext {
                method: "UnlinkPrRequest",
                client_request_id: "cid-1",
                request_bytes: &req_bytes,
            }),
        )
        .is_ok()
    );
    assert_eq!(
        authorize_command_with_sql(Some(&conn), &state, &actor, &action, &target)
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
}

#[test]
fn scheduled_tasks_authz_enforces_role_and_project_boundaries() {
    let mut state = spawn_tree(&[
        ("researcher", "researcher", "lead"),
        ("reviewer", "reviewer", "lead"),
        ("watcher", "watcher", "root"),
        ("tester", "tester", "implementer"),
    ]);
    let agent_ids: Vec<String> = state.tables.agents.keys().cloned().collect();
    for id in agent_ids {
        state.tables.pins.insert(
            id.clone(),
            v1::Pin {
                agent_id: id,
                ..Default::default()
            },
        );
    }
    state.internal.missions.insert(
        "m1".into(),
        crate::state::MissionMeta {
            owner_epoch: 0,
            ..Default::default()
        },
    );
    state.tables.missions.insert(
        "m1".into(),
        v1::Mission {
            project_id: "proj-1".into(),
            ..Default::default()
        },
    );
    state.tables.scheduled_tasks.insert(
        "sched-own".into(),
        v1::ScheduledTask {
            id: "sched-own".into(),
            project_id: "proj-1".into(),
            ..Default::default()
        },
    );
    state.tables.scheduled_tasks.insert(
        "sched-other".into(),
        v1::ScheduledTask {
            id: "sched-other".into(),
            project_id: "proj-2".into(),
            ..Default::default()
        },
    );
    state.tables.scheduled_tasks.insert(
        "sched-same-proj-m2".into(),
        v1::ScheduledTask {
            id: "sched-same-proj-m2".into(),
            project_id: "proj-1".into(),
            bound_mission_id: Some("m2".into()),
            ..Default::default()
        },
    );
    state.tables.scheduled_tasks.insert(
        "sched-own-bound".into(),
        v1::ScheduledTask {
            id: "sched-own-bound".into(),
            project_id: "proj-1".into(),
            bound_mission_id: Some("m1".into()),
            ..Default::default()
        },
    );
    let target = v1::Target {
        environment_id: "env-1".into(),
        ..Default::default()
    };
    let create_own = CommandAction::UpsertScheduledTask {
        scheduled_task_id: None,
        project_id: Some("proj-1".into()),
        bound_mission_id: Some("m1".into()),
        clear_bound_mission: false,
    };
    let read_any = ReadScope::ScheduledTasks {
        project_id: None,
        scheduled_task_id: None,
    };

    for actor in [Actor::owner(), Actor::device("owner", "dev-1")] {
        let viewer = Viewer::new(&actor, None, None, None);
        assert!(authorize_read(&state, &viewer, &read_any).is_ok());
        assert!(authorize_command_with_sql(None, &state, &actor, &create_own, &target).is_ok());
    }
    let bridge = Actor::bridge("btok", "prof");
    let bridge_viewer = Viewer::new(&bridge, None, None, None);
    assert_eq!(
        authorize_read(&state, &bridge_viewer, &read_any)
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        authorize_command_with_sql(None, &state, &bridge, &create_own, &target)
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );

    for (id, role_key, role) in [
        ("root", "root", CanonicalRole::Root),
        ("sub", "sub_coordinator", CanonicalRole::SubCoordinator),
        ("lead", "lead", CanonicalRole::Lead),
    ] {
        let actor = agent_actor(id, role_key);
        let viewer = Viewer::new(&actor, Some(role), None, None);
        assert!(authorize_read(&state, &viewer, &read_any).is_ok());
        assert!(
            authorize_read(
                &state,
                &viewer,
                &ReadScope::ScheduledTasks {
                    project_id: Some("proj-1".into()),
                    scheduled_task_id: Some("sched-own".into()),
                }
            )
            .is_ok()
        );
        assert!(authorize_command_with_sql(None, &state, &actor, &create_own, &target).is_ok());
        assert!(
            authorize_command_with_sql(
                None,
                &state,
                &actor,
                &CommandAction::DeleteScheduledTask {
                    scheduled_task_id: "sched-own".into(),
                },
                &target,
            )
            .is_ok()
        );
        assert!(
            authorize_command_with_sql(
                None,
                &state,
                &actor,
                &CommandAction::RunScheduledTaskNow {
                    scheduled_task_id: "sched-missing".into(),
                },
                &target,
            )
            .is_ok()
        );
    }

    for (id, role_key, role) in [
        ("implementer", "implementer", CanonicalRole::Implementer),
        (
            "hri",
            "high_reasoning_implementer",
            CanonicalRole::HighReasoningImplementer,
        ),
        ("fanout", "fanout", CanonicalRole::Fanout),
        ("researcher", "researcher", CanonicalRole::Researcher),
        ("reviewer", "reviewer", CanonicalRole::Reviewer),
        ("watcher", "watcher", CanonicalRole::Watcher),
        ("tester", "tester", CanonicalRole::Tester),
    ] {
        let actor = agent_actor(id, role_key);
        let viewer = Viewer::new(&actor, Some(role), None, None);
        assert_eq!(
            authorize_read(&state, &viewer, &read_any)
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied,
            "{role_key} read"
        );
        assert_eq!(
            authorize_command_with_sql(None, &state, &actor, &create_own, &target)
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied,
            "{role_key} upsert"
        );
    }

    let lead = agent_actor("lead", "lead");
    let lead_viewer = Viewer::new(&lead, Some(CanonicalRole::Lead), None, None);
    for scope in [
        ReadScope::ScheduledTasks {
            project_id: Some("proj-2".into()),
            scheduled_task_id: None,
        },
        ReadScope::ScheduledTasks {
            project_id: None,
            scheduled_task_id: Some(" sched-other ".into()),
        },
    ] {
        assert_eq!(
            authorize_read(&state, &lead_viewer, &scope)
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
    }
    for denied in [
        CommandAction::UpsertScheduledTask {
            scheduled_task_id: None,
            project_id: None,
            bound_mission_id: None,
            clear_bound_mission: false,
        },
        CommandAction::UpsertScheduledTask {
            scheduled_task_id: None,
            project_id: Some("proj-2".into()),
            bound_mission_id: None,
            clear_bound_mission: false,
        },
        CommandAction::UpsertScheduledTask {
            scheduled_task_id: None,
            project_id: Some("proj-1".into()),
            bound_mission_id: Some(" m2 ".into()),
            clear_bound_mission: false,
        },
        CommandAction::UpsertScheduledTask {
            scheduled_task_id: Some(" sched-other ".into()),
            project_id: None,
            bound_mission_id: None,
            clear_bound_mission: false,
        },
        CommandAction::UpsertScheduledTask {
            scheduled_task_id: Some("sched-own".into()),
            project_id: Some("proj-2".into()),
            bound_mission_id: None,
            clear_bound_mission: false,
        },
        CommandAction::UpsertScheduledTask {
            scheduled_task_id: Some("sched-same-proj-m2".into()),
            project_id: None,
            bound_mission_id: None,
            clear_bound_mission: false,
        },
        CommandAction::UpsertScheduledTask {
            scheduled_task_id: Some("sched-same-proj-m2".into()),
            project_id: None,
            bound_mission_id: None,
            clear_bound_mission: true,
        },
        CommandAction::UpsertScheduledTask {
            scheduled_task_id: Some("sched-same-proj-m2".into()),
            project_id: None,
            bound_mission_id: Some("m1".into()),
            clear_bound_mission: false,
        },
        CommandAction::DeleteScheduledTask {
            scheduled_task_id: " sched-other ".into(),
        },
        CommandAction::DeleteScheduledTask {
            scheduled_task_id: "sched-same-proj-m2".into(),
        },
        CommandAction::RunScheduledTaskNow {
            scheduled_task_id: " sched-other ".into(),
        },
        CommandAction::RunScheduledTaskNow {
            scheduled_task_id: "sched-same-proj-m2".into(),
        },
    ] {
        assert_eq!(
            authorize_command_with_sql(None, &state, &lead, &denied, &target)
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied,
            "{denied:?}"
        );
    }
    // Same-mission bound schedule stays mutable and runnable by its own coordinator.
    for allowed in [
        CommandAction::UpsertScheduledTask {
            scheduled_task_id: Some("sched-own-bound".into()),
            project_id: None,
            bound_mission_id: None,
            clear_bound_mission: false,
        },
        CommandAction::DeleteScheduledTask {
            scheduled_task_id: "sched-own-bound".into(),
        },
        CommandAction::RunScheduledTaskNow {
            scheduled_task_id: "sched-own-bound".into(),
        },
    ] {
        assert!(
            authorize_command_with_sql(None, &state, &lead, &allowed, &target).is_ok(),
            "{allowed:?}"
        );
    }
    // Update of missing task with own/unspecified project lets decide_upsert return NotFound.
    assert!(
        authorize_command_with_sql(
            None,
            &state,
            &lead,
            &CommandAction::UpsertScheduledTask {
                scheduled_task_id: Some("sched-missing".into()),
                project_id: None,
                bound_mission_id: None,
                clear_bound_mission: false,
            },
            &target,
        )
        .is_ok()
    );
    // Missing mission fails closed.
    state.tables.missions.remove("m1");
    assert_eq!(
        authorize_read(&state, &lead_viewer, &read_any)
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
}
