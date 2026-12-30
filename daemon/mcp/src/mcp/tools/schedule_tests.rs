use akort_daemon_authz::authz::CanonicalRole;

use super::*;
use crate::fixture::{at, ids};
use crate::mcp::auth::McpTokenAuthority;
use crate::mcp::catalog::{Access, McpTool};
use crate::mcp::tools::handlers;
use crate::mcp::tools::test_support::{TempDir, open_seeded};
use crate::mcp::tools::tests::agent_actor;
use crate::mcp::tools::{dispatch_builtin_tool, list_tools_for_role};

#[tokio::test]
async fn scheduled_task_tools_surface_and_worker_denial() {
    let schedule_tools = [
        "akort.schedule_task",
        "akort.list_scheduled_tasks",
        "akort.delete_scheduled_task",
    ];
    for role in [
        CanonicalRole::Root,
        CanonicalRole::SubCoordinator,
        CanonicalRole::Lead,
    ] {
        let tools = list_tools_for_role(role);
        let listed: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        for tool in schedule_tools {
            assert!(listed.contains(&tool), "{} must list {tool}", role.as_str());
        }
    }
    for role in [
        CanonicalRole::Implementer,
        CanonicalRole::HighReasoningImplementer,
        CanonicalRole::Fanout,
        CanonicalRole::Researcher,
        CanonicalRole::Reviewer,
        CanonicalRole::SpecReviewer,
        CanonicalRole::Tester,
        CanonicalRole::Watcher,
    ] {
        let tools = list_tools_for_role(role);
        let listed: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        for tool in schedule_tools {
            assert!(
                !listed.contains(&tool),
                "{} must not list {tool}",
                role.as_str()
            );
        }
    }

    let dir = TempDir::new("sched-worker-denial");
    let daemon = open_seeded(&dir);
    let authority = McpTokenAuthority::new().expect("authority");
    let implementer = agent_actor(&daemon, &authority, ids::AGENT_MAP_VIEW, "implementer").await;
    let researcher = agent_actor(&daemon, &authority, ids::AGENT_ROUTE_REPLAY, "researcher").await;

    for actor in [&implementer, &researcher] {
        for (tool, args) in [
            (
                "akort.schedule_task",
                json!({
                    "title": "Blocked",
                    "prompt": "Should not run",
                    "schedule": { "type": "interval", "every_ms": 60_000 }
                }),
            ),
            ("akort.list_scheduled_tasks", json!({})),
            (
                "akort.delete_scheduled_task",
                json!({ "scheduled_task_id": "sched-0001" }),
            ),
        ] {
            let err = dispatch_builtin_tool(&daemon, actor, tool, args)
                .await
                .expect_err("non-coordinator denied");
            assert_eq!(err.code(), "PERMISSION_DENIED", "{tool}: {err}");
        }
    }

    assert!(handlers::action_permitted(
        McpTool::ListScheduledTasks,
        Access::ReadOnly,
        None
    ));
    assert!(!handlers::action_permitted(
        McpTool::ScheduleTask,
        Access::ReadOnly,
        None
    ));
    assert!(!handlers::action_permitted(
        McpTool::DeleteScheduledTask,
        Access::ReadOnly,
        None
    ));

    daemon.shutdown();
}

