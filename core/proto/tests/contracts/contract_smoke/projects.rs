//! Scheduled tasks, projects and desktop contract smoke tests.

use super::*;

#[test]
fn scheduled_tasks_contract() {
    for (method, input, output) in [
        (
            "UpsertScheduledTask",
            "UpsertScheduledTaskRequest",
            "Receipt",
        ),
        (
            "ListScheduledTasks",
            "ListScheduledTasksRequest",
            "ListScheduledTasksResponse",
        ),
        (
            "DeleteScheduledTask",
            "DeleteScheduledTaskRequest",
            "Receipt",
        ),
        (
            "RunScheduledTaskNow",
            "RunScheduledTaskNowRequest",
            "Receipt",
        ),
    ] {
        assert_rpc("ScheduleService", method, input, output);
    }

    assert_enum(
        "ScheduledTaskRunStatus",
        &[
            "SCHEDULED_TASK_RUN_STATUS_NEVER",
            "SCHEDULED_TASK_RUN_STATUS_SUCCEEDED",
            "SCHEDULED_TASK_RUN_STATUS_FAILED",
            "SCHEDULED_TASK_RUN_STATUS_RUNNING",
        ],
    );

    assert_field(
        &message("IntervalTrigger"),
        "every_ms",
        1,
        Type::Uint64,
        None,
    );

    let fixed_time = message("FixedTimeTrigger");
    assert_field(&fixed_time, "time_of_day", 1, Type::String, None);
    assert_field(&fixed_time, "weekdays", 2, Type::Uint32, None);
    assert_eq!(field(&fixed_time, "weekdays").label(), Label::Repeated);
    assert_field(&fixed_time, "timezone", 3, Type::String, None);

    let cron = message("CronTrigger");
    assert_field(&cron, "expression", 1, Type::String, None);
    assert_field(&cron, "timezone", 2, Type::String, None);

    assert_field(&message("OnceTrigger"), "run_at_ms", 1, Type::Int64, None);

    let trigger = message("ScheduledTaskTrigger");
    assert_eq!(trigger.oneof_decl.len(), 1);
    assert_eq!(trigger.oneof_decl[0].name(), "kind");
    assert_field(
        &trigger,
        "interval",
        1,
        Type::Message,
        Some(".akort.v1.IntervalTrigger"),
    );
    assert_field(
        &trigger,
        "fixed_time",
        2,
        Type::Message,
        Some(".akort.v1.FixedTimeTrigger"),
    );
    assert_field(
        &trigger,
        "cron",
        3,
        Type::Message,
        Some(".akort.v1.CronTrigger"),
    );
    assert_field(
        &trigger,
        "once",
        4,
        Type::Message,
        Some(".akort.v1.OnceTrigger"),
    );

    let task = message("ScheduledTask");
    assert_field(&task, "id", 1, Type::String, None);
    assert_field(&task, "project_id", 2, Type::String, None);
    assert_field(&task, "bound_mission_id", 3, Type::String, None);
    assert!(field(&task, "bound_mission_id").proto3_optional());
    assert_field(&task, "title", 4, Type::String, None);
    assert_field(&task, "prompt", 5, Type::String, None);
    assert_field(
        &task,
        "trigger",
        6,
        Type::Message,
        Some(".akort.v1.ScheduledTaskTrigger"),
    );
    assert_field(&task, "enabled", 7, Type::Bool, None);
    assert_field(&task, "fresh_session", 8, Type::Bool, None);
    assert_field(&task, "max_iterations", 9, Type::Uint32, None);
    assert!(field(&task, "max_iterations").proto3_optional());
    assert_field(&task, "run_count", 10, Type::Uint32, None);
    assert_field(&task, "next_run_at_ms", 11, Type::Int64, None);
    assert!(field(&task, "next_run_at_ms").proto3_optional());
    assert_field(&task, "last_run_at_ms", 12, Type::Int64, None);
    assert!(field(&task, "last_run_at_ms").proto3_optional());
    assert_field(
        &task,
        "last_run_status",
        13,
        Type::Enum,
        Some(".akort.v1.ScheduledTaskRunStatus"),
    );
    assert!(field(&task, "last_run_status").proto3_optional());
    assert_field(&task, "last_run_mission_id", 14, Type::String, None);
    assert!(field(&task, "last_run_mission_id").proto3_optional());
    assert_field(&task, "last_error", 15, Type::String, None);
    assert!(field(&task, "last_error").proto3_optional());
    assert_field(&task, "created_at_ms", 16, Type::Int64, None);
    assert_field(&task, "updated_at_ms", 17, Type::Int64, None);
    assert_field(&task, "client_request_id", 18, Type::String, None);
    assert_field(&task, "revision", 19, Type::Uint64, None);

    let upsert = message("UpsertScheduledTaskRequest");
    assert_field(
        &upsert,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(&upsert, "scheduled_task_id", 2, Type::String, None);
    assert!(field(&upsert, "scheduled_task_id").proto3_optional());
    assert_field(&upsert, "project_id", 3, Type::String, None);
    assert!(field(&upsert, "project_id").proto3_optional());
    assert_field(&upsert, "bound_mission_id", 4, Type::String, None);
    assert!(field(&upsert, "bound_mission_id").proto3_optional());
    assert_field(&upsert, "title", 5, Type::String, None);
    assert!(field(&upsert, "title").proto3_optional());
    assert_field(&upsert, "prompt", 6, Type::String, None);
    assert!(field(&upsert, "prompt").proto3_optional());
    assert_field(
        &upsert,
        "trigger",
        7,
        Type::Message,
        Some(".akort.v1.ScheduledTaskTrigger"),
    );
    assert!(field(&upsert, "trigger").proto3_optional());
    assert_field(&upsert, "enabled", 8, Type::Bool, None);
    assert!(field(&upsert, "enabled").proto3_optional());
    assert_field(&upsert, "fresh_session", 9, Type::Bool, None);
    assert!(field(&upsert, "fresh_session").proto3_optional());
    assert_field(&upsert, "max_iterations", 10, Type::Uint32, None);
    assert!(field(&upsert, "max_iterations").proto3_optional());
    assert_field(&upsert, "clear_max_iterations", 11, Type::Bool, None);
    assert_field(&upsert, "clear_bound_mission", 12, Type::Bool, None);

    let list_req = message("ListScheduledTasksRequest");
    assert_field(
        &list_req,
        "window",
        1,
        Type::Message,
        Some(".akort.v1.Window"),
    );
    assert_field(&list_req, "project_id", 2, Type::String, None);
    assert!(field(&list_req, "project_id").proto3_optional());
    assert_field(&list_req, "scheduled_task_id", 3, Type::String, None);
    assert!(field(&list_req, "scheduled_task_id").proto3_optional());
    assert_field(&list_req, "enabled_only", 4, Type::Bool, None);
    assert!(field(&list_req, "enabled_only").proto3_optional());

    let list_res = message("ListScheduledTasksResponse");
    assert_field(
        &list_res,
        "rows",
        1,
        Type::Message,
        Some(".akort.v1.ScheduledTask"),
    );
    assert_eq!(field(&list_res, "rows").label(), Label::Repeated);
    assert_field(
        &list_res,
        "page",
        2,
        Type::Message,
        Some(".akort.v1.PageInfo"),
    );
    assert_field(&list_res, "at", 3, Type::Message, Some(".akort.v1.Cursor"));

    for req_name in ["DeleteScheduledTaskRequest", "RunScheduledTaskNowRequest"] {
        let req = message(req_name);
        assert_field(
            &req,
            "meta",
            1,
            Type::Message,
            Some(".akort.v1.CommandMeta"),
        );
        assert_field(&req, "scheduled_task_id", 2, Type::String, None);
    }

    let event = message("Event");
    assert_field(
        &event,
        "scheduled_task",
        24,
        Type::Message,
        Some(".akort.v1.ScheduledTask"),
    );

    assert_eq!(akort_proto::MIN_SCHEDULE_INTERVAL_MS, 60_000);
    assert_eq!(akort_proto::MAX_SCHEDULE_TITLE_BYTES, 200);
    assert_eq!(akort_proto::MAX_SCHEDULE_PROMPT_BYTES, 32 * 1024);
    assert_eq!(akort_proto::MAX_SCHEDULE_CRON_BYTES, 128);
    assert_eq!(akort_proto::MAX_SCHEDULE_TIMEZONE_BYTES, 64);
    assert_eq!(akort_proto::MAX_SCHEDULE_ERROR_BYTES, 2048);

    let encoded = v1::ScheduledTask {
        id: "sched-1".into(),
        project_id: "proj-1".into(),
        title: "Daily check".into(),
        prompt: "Run status check".into(),
        trigger: Some(v1::ScheduledTaskTrigger {
            kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                v1::IntervalTrigger {
                    every_ms: akort_proto::MIN_SCHEDULE_INTERVAL_MS,
                },
            )),
        }),
        last_run_status: Some(v1::ScheduledTaskRunStatus::Never as i32),
        ..Default::default()
    };
    let decoded = v1::ScheduledTask::decode(encoded.encode_to_vec().as_slice()).expect("decodes");
    assert_eq!(decoded, encoded);
    assert_eq!(
        akort_proto::require_enum::<v1::ScheduledTaskRunStatus>(
            "ScheduledTask.last_run_status",
            decoded.last_run_status,
        ),
        Ok(v1::ScheduledTaskRunStatus::Never)
    );
}