#[tokio::test]
async fn schedule_task_create_all_triggers_partial_update_bind_and_idempotency() {
    let dir = TempDir::new("sched-crud");
    let daemon = open_seeded(&dir);
    let authority = McpTokenAuthority::new().expect("authority");
    let lead = agent_actor(&daemon, &authority, ids::AGENT_CLIENT, "lead").await;

    let req_id = akort_proto::new_request_id();
    let interval_args = json!({
        "title": "CI heartbeat",
        "prompt": "Check CI status",
        "schedule": { "type": "interval", "every_ms": 60_000 },
        "bind_to_current_thread": true,
        "fresh_session": true,
        "max_iterations": 5,
        "client_request_id": req_id
    });
    let created =
        dispatch_builtin_tool(&daemon, &lead, "akort.schedule_task", interval_args.clone())
            .await
            .expect("create interval task");
    assert!(!created.is_error);
    let task_id = created.payload["scheduled_task_id"]
        .as_str()
        .expect("task id")
        .to_owned();
    assert_eq!(created.payload["project_id"], json!(ids::PROJECT_ATLAS));
    assert_eq!(created.payload["title"], json!("CI heartbeat"));
    assert_eq!(created.payload["enabled"], json!(true));
    assert!(created.payload["next_run_at_ms"].as_i64().is_some());
    assert_eq!(
        created.payload["bound_mission_id"],
        json!(ids::MISSION_LIVE)
    );
    assert_eq!(created.payload["fresh_session"], json!(true));
    assert_eq!(created.payload["max_iterations"], json!(5));
    assert_eq!(created.payload["run_count"], json!(0));
    assert_eq!(created.payload["client_request_id"], json!(req_id));

    let replayed = dispatch_builtin_tool(&daemon, &lead, "akort.schedule_task", interval_args)
        .await
        .expect("idempotent replay");
    assert_eq!(replayed.payload["scheduled_task_id"], json!(task_id));

    let fixed = dispatch_builtin_tool(
        &daemon,
        &lead,
        "akort.schedule_task",
        json!({
            "title": "Weekday standup",
            "prompt": "Summarize PRs",
            "schedule": {
                "type": "fixed_time",
                "time_of_day": "09:30",
                "weekdays": [5, 1, 3, 1],
                "timezone": "UTC"
            }
        }),
    )
    .await
    .expect("create fixed_time task");
    assert!(fixed.payload["next_run_at_ms"].as_i64().is_some());

    let cron = dispatch_builtin_tool(
        &daemon,
        &lead,
        "akort.schedule_task",
        json!({
            "title": "Quarter-hour audit",
            "prompt": "Audit logs",
            "schedule": {
                "type": "cron",
                "expression": "*/15 * * * *",
                "timezone": "UTC"
            }
        }),
    )
    .await
    .expect("create cron task");
    assert!(cron.payload["next_run_at_ms"].as_i64().is_some());

    let once_ts = at(12, 0).timestamp_millis();
    let once = dispatch_builtin_tool(
        &daemon,
        &lead,
        "akort.schedule_task",
        json!({
            "title": "One-shot deploy check",
            "prompt": "Verify rollout",
            "schedule": { "type": "once", "run_at_ms": once_ts }
        }),
    )
    .await
    .expect("create once task");
    assert_eq!(once.payload["next_run_at_ms"], json!(once_ts));

    let listed = dispatch_builtin_tool(&daemon, &lead, "akort.list_scheduled_tasks", json!({}))
        .await
        .expect("list own tasks");
    assert_eq!(
        listed.payload["tasks"].as_array().expect("tasks").len(),
        4,
        "idempotent replay must not duplicate tasks"
    );

    let updated = dispatch_builtin_tool(
        &daemon,
        &lead,
        "akort.schedule_task",
        json!({
            "scheduled_task_id": task_id,
            "title": "CI heartbeat paused",
            "enabled": false,
            "bind_to_current_thread": false,
            "max_iterations": null
        }),
    )
    .await
    .expect("partial update");
    assert_eq!(updated.payload["scheduled_task_id"], json!(task_id));
    assert_eq!(updated.payload["title"], json!("CI heartbeat paused"));
    assert_eq!(updated.payload["enabled"], json!(false));
    assert_eq!(updated.payload["next_run_at_ms"], Value::Null);
    assert_eq!(updated.payload["bound_mission_id"], Value::Null);
    assert_eq!(updated.payload["max_iterations"], Value::Null);

    let set_max = dispatch_builtin_tool(
        &daemon,
        &lead,
        "akort.schedule_task",
        json!({ "scheduled_task_id": task_id, "max_iterations": 3 }),
    )
    .await
    .expect("set max_iterations");
    assert_eq!(set_max.payload["max_iterations"], json!(3));

    let cleared_max = dispatch_builtin_tool(
        &daemon,
        &lead,
        "akort.schedule_task",
        json!({ "scheduled_task_id": task_id, "clear_max_iterations": true }),
    )
    .await
    .expect("clear max_iterations");
    assert_eq!(cleared_max.payload["max_iterations"], Value::Null);

    daemon.shutdown();
}

#[tokio::test]
async fn schedule_task_create_replay_after_deletion_succeeds() {
    let dir = TempDir::new("sched-replay-deleted");
    let daemon = open_seeded(&dir);
    let authority = McpTokenAuthority::new().expect("authority");
    let lead = agent_actor(&daemon, &authority, ids::AGENT_CLIENT, "lead").await;

    let req_id = akort_proto::new_request_id();
    let create_args = json!({
        "title": "Ephemeral check",
        "prompt": "Run once",
        "schedule": { "type": "interval", "every_ms": 60_000 },
        "client_request_id": req_id
    });
    let created = dispatch_builtin_tool(&daemon, &lead, "akort.schedule_task", create_args.clone())
        .await
        .expect("create task");
    let task_id = created.payload["scheduled_task_id"]
        .as_str()
        .expect("task id")
        .to_owned();

    dispatch_builtin_tool(
        &daemon,
        &lead,
        "akort.delete_scheduled_task",
        json!({ "scheduled_task_id": task_id }),
    )
    .await
    .expect("delete task");

    let replayed = dispatch_builtin_tool(&daemon, &lead, "akort.schedule_task", create_args)
        .await
        .expect("replayed create after delete succeeds");
    assert!(!replayed.is_error);
    assert_eq!(replayed.payload["scheduled_task_id"], json!(task_id));
    assert_eq!(replayed.payload["replayed"], json!(true));
    assert_eq!(replayed.payload["deleted"], json!(true));
    assert_eq!(replayed.payload["client_request_id"], json!(req_id));

    daemon.shutdown();
}