#[test]
fn project_service_and_multirepo_contract() {
    for (method, input, output) in [
        ("GetProject", "GetProjectRequest", "GetProjectResponse"),
        (
            "ListProjects",
            "ListProjectRecordsRequest",
            "ListProjectRecordsResponse",
        ),
        ("UpsertProject", "UpsertProjectRequest", "Receipt"),
        ("UpdateProject", "UpdateProjectRequest", "Receipt"),
        ("OpenFolder", "OpenFolderRequest", "Receipt"),
        (
            "GetProjectFavicon",
            "GetProjectFaviconRequest",
            "GetProjectFaviconResponse",
        ),
    ] {
        assert_rpc("ProjectService", method, input, output);
    }

    assert_enum(
        "ProjectArchiveFilter",
        &[
            "PROJECT_ARCHIVE_FILTER_ALL",
            "PROJECT_ARCHIVE_FILTER_ACTIVE_ONLY",
            "PROJECT_ARCHIVE_FILTER_ARCHIVED_ONLY",
        ],
    );

    let project = message("Project");
    assert_field(&project, "ref", 1, Type::Message, Some(".akort.v1.Ref"));
    assert_field(&project, "name", 2, Type::String, None);
    assert_field(
        &project,
        "workspace_ref",
        3,
        Type::Message,
        Some(".akort.v1.Ref"),
    );
    assert_field(
        &project,
        "created_at",
        4,
        Type::Message,
        Some(".google.protobuf.Timestamp"),
    );
    assert_field(
        &project,
        "settings",
        5,
        Type::Message,
        Some(".akort.v1.ProjectSettings"),
    );

    let settings = message("ProjectSettings");
    assert_field(
        &settings,
        "icon",
        1,
        Type::Message,
        Some(".akort.v1.ProjectIcon"),
    );
    assert_field(&settings, "favicon_path", 2, Type::String, None);
    assert_field(&settings, "archived", 3, Type::Bool, None);
    assert_field(
        &settings,
        "tracked_folders",
        4,
        Type::Message,
        Some(".akort.v1.TrackedFolder"),
    );
    assert_eq!(field(&settings, "tracked_folders").label(), Label::Repeated);

    let icon = message("ProjectIcon");
    assert_eq!(icon.oneof_decl.len(), 1);
    assert_field(
        &icon,
        "lucide",
        1,
        Type::Message,
        Some(".akort.v1.ProjectIconLucide"),
    );
    assert_field(
        &icon,
        "emoji",
        2,
        Type::Message,
        Some(".akort.v1.ProjectIconEmoji"),
    );
    assert_field(
        &icon,
        "monogram",
        3,
        Type::Message,
        Some(".akort.v1.ProjectIconMonogram"),
    );

    let lucide = message("ProjectIconLucide");
    assert_field(&lucide, "name", 1, Type::String, None);
    assert_field(&lucide, "color", 2, Type::String, None);

    let emoji = message("ProjectIconEmoji");
    assert_field(&emoji, "emoji", 1, Type::String, None);
    assert_field(&emoji, "color", 2, Type::String, None);

    let monogram = message("ProjectIconMonogram");
    assert_field(&monogram, "text", 1, Type::String, None);
    assert_field(&monogram, "color", 2, Type::String, None);

    let folder = message("TrackedFolder");
    assert_field(&folder, "path", 1, Type::String, None);
    assert_field(&folder, "name", 2, Type::String, None);

    let get_req = message("GetProjectRequest");
    assert_field(
        &get_req,
        "target",
        1,
        Type::Message,
        Some(".akort.v1.Target"),
    );
    let get_resp = message("GetProjectResponse");
    assert_field(
        &get_resp,
        "project",
        1,
        Type::Message,
        Some(".akort.v1.Project"),
    );
    assert_field(&get_resp, "at", 2, Type::Message, Some(".akort.v1.Cursor"));

    let list_req = message("ListProjectRecordsRequest");
    assert_field(
        &list_req,
        "window",
        1,
        Type::Message,
        Some(".akort.v1.Window"),
    );
    assert_field(
        &list_req,
        "archive_filter",
        2,
        Type::Enum,
        Some(".akort.v1.ProjectArchiveFilter"),
    );
    assert!(field(&list_req, "archive_filter").proto3_optional());

    let upsert = message("UpsertProjectRequest");
    assert_field(
        &upsert,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(&upsert, "name", 2, Type::String, None);
    assert_field(
        &upsert,
        "workspace_ref",
        3,
        Type::Message,
        Some(".akort.v1.Ref"),
    );
    assert_field(
        &upsert,
        "settings",
        4,
        Type::Message,
        Some(".akort.v1.ProjectSettings"),
    );

    let update = message("UpdateProjectRequest");
    assert_field(
        &update,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(&update, "name", 2, Type::String, None);
    assert!(field(&update, "name").proto3_optional());
    assert_field(&update, "archived", 3, Type::Bool, None);
    assert!(field(&update, "archived").proto3_optional());
    assert_field(&update, "set_icon", 4, Type::Bool, None);
    assert_field(
        &update,
        "icon",
        5,
        Type::Message,
        Some(".akort.v1.ProjectIcon"),
    );
    assert_field(&update, "favicon_path", 6, Type::String, None);
    assert!(field(&update, "favicon_path").proto3_optional());
    assert_field(&update, "set_tracked_folders", 7, Type::Bool, None);
    assert_field(
        &update,
        "tracked_folders",
        8,
        Type::Message,
        Some(".akort.v1.TrackedFolder"),
    );
    assert_eq!(field(&update, "tracked_folders").label(), Label::Repeated);

    let open = message("OpenFolderRequest");
    assert_field(
        &open,
        "meta",
        1,
        Type::Message,
        Some(".akort.v1.CommandMeta"),
    );
    assert_field(&open, "path", 2, Type::String, None);
    assert_field(
        &message("Issue"),
        "moved_folder",
        7,
        Type::Message,
        Some(".akort.v1.MovedFolder"),
    );
    let moved = message("MovedFolder");
    assert_field(&moved, "project", 1, Type::Message, Some(".akort.v1.Ref"));
    assert_field(&moved, "project_name", 2, Type::String, None);
    assert_field(&moved, "old_path", 3, Type::String, None);

    let fav_req = message("GetProjectFaviconRequest");
    assert_field(
        &fav_req,
        "target",
        1,
        Type::Message,
        Some(".akort.v1.Target"),
    );
    let fav_resp = message("GetProjectFaviconResponse");
    assert_field(&fav_resp, "found", 1, Type::Bool, None);
    assert_field(&fav_resp, "data", 2, Type::Bytes, None);
    assert_field(&fav_resp, "media_type", 3, Type::String, None);
    assert_field(&fav_resp, "resolved_path", 4, Type::String, None);
    assert_field(&fav_resp, "sha256", 5, Type::String, None);

    let event = message("Event");
    assert_field(
        &event,
        "project",
        25,
        Type::Message,
        Some(".akort.v1.Project"),
    );

    let mission = message("Mission");
    assert_field(&mission, "title_locked_by_user", 11, Type::Bool, None);
    assert_field(
        &mission,
        "last_title_regeneration_at_ms",
        12,
        Type::Uint64,
        None,
    );
    assert_field(&mission, "target_folders", 13, Type::String, None);
    assert_eq!(field(&mission, "target_folders").label(), Label::Repeated);

    let create_mission = message("CreateMissionRequest");
    assert_field(&create_mission, "target_folders", 9, Type::String, None);
    assert_eq!(
        field(&create_mission, "target_folders").label(),
        Label::Repeated
    );
}

#[test]
fn speculative_pipelining_contract() {
    assert_rpc(
        "PlanService",
        "ListNodePipelining",
        "ListNodePipeliningRequest",
        "ListNodePipeliningResponse",
    );
    assert_rpc(
        "PlanService",
        "ReconcileUpstream",
        "ReconcileUpstreamRequest",
        "Receipt",
    );
    assert_enum(
        "ReconcileStateKind",
        &[
            "RECONCILE_STATE_KIND_UNSPECIFIED",
            "RECONCILE_STATE_KIND_NONE",
            "RECONCILE_STATE_KIND_CLEAN",
            "RECONCILE_STATE_KIND_NEEDS_RECONCILE",
            "RECONCILE_STATE_KIND_RECONCILED",
        ],
    );
    let state = Some(".akort.v1.ReconcileStateKind");

    let node = message("NodePipelining");
    assert_field(&node, "node_id", 1, Type::String, None);
    assert_field(&node, "code_ready", 2, Type::Bool, None);
    assert_field(&node, "code_ready_sha", 3, Type::String, None);
    assert_field(&node, "code_ready_branch", 4, Type::String, None);
    assert_field(&node, "final_sha", 5, Type::String, None);
    assert_field(&node, "state", 6, Type::Enum, state);
    assert_field(&node, "reconcile_running", 7, Type::Bool, None);
    let upstreams = Some(".akort.v1.NodeUpstream");
    assert_field(&node, "upstreams", 8, Type::Message, upstreams);
    assert_eq!(field(&node, "upstreams").label(), Label::Repeated);

    let upstream = message("NodeUpstream");
    assert_field(&upstream, "prerequisite_id", 1, Type::String, None);
    assert_field(&upstream, "speculative", 2, Type::Bool, None);
    assert_field(&upstream, "base_sha", 3, Type::String, None);
    assert_field(&upstream, "final_sha", 4, Type::String, None);
    assert_field(&upstream, "state", 5, Type::Enum, state);
    assert_field(&upstream, "reconciled_sha", 6, Type::String, None);
    assert_field(&upstream, "reason", 7, Type::String, None);
    assert_field(&upstream, "detail", 8, Type::String, None);
    assert_field(&upstream, "paths", 9, Type::String, None);
    assert_field(&upstream, "paths_total", 10, Type::Uint64, None);
    let bumps = Some(".akort.v1.ContractBump");
    assert_field(&upstream, "bumped_contracts", 11, Type::Message, bumps);

    for (message, name) in [
        (&node, "code_ready_branch"),
        (&node, "final_sha"),
        (&upstream, "final_sha"),
        (&upstream, "reconciled_sha"),
    ] {
        assert!(field(message, name).proto3_optional(), "{name}");
    }

    let bump = message("ContractBump");
    assert_field(&bump, "name", 1, Type::String, None);
    assert_field(&bump, "consumed", 2, Type::Uint64, None);
    assert_field(&bump, "published", 3, Type::Uint64, None);
}

#[test]
fn desktop_presence_contract() {
    assert_enum(
        "DesktopTrayState",
        &[
            "DESKTOP_TRAY_STATE_OFF",
            "DESKTOP_TRAY_STATE_VISIBLE",
            "DESKTOP_TRAY_STATE_UNAVAILABLE",
        ],
    );
    assert_field(
        &message("AttachDesktopRequest"),
        "instance_id",
        1,
        Type::String,
        None,
    );
    let event = message("DesktopEvent");
    for (name, number, type_name) in [
        ("supervision", 1, ".akort.v1.DesktopSupervision"),
        ("raise", 2, ".akort.v1.RaiseDesktop"),
        ("quit", 3, ".akort.v1.QuitDesktop"),
    ] {
        assert_field(&event, name, number, Type::Message, Some(type_name));
        assert_eq!(field(&event, name).oneof_index, Some(0), "{name}");
    }
    let supervision = message("DesktopSupervision");
    assert_field(&supervision, "managed", 1, Type::Bool, None);
    assert_field(&supervision, "state_dir", 3, Type::String, None);
    assert_field(
        &supervision,
        "tray",
        2,
        Type::Enum,
        Some(".akort.v1.DesktopTrayState"),
    );
}