#[tokio::test]
async fn schedule_task_validation_rejects_unknown_keys_and_invalid_triggers() {
    let dir = TempDir::new("sched-validate");
    let daemon = open_seeded(&dir);
    let authority = McpTokenAuthority::new().expect("authority");
    let lead = agent_actor(&daemon, &authority, ids::AGENT_CLIENT, "lead").await;

    let bad_schedule_cases = [
        json!({ "title": "x", "prompt": "y", "schedule": { "type": "interval", "every_ms": 60_000 }, "bogus": 1 }),
        json!({ "title": "x", "prompt": "y", "schedule": { "type": "interval", "every_ms": 60_000, "extra": true } }),
        json!({ "title": "x", "prompt": "y", "schedule": { "type": "cron", "expression": "* * * * *", "every_ms": 60_000 } }),
        json!({ "title": "x", "prompt": "y", "schedule": { "type": "unknown" } }),
        json!({ "title": "x", "prompt": "y", "schedule": {} }),
        json!({ "title": "x", "prompt": "y", "schedule": "every 5m" }),
        json!({ "title": "x", "prompt": "y", "schedule": { "type": "interval", "every_ms": 1_000 } }),
        json!({ "title": "x", "prompt": "y", "schedule": { "type": "fixed_time", "time_of_day": "09:30", "weekdays": [7] } }),
        json!({ "title": "x", "prompt": "y", "schedule": { "type": "fixed_time", "time_of_day": "09:30", "weekdays": [1, 1, 1, 1, 1, 1, 1, 1] } }),
        json!({ "title": "x", "prompt": "y", "schedule": { "type": "fixed_time", "time_of_day": "25:99" } }),
        json!({ "title": "x", "prompt": "y", "schedule": { "type": "cron", "expression": "not a cron" } }),
        json!({ "title": "x", "prompt": "y", "schedule": { "type": "once", "run_at_ms": at(9, 0).timestamp_millis() } }),
        json!({ "title": "x", "prompt": "y", "schedule": { "type": "interval", "every_ms": 60_000 }, "max_iterations": 0 }),
        json!({ "title": "x", "prompt": "y", "schedule": { "type": "interval", "every_ms": 60_000 }, "max_iterations": 2, "clear_max_iterations": true }),
    ];
    for args in bad_schedule_cases {
        let err = dispatch_builtin_tool(&daemon, &lead, "akort.schedule_task", args.clone())
            .await
            .expect_err("invalid schedule_task args must fail");
        assert_eq!(err.code(), "INVALID_ARGUMENT", "{args}: {err}");
    }

    let owner_bind = dispatch_builtin_tool(
        &daemon,
        &Actor::owner(),
        "akort.schedule_task",
        json!({
            "project_id": ids::PROJECT_ATLAS,
            "title": "Owner bind",
            "prompt": "Fail closed",
            "schedule": { "type": "interval", "every_ms": 60_000 },
            "bind_to_current_thread": true
        }),
    )
    .await
    .expect_err("owner has no mission to bind");
    assert_eq!(owner_bind.code(), "INVALID_ARGUMENT");

    let bad_list = dispatch_builtin_tool(
        &daemon,
        &lead,
        "akort.list_scheduled_tasks",
        json!({ "unknown_key": true }),
    )
    .await
    .expect_err("unknown key on list");
    assert_eq!(bad_list.code(), "INVALID_ARGUMENT");

    let bad_delete = dispatch_builtin_tool(
        &daemon,
        &lead,
        "akort.delete_scheduled_task",
        json!({ "scheduled_task_id": "sched-1", "extra": 1 }),
    )
    .await
    .expect_err("unknown key on delete");
    assert_eq!(bad_delete.code(), "INVALID_ARGUMENT");

    daemon.shutdown();
}

#[tokio::test]
async fn list_and_delete_scheduled_tasks_enforce_project_isolation() {
    let dir = TempDir::new("sched-iso");
    let daemon = open_seeded(&dir);
    let authority = McpTokenAuthority::new().expect("authority");
    let root = agent_actor(&daemon, &authority, ids::AGENT_COORDINATOR, "root").await;
    let sub = agent_actor(
        &daemon,
        &authority,
        ids::AGENT_LOCATION_STREAM,
        "sub_coordinator",
    )
    .await;
    let lead = agent_actor(&daemon, &authority, ids::AGENT_CLIENT, "lead").await;

    let atlas_task = dispatch_builtin_tool(
        &daemon,
        &root,
        "akort.schedule_task",
        json!({
            "title": "Atlas task",
            "prompt": "Run atlas check",
            "schedule": { "type": "interval", "every_ms": 120_000 }
        }),
    )
    .await
    .expect("root creates atlas task");
    let atlas_id = atlas_task.payload["scheduled_task_id"]
        .as_str()
        .expect("atlas id")
        .to_owned();

    let beacon_task = dispatch_builtin_tool(
        &daemon,
        &Actor::owner(),
        "akort.schedule_task",
        json!({
            "project_id": ids::PROJECT_BEACON,
            "title": "Beacon task",
            "prompt": "Run beacon check",
            "schedule": { "type": "interval", "every_ms": 120_000 }
        }),
    )
    .await
    .expect("owner creates beacon task");
    let beacon_id = beacon_task.payload["scheduled_task_id"]
        .as_str()
        .expect("beacon id")
        .to_owned();

    let default_list =
        dispatch_builtin_tool(&daemon, &lead, "akort.list_scheduled_tasks", json!({}))
            .await
            .expect("lead default list");
    let rows = default_list.payload["tasks"].as_array().expect("tasks");
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["id"], json!(atlas_id));
    assert_eq!(row["project_id"], json!(ids::PROJECT_ATLAS));
    assert_eq!(row["title"], json!("Atlas task"));
    assert_eq!(row["prompt"], json!("Run atlas check"));
    assert_eq!(
        row["schedule"],
        json!({ "type": "interval", "every_ms": 120_000 })
    );
    assert_eq!(row["enabled"], json!(true));
    assert_eq!(row["fresh_session"], json!(false));
    assert_eq!(row["run_count"], json!(0));
    assert_eq!(row["last_run_status"], json!("never"));
    assert!(row["created_at_ms"].as_i64().is_some());
    assert!(row["updated_at_ms"].as_i64().is_some());

    let filtered = dispatch_builtin_tool(
        &daemon,
        &sub,
        "akort.list_scheduled_tasks",
        json!({ "scheduled_task_id": atlas_id, "enabled_only": true }),
    )
    .await
    .expect("sub_coordinator filtered list");
    assert_eq!(
        filtered.payload["tasks"].as_array().expect("tasks").len(),
        1
    );

    let cross_list_proj = dispatch_builtin_tool(
        &daemon,
        &lead,
        "akort.list_scheduled_tasks",
        json!({ "project_id": ids::PROJECT_BEACON }),
    )
    .await
    .expect_err("cross-project list denied");
    assert_eq!(cross_list_proj.code(), "PERMISSION_DENIED");

    let cross_list_id = dispatch_builtin_tool(
        &daemon,
        &lead,
        "akort.list_scheduled_tasks",
        json!({ "scheduled_task_id": beacon_id }),
    )
    .await
    .expect_err("cross-project task id list denied");
    assert_eq!(cross_list_id.code(), "PERMISSION_DENIED");

    let cross_create = dispatch_builtin_tool(
        &daemon,
        &lead,
        "akort.schedule_task",
        json!({
            "project_id": ids::PROJECT_BEACON,
            "title": "Hijack",
            "prompt": "Nope",
            "schedule": { "type": "interval", "every_ms": 60_000 }
        }),
    )
    .await
    .expect_err("cross-project create denied");
    assert_eq!(cross_create.code(), "PERMISSION_DENIED");

    let cross_update = dispatch_builtin_tool(
        &daemon,
        &lead,
        "akort.schedule_task",
        json!({
            "scheduled_task_id": beacon_id,
            "title": "Tamper"
        }),
    )
    .await
    .expect_err("cross-project update denied");
    assert_eq!(cross_update.code(), "PERMISSION_DENIED");

    let cross_delete = dispatch_builtin_tool(
        &daemon,
        &lead,
        "akort.delete_scheduled_task",
        json!({ "scheduled_task_id": beacon_id }),
    )
    .await
    .expect_err("cross-project delete denied");
    assert_eq!(cross_delete.code(), "PERMISSION_DENIED");

    let deleted = dispatch_builtin_tool(
        &daemon,
        &sub,
        "akort.delete_scheduled_task",
        json!({ "scheduled_task_id": atlas_id }),
    )
    .await
    .expect("sub_coordinator deletes own project task");
    assert_eq!(
        deleted.payload,
        json!({ "scheduled_task_id": atlas_id, "deleted": true })
    );

    let after_delete =
        dispatch_builtin_tool(&daemon, &lead, "akort.list_scheduled_tasks", json!({}))
            .await
            .expect("list after delete");
    assert!(
        after_delete.payload["tasks"]
            .as_array()
            .expect("tasks")
            .is_empty()
    );

    let missing_delete = dispatch_builtin_tool(
        &daemon,
        &lead,
        "akort.delete_scheduled_task",
        json!({ "scheduled_task_id": atlas_id }),
    )
    .await
    .expect_err("delete missing task returns not found");
    assert_eq!(missing_delete.code(), "NOT_FOUND");

    daemon.shutdown();
}
