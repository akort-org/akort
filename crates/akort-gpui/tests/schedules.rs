use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use akort_client::shadow::atlas::{ENV_LOCAL, MISSION_LIVE};
use akort_client::{
    AkortClient, AkortStore, ArtifactStream, BackendMode, DeviceScope, Inbound,
    MemoryDeviceStorage, Rpc, connect, v1,
};
use akort_gpui::RootView;
use akort_gpui::session::{
    DesktopSession, ManagementView, SCHEDULE_CREATE_BUSY_KEY, bootstrap_store,
};
use akort_gpui::text_input::{TextInputConfig, input_for};
use akort_gpui::views::schedules::{
    ScheduleField, ScheduleFormDraft, ScheduleStatus, TriggerKindChoice, build_upsert_request,
    count_active_schedules, form_errors, format_run_count, format_timestamp_ms,
    format_trigger_summary, project_catalog, schedule_field_input, schedule_status,
    submit_schedule_form,
};
use akort_gpui::views::shortcuts::register_keybindings;
use chrono::NaiveDateTime;
use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio_stream::wrappers::ReceiverStream;

fn device_scope() -> DeviceScope {
    DeviceScope {
        environment_id: ENV_LOCAL.to_owned(),
        principal_id: "owner-test".to_owned(),
        device_id: "desktop-local".to_owned(),
    }
}

fn mount_session_root(
    cx: &mut TestAppContext,
    rt: Arc<tokio::runtime::Runtime>,
    store: AkortStore,
    controls: Option<akort_client::ShadowControls>,
    mission_id: String,
) -> (Entity<DesktopSession>, Entity<RootView>, VisualTestContext) {
    cx.update(register_keybindings);
    let session =
        cx.new(|cx| DesktopSession::new(rt, store, controls, "Shadow", mission_id, false, cx));
    let (root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    (session, root, vcx)
}

fn test_rt() -> Arc<tokio::runtime::Runtime> {
    Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    )
}

fn open_shadow_root(
    cx: &mut TestAppContext,
) -> (
    Arc<tokio::runtime::Runtime>,
    Entity<DesktopSession>,
    Entity<RootView>,
    VisualTestContext,
) {
    let rt = test_rt();
    let (store, controls, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let store = AkortStore::new(connected.client.clone(), device_scope());
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, connected.shadow.clone(), mission_id)
    });
    let (session, root, vcx) = mount_session_root(cx, rt.clone(), store, controls, mission_id);
    (rt, session, root, vcx)
}

fn pump_until(
    label: &str,
    rt: &tokio::runtime::Runtime,
    session: &Entity<DesktopSession>,
    vcx: &VisualTestContext,
    pred: impl Fn(&DesktopSession) -> bool,
) {
    for _ in 0..80 {
        rt.block_on(tokio::task::yield_now());
        vcx.run_until_parked();
        if session.read_with(vcx, |s, _| pred(s)) {
            return;
        }
    }
    vcx.run_until_parked();
    session.read_with(vcx, |s, _| {
        assert!(
            pred(s),
            "timed out waiting for `{label}`: last_error={:?} busy={:?} form_open={} selected={:?} tasks={:?}",
            s.last_error,
            s.schedule_busy_ids,
            s.schedule_form_open,
            s.selected_schedule_id,
            s.snapshot.scheduled_tasks.keys().collect::<Vec<_>>()
        );
    });
}

#[test]
fn schedule_status_classifies_active_paused_completed_and_failed() {
    use v1::scheduled_task_trigger::Kind;
    let base = v1::ScheduledTask {
        id: "sched-1".into(),
        project_id: "proj-atlas".into(),
        title: "Nightly sweep".into(),
        prompt: "Audit diffs".into(),
        trigger: Some(v1::ScheduledTaskTrigger {
            kind: Some(Kind::Interval(v1::IntervalTrigger { every_ms: 900_000 })),
        }),
        enabled: true,
        ..Default::default()
    };
    assert_eq!(schedule_status(&base), ScheduleStatus::Active);

    let mut paused = base.clone();
    paused.enabled = false;
    assert_eq!(schedule_status(&paused), ScheduleStatus::Paused);

    let mut done_max = paused.clone();
    done_max.max_iterations = Some(4);
    done_max.run_count = 4;
    assert_eq!(schedule_status(&done_max), ScheduleStatus::Completed);

    let mut done_once = paused.clone();
    done_once.trigger = Some(v1::ScheduledTaskTrigger {
        kind: Some(Kind::Once(v1::OnceTrigger {
            run_at_ms: 1_797_847_200_000,
        })),
    });
    done_once.run_count = 1;
    assert_eq!(schedule_status(&done_once), ScheduleStatus::Completed);

    let mut failed = base.clone();
    failed.last_run_status = Some(v1::ScheduledTaskRunStatus::Failed as i32);
    assert_eq!(schedule_status(&failed), ScheduleStatus::Failed);
}

#[test]
fn trigger_timestamp_and_run_count_formatters_cover_all_variants() {
    use v1::scheduled_task_trigger::Kind;
    let fmt = |kind| format_trigger_summary(Some(&v1::ScheduledTaskTrigger { kind: Some(kind) }));
    assert_eq!(format_trigger_summary(None), "Unscheduled");
    assert_eq!(
        fmt(Kind::Interval(v1::IntervalTrigger { every_ms: 900_000 })),
        "Every 15 minutes"
    );
    assert_eq!(
        fmt(Kind::Interval(v1::IntervalTrigger {
            every_ms: 3_600_000
        })),
        "Every hour"
    );
    assert_eq!(
        fmt(Kind::Interval(v1::IntervalTrigger { every_ms: 90_000 })),
        "Every 90 seconds"
    );
    assert_eq!(
        fmt(Kind::FixedTime(v1::FixedTimeTrigger {
            time_of_day: "09:00".into(),
            weekdays: vec![],
            timezone: "UTC".into(),
        })),
        "Every day at 09:00 UTC"
    );
    assert_eq!(
        fmt(Kind::FixedTime(v1::FixedTimeTrigger {
            time_of_day: "09:00".into(),
            weekdays: vec![5, 1, 3],
            timezone: "America/New_York".into(),
        })),
        "Every Mon, Wed, Fri at 09:00 America/New_York"
    );
    assert_eq!(
        fmt(Kind::Cron(v1::CronTrigger {
            expression: "0 9 * * 1-5".into(),
            timezone: "UTC".into(),
        })),
        "Every weekday at 09:00 UTC"
    );
    let ms = NaiveDateTime::parse_from_str("2026-12-21 10:00", "%Y-%m-%d %H:%M")
        .expect("valid date")
        .and_utc()
        .timestamp_millis();
    assert_eq!(
        fmt(Kind::Once(v1::OnceTrigger { run_at_ms: ms })),
        "Once on Mon 21 Dec 2026, 10:00 UTC"
    );
    assert_eq!(format_timestamp_ms(None), "—");
    assert_eq!(format_timestamp_ms(Some(ms)), "Mon 21 Dec 2026, 10:00 UTC");
    assert_eq!(format_run_count(0, None), "0 runs");
    assert_eq!(format_run_count(1, None), "1 run");
    assert_eq!(format_run_count(3, Some(10)), "3 / 10");
}

#[test]
fn cron_summaries_use_plain_words_or_keep_the_expression() {
    let cases = [
        ("0 9 * * *", "Every day at 09:00 UTC"),
        ("30 18 * * 0,6", "Every weekend day at 18:30 UTC"),
        ("30 18 * * 6-7", "Every weekend day at 18:30 UTC"),
        ("*/15 * * * *", "Every 15 minutes"),
        ("*/1 * * * *", "Every minute"),
        ("5 * * * *", "Every hour at :05"),
        ("*/7 * * * *", "Custom schedule */7 * * * * UTC"),
        ("0 9 1 * *", "Custom schedule 0 9 1 * * UTC"),
        ("0 9-17 * * *", "Custom schedule 0 9-17 * * * UTC"),
        ("0 9 * * 1-5/2", "Custom schedule 0 9 * * 1-5/2 UTC"),
    ];
    for (expression, expected) in cases {
        let kind = v1::scheduled_task_trigger::Kind::Cron(v1::CronTrigger {
            expression: expression.into(),
            timezone: String::new(),
        });
        let trigger = v1::ScheduledTaskTrigger { kind: Some(kind) };
        assert_eq!(format_trigger_summary(Some(&trigger)), expected);
    }
}

#[test]
fn form_errors_report_every_field_at_once() {
    let mut draft = ScheduleFormDraft {
        trigger_kind: TriggerKindChoice::Cron,
        cron_expression: "0 9 *".into(),
        max_iterations: "0".into(),
        ..Default::default()
    };
    let fields = |d: &ScheduleFormDraft| -> Vec<_> {
        form_errors(d).into_iter().map(|(field, _)| field).collect()
    };
    assert_eq!(
        fields(&draft),
        [
            ScheduleField::Title,
            ScheduleField::Prompt,
            ScheduleField::Cron,
            ScheduleField::MaxRuns
        ]
    );
    draft.title = "Triage".into();
    draft.prompt = "Go".into();
    draft.cron_expression = "0 9 * * *".into();
    draft.max_iterations = String::new();
    assert!(fields(&draft).is_empty());
}

#[test]
fn build_upsert_request_validates_errors_and_builds_all_four_trigger_kinds() {
    use v1::scheduled_task_trigger::Kind;
    let mut draft = ScheduleFormDraft::default();
    assert!(build_upsert_request(&draft, Some("proj-1"), None).is_err());

    draft.title = "Check".into();
    assert!(build_upsert_request(&draft, Some("proj-1"), None).is_err());

    draft.prompt = "Run checks".into();
    draft.interval_minutes = "0".into();
    assert!(build_upsert_request(&draft, Some("proj-1"), None).is_err());

    draft.interval_minutes = "15".into();
    draft.max_iterations = "0".into();
    assert!(build_upsert_request(&draft, Some("proj-1"), None).is_err());

    draft.max_iterations = "5".into();
    draft.bind_current_thread = true;
    draft.fresh_session = true;
    let req = build_upsert_request(&draft, Some("proj-1"), Some("m-live")).expect("valid interval");
    assert_eq!(req.project_id.as_deref(), Some("proj-1"));
    assert_eq!(req.bound_mission_id.as_deref(), Some("m-live"));
    assert_eq!(req.fresh_session, Some(true));
    assert_eq!(req.max_iterations, Some(5));
    assert!(matches!(
        req.trigger.and_then(|t| t.kind),
        Some(Kind::Interval(v1::IntervalTrigger { every_ms: 900_000 }))
    ));

    draft.trigger_kind = TriggerKindChoice::FixedTime;
    draft.fixed_time = "24:00".into();
    assert!(build_upsert_request(&draft, Some("proj-1"), None).is_err());
    draft.fixed_time = "09:30".into();
    draft.fixed_weekdays = [false, true, false, true, false, true, false];
    draft.timezone = "America/New_York".into();
    let req = build_upsert_request(&draft, Some("proj-1"), None).expect("valid fixed time");
    assert!(matches!(
        req.trigger.and_then(|t| t.kind),
        Some(Kind::FixedTime(ref ft))
            if ft.time_of_day == "09:30"
                && ft.weekdays == vec![1, 3, 5]
                && ft.timezone == "America/New_York"
    ));

    draft.trigger_kind = TriggerKindChoice::Cron;
    for bad in [
        "0 9 *",
        "*/0 * * * *",
        "1-5/0 * * * *",
        "60 * * * *",
        "0 24 * * *",
        "0 0 0 * *",
        "0 0 * 13 *",
        "0 0 * * 8",
        "abc * * * *",
        "5/2 * * * *",
        "10-5 * * * *",
        "* * * * ?",
    ] {
        draft.cron_expression = bad.into();
        assert!(
            build_upsert_request(&draft, Some("proj-1"), None).is_err(),
            "expected cron `{bad}` to be rejected"
        );
    }
    draft.cron_expression = "*/15 0-23/2 1,15 * 0,7".into();
    assert!(build_upsert_request(&draft, Some("proj-1"), None).is_ok());
    draft.cron_expression = "0 9 * * 1-5".into();
    draft.timezone = String::new();
    let req = build_upsert_request(&draft, Some("proj-1"), None).expect("valid cron");
    assert!(matches!(
        req.trigger.and_then(|t| t.kind),
        Some(Kind::Cron(ref c)) if c.expression == "0 9 * * 1-5" && c.timezone == "UTC"
    ));

    draft.trigger_kind = TriggerKindChoice::Once;
    draft.once_datetime = "not-a-date".into();
    assert!(build_upsert_request(&draft, Some("proj-1"), None).is_err());
    draft.once_datetime = "2026-12-21 10:00".into();
    let req = build_upsert_request(&draft, Some("proj-1"), None).expect("valid once");
    assert!(matches!(
        req.trigger.and_then(|t| t.kind),
        Some(Kind::Once(_))
    ));
}

#[gpui::test]
fn schedules_crud_palette_navigation_and_responsive_layouts(cx: &mut TestAppContext) {
    let (rt, session, _root, mut vcx) = open_shadow_root(cx);

    session.update(&mut vcx, |s, cx| s.open_schedules(cx));
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, Some(ManagementView::Schedules));
        assert!(!s.schedule_form_open);
    });

    let draft = ScheduleFormDraft {
        title: "Nightly QA Sweep".into(),
        prompt: "Run full integration check".into(),
        interval_minutes: "15".into(),
        ..Default::default()
    };
    let req = build_upsert_request(&draft, Some("proj-atlas"), None).expect("valid upsert");

    session.update(&mut vcx, |s, cx| {
        s.set_schedule_form_open(true, cx);
        s.upsert_scheduled_task(req, "Schedule created", true, cx);
    });
    pump_until("create schedule", &rt, &session, &vcx, |s| {
        s.snapshot
            .scheduled_tasks
            .values()
            .any(|t| t.title == "Nightly QA Sweep")
            && !s.schedule_form_open
            && s.schedule_busy_ids.is_empty()
    });

    let task = session.read_with(&vcx, |s, _| {
        let task = s
            .snapshot
            .scheduled_tasks
            .values()
            .find(|t| t.title == "Nightly QA Sweep")
            .cloned()
            .expect("created schedule synced into snapshot");
        assert_eq!(s.selected_schedule_id.as_deref(), Some(task.id.as_str()));
        assert!(task.enabled);
        task
    });

    session.update(&mut vcx, |s, cx| s.toggle_scheduled_task_enabled(&task, cx));
    pump_until("pause schedule", &rt, &session, &vcx, |s| {
        s.snapshot
            .scheduled_tasks
            .get(&task.id)
            .is_some_and(|t| !t.enabled)
            && s.schedule_busy_ids.is_empty()
    });

    let paused_task = session.read_with(&vcx, |s, _| {
        s.snapshot.scheduled_tasks.get(&task.id).cloned().unwrap()
    });
    session.update(&mut vcx, |s, cx| {
        s.toggle_scheduled_task_enabled(&paused_task, cx)
    });
    pump_until("resume schedule", &rt, &session, &vcx, |s| {
        s.snapshot
            .scheduled_tasks
            .get(&task.id)
            .is_some_and(|t| t.enabled)
            && s.schedule_busy_ids.is_empty()
    });

    session.update(&mut vcx, |s, cx| {
        s.run_scheduled_task_now(task.id.clone(), cx)
    });
    pump_until("run schedule now", &rt, &session, &vcx, |s| {
        s.snapshot
            .scheduled_tasks
            .get(&task.id)
            .is_some_and(|t| t.run_count == 1 && t.last_run_at_ms.is_some())
            && s.schedule_busy_ids.is_empty()
    });

    // Portrait layout renders detail, form, and list cleanly without panics.
    vcx.simulate_resize(size(px(480.0), px(900.0)));
    vcx.run_until_parked();
    session.update(&mut vcx, |s, cx| s.set_schedule_form_open(true, cx));
    vcx.run_until_parked();
    session.update(&mut vcx, |s, cx| {
        s.set_schedule_form_open(false, cx);
        s.selected_schedule_id = None;
        cx.notify();
    });
    vcx.run_until_parked();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();

    // Command palette: Open Schedules, New Schedule, and selecting an existing schedule.
    session.update(&mut vcx, |s, cx| {
        s.open_management(None, cx);
        s.toggle_command_palette(cx);
    });
    vcx.run_until_parked();
    let focus_palette = |vcx: &mut VisualTestContext| {
        vcx.update(|window, cx| {
            let input = input_for(
                "command-palette-search",
                TextInputConfig::single_line("Search threads, agents, PRs, or commands…"),
                cx,
            );
            input.update(cx, |i, cx| i.focus(window, cx));
        });
        vcx.run_until_parked();
    };
    focus_palette(&mut vcx);
    vcx.simulate_input("open schedules");
    pump_until("palette search open schedules", &rt, &session, &vcx, |s| {
        s.command_palette_query == "open schedules" && !s.palette_search_loading
    });
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, Some(ManagementView::Schedules));
        assert!(!s.schedule_form_open);
    });

    session.update(&mut vcx, |s, cx| s.toggle_command_palette(cx));
    vcx.run_until_parked();
    focus_palette(&mut vcx);
    vcx.simulate_input("new schedule");
    pump_until("palette search new schedule", &rt, &session, &vcx, |s| {
        s.command_palette_query == "new schedule" && !s.palette_search_loading
    });
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, Some(ManagementView::Schedules));
        assert!(s.schedule_form_open);
    });

    session.update(&mut vcx, |s, cx| {
        s.open_management(None, cx);
        s.toggle_command_palette(cx);
    });
    vcx.run_until_parked();
    focus_palette(&mut vcx);
    vcx.simulate_input("Nightly QA Sweep");
    pump_until("palette search task", &rt, &session, &vcx, |s| {
        s.command_palette_query == "Nightly QA Sweep" && !s.palette_search_loading
    });
    vcx.simulate_keystrokes("enter");
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_management, Some(ManagementView::Schedules));
        assert_eq!(s.selected_schedule_id.as_deref(), Some(task.id.as_str()));
    });

    // Navigating via last_run_mission_id switches back to the mission thread.
    session.update(&mut vcx, |s, cx| {
        if let Some(t) =
            Arc::make_mut(&mut Arc::make_mut(&mut s.snapshot).scheduled_tasks).get_mut(&task.id)
        {
            t.last_run_mission_id = Some(MISSION_LIVE.to_owned());
            t.last_error = Some("Transient rate limit".to_owned());
        }
        cx.notify();
    });
    vcx.run_until_parked();
    session.update(&mut vcx, |s, cx| {
        let mid = s
            .snapshot
            .scheduled_tasks
            .get(&task.id)
            .and_then(|t| t.last_run_mission_id.clone())
            .expect("last_run_mission_id present");
        s.select_mission(mid, cx);
    });
    vcx.run_until_parked();
    session.read_with(&vcx, |s, _| {
        assert_eq!(s.active_mission_id, MISSION_LIVE);
        assert_eq!(s.active_management, None);
    });

    // Deleting removes the schedule from snapshot and clears selection.
    session.update(&mut vcx, |s, cx| {
        s.select_schedule(task.id.clone(), cx);
        s.delete_scheduled_task(task.id.clone(), cx);
    });
    pump_until("delete schedule", &rt, &session, &vcx, |s| {
        !s.snapshot.scheduled_tasks.contains_key(&task.id)
            && s.selected_schedule_id.is_none()
            && s.schedule_busy_ids.is_empty()
    });
}

#[gpui::test]
fn idle_schedules_view_has_zero_next_frame_callbacks(cx: &mut TestAppContext) {
    let rt = test_rt();
    let connected = rt
        .block_on(connect(BackendMode::Shadow))
        .expect("shadow connects");
    let store = AkortStore::with_storage(
        connected.client.clone(),
        device_scope(),
        Arc::new(MemoryDeviceStorage::new()),
    );
    cx.update(register_keybindings);
    let session = cx.new(|cx| {
        let mut s =
            DesktopSession::new(rt.clone(), store, None, "Shadow", String::new(), false, cx);
        s.projects_loaded = true;
        s
    });
    let (root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();

    session.update(&mut vcx, |s, cx| {
        s.open_management(Some(ManagementView::Schedules), cx);
        let tasks = Arc::make_mut(&mut Arc::make_mut(&mut s.snapshot).scheduled_tasks);
        tasks.insert(
            "sched-idle".into(),
            v1::ScheduledTask {
                id: "sched-idle".into(),
                project_id: "proj-atlas".into(),
                title: "Idle Check".into(),
                prompt: "Check status".into(),
                trigger: Some(v1::ScheduledTaskTrigger {
                    kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                        v1::IntervalTrigger { every_ms: 900_000 },
                    )),
                }),
                enabled: true,
                next_run_at_ms: Some(1_797_847_200_000),
                ..Default::default()
            },
        );
        s.selected_schedule_id = Some("sched-idle".into());
        cx.notify();
    });
    vcx.run_until_parked();

    let settled = root.read_with(&vcx, |r, _| r.render_count());
    assert!(settled >= 1);
    for _ in 0..10 {
        let scheduled = vcx.update(|window, cx| window.simulate_next_frame(cx));
        assert_eq!(
            scheduled, 0,
            "idle Schedules view must schedule zero frame callbacks"
        );
        vcx.executor().advance_clock(Duration::from_millis(500));
        vcx.run_until_parked();
    }
    assert_eq!(
        root.read_with(&vcx, |r, _| r.render_count()),
        settled,
        "idle Schedules view must not emit continuous repaints"
    );

    session.update(&mut vcx, |s, cx| s.set_schedule_form_open(true, cx));
    vcx.run_until_parked();
    let form_settled = root.read_with(&vcx, |r, _| r.render_count());
    for _ in 0..10 {
        let scheduled = vcx.update(|window, cx| window.simulate_next_frame(cx));
        assert_eq!(
            scheduled, 0,
            "idle New Schedule form must schedule zero frame callbacks"
        );
        vcx.executor().advance_clock(Duration::from_millis(500));
        vcx.run_until_parked();
    }
    assert_eq!(
        root.read_with(&vcx, |r, _| r.render_count()),
        form_settled,
        "idle New Schedule form must not emit continuous repaints"
    );
}

#[derive(Default)]
struct ScheduleInterceptControl {
    reject_upsert_reason: Mutex<Option<String>>,
    hold_upsert: Mutex<Option<Arc<Notify>>>,
    upsert_started: Notify,
    upsert_calls: AtomicUsize,
    list_calls: AtomicUsize,
}

struct ScheduleInterceptClient {
    inner: Arc<dyn AkortClient>,
    ctrl: Arc<ScheduleInterceptControl>,
}

macro_rules! forward_schedule_client {
    ($( $method:ident ( $req:ident ) -> $resp:ident ; )*) => {
        impl AkortClient for ScheduleInterceptClient {
            $(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.inner.$method(request)
                }
            )*

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }

            fn fetch_artifact(&self, request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                self.inner.fetch_artifact(request)
            }

            fn list_scheduled_tasks(
                &self,
                request: v1::ListScheduledTasksRequest,
            ) -> Rpc<v1::ListScheduledTasksResponse> {
                self.ctrl.list_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.list_scheduled_tasks(request)
            }

            fn upsert_scheduled_task(
                &self,
                request: v1::UpsertScheduledTaskRequest,
            ) -> Rpc<v1::Receipt> {
                self.ctrl.upsert_calls.fetch_add(1, Ordering::SeqCst);
                let reject = self.ctrl.reject_upsert_reason.lock().clone();
                let gate = self.ctrl.hold_upsert.lock().clone();
                let ctrl = self.ctrl.clone();
                let inner = self.inner.clone();
                Box::pin(async move {
                    ctrl.upsert_started.notify_waiters();
                    if let Some(notify) = gate {
                        notify.notified().await;
                    }
                    if let Some(reason) = reject {
                        return Ok(v1::Receipt {
                            phase: Some(v1::ReceiptPhase::Rejected as i32),
                            issue: Some(v1::Issue {
                                code: Some(v1::IssueCode::InvalidArgument as i32),
                                provider: Some(v1::ProviderError {
                                    reason_code: reason,
                                    ..Default::default()
                                }),
                                ..Default::default()
                            }),
                            ..Default::default()
                        });
                    }
                    inner.upsert_scheduled_task(request).await
                })
            }

            fn delete_scheduled_task(
                &self,
                request: v1::DeleteScheduledTaskRequest,
            ) -> Rpc<v1::Receipt> {
                self.inner.delete_scheduled_task(request)
            }

            fn run_scheduled_task_now(
                &self,
                request: v1::RunScheduledTaskNowRequest,
            ) -> Rpc<v1::Receipt> {
                self.inner.run_scheduled_task_now(request)
            }

            fn shutdown(&self) {
                self.inner.shutdown();
            }
        }
    };
}

forward_schedule_client! {
    list_projects(ListProjectsRequest) -> ListProjectsResponse; list_imports(ListImportsRequest) -> ListImportsResponse; list_import_items(ListImportItemsRequest) -> ListImportItemsResponse; list_missions(ListMissionsRequest) -> ListMissionsResponse; list_waves(ListWavesRequest) -> ListWavesResponse;
    list_transcript(ListTranscriptRequest) -> ListTranscriptResponse; list_markers(ListMarkersRequest) -> ListMarkersResponse; list_queue(ListQueueRequest) -> ListQueueResponse; list_stages(ListStagesRequest) -> ListStagesResponse; list_checks(ListChecksRequest) -> ListChecksResponse;
    list_todos(ListTodosRequest) -> ListTodosResponse; list_requests(ListRequestsRequest) -> ListRequestsResponse; list_blockers(ListBlockersRequest) -> ListBlockersResponse; list_thread_read_grants(ListThreadReadGrantsRequest) -> ListThreadReadGrantsResponse; get_receipt(ReceiptQuery) -> ReceiptLookup;
    create_project(CreateProjectRequest) -> Receipt; preview_import(PreviewImportRequest) -> Receipt; stage_import(StageImportRequest) -> Receipt; commit_import(CommitImportRequest) -> Receipt; cancel_import(CancelImportRequest) -> Receipt;
    remove_import(RemoveImportRequest) -> Receipt; create_mission(CreateMissionRequest) -> Receipt; archive_mission(ArchiveMissionRequest) -> Receipt; send(SendRequest) -> Receipt; queue(QueueRequest) -> Receipt;
    edit_queue(EditQueueRequest) -> Receipt; steer(SteerRequest) -> Receipt; answer_request(AnswerRequestRequest) -> Receipt; update_stage(UpdateStageRequest) -> Receipt; update_todo(UpdateTodoRequest) -> Receipt;
    ask_parent(AskParentRequest) -> Receipt; escalate(EscalateRequest) -> Receipt; set_permissions(SetPermissionsRequest) -> Receipt; create_thread_read_grant(CreateThreadReadGrantRequest) -> Receipt; revoke_thread_read_grant(RevokeThreadReadGrantRequest) -> Receipt;
    list_subtree(ListSubtreeRequest) -> ListSubtreeResponse; list_ancestors(ListAncestorsRequest) -> ListAncestorsResponse; list_folded_milestones(ListFoldedMilestonesRequest) -> ListFoldedMilestonesResponse; list_wave_members(ListWaveMembersRequest) -> ListWaveMembersResponse; list_watchers(ListWatchersRequest) -> ListWatchersResponse;
    list_watcher_runs(ListWatcherRunsRequest) -> ListWatcherRunsResponse; list_processes(ListProcessesRequest) -> ListProcessesResponse; list_logs(ListLogsRequest) -> ListLogsResponse; spawn(SpawnRequest) -> Receipt; stop_agent(StopAgentRequest) -> Receipt;
    stop_subtree(StopSubtreeRequest) -> Receipt; stop_all(StopAllRequest) -> Receipt; resume_agent(ResumeAgentRequest) -> Receipt; restart_agent(RestartAgentRequest) -> Receipt; pause_tree(PauseTreeRequest) -> Receipt;
    resume_tree(ResumeTreeRequest) -> Receipt; set_watcher(SetWatcherRequest) -> Receipt; kill_process(KillProcessRequest) -> Receipt; open_wave(OpenWaveRequest) -> Receipt; seal_wave(SealWaveRequest) -> Receipt;
    notify_watcher_parent(NotifyWatcherParentRequest) -> Receipt; list_recovery_batches(ListRecoveryBatchesRequest) -> ListRecoveryBatchesResponse; list_recovery_leads(ListRecoveryLeadsRequest) -> ListRecoveryLeadsResponse; resume_all(ResumeAllRequest) -> ResumeAllResponse; list_recovery_outcomes(ListRecoveryOutcomesRequest) -> ResumeAllResponse;
    list_nodes(ListNodesRequest) -> ListNodesResponse; list_edges(ListEdgesRequest) -> ListEdgesResponse; list_delta(ListDeltaRequest) -> ListDeltaResponse; list_findings(ListFindingsRequest) -> ListFindingsResponse; list_milestones(ListMilestonesRequest) -> ListMilestonesResponse;
    list_milestone_range(ListMilestoneRangeRequest) -> ListMilestoneRangeResponse; list_file_locks(ListFileLocksRequest) -> ListFileLocksResponse; list_contracts(ListContractsRequest) -> ListContractsResponse; list_landing_stages(ListLandingStagesRequest) -> ListLandingStagesResponse; get_lane_gate(Target) -> LaneGate;
    lane_inspect(Target) -> LaneInspection; get_scope(Target) -> LeadScope; check_scope_criteria(Target) -> ScopeCriteriaReport; edit_node(EditNodeRequest) -> Receipt; review_delta(ReviewDeltaRequest) -> Receipt;
    run_ready(RunReadyRequest) -> Receipt; grant_files(GrantFilesRequest) -> Receipt; release_files(ReleaseFilesRequest) -> Receipt; publish_contract(PublishContractRequest) -> Receipt; plan_verify_lane(PlanVerifyLaneRequest) -> Receipt;
    review_submit(ReviewSubmitRequest) -> Receipt; triage_finding(TriageFindingRequest) -> Receipt; update_finding(UpdateFindingRequest) -> Receipt; mark_done(MarkDoneRequest) -> Receipt; land_lane(LandLaneRequest) -> Receipt;
    retry_landing(RetryLandingRequest) -> Receipt; compact_plan(CompactPlanRequest) -> Receipt; update_scope(UpdateScopeRequest) -> Receipt; adopt_agent(AdoptAgentRequest) -> Receipt; attach_design(AttachDesignRequest) -> Receipt;
    get_design_gate(Target) -> DesignGate; approve_design(ApproveDesignRequest) -> Receipt; revise_design(ReviseDesignRequest) -> Receipt; waive_design_gate(WaiveDesignGateRequest) -> Receipt; list_prs(ListPrsRequest) -> ListPrsResponse;
    list_pr_checks(ListPrChecksRequest) -> ListPrChecksResponse; list_threads(ListThreadsRequest) -> ListThreadsResponse; list_changes(ListChangesRequest) -> ListChangesResponse; list_hunks(ListHunksRequest) -> ListHunksResponse; list_artifacts(ListArtifactsRequest) -> ListArtifactsResponse;
    list_chunks(ListChunksRequest) -> ListChunksResponse; list_review_guide(ListReviewGuideRequest) -> ListReviewGuideResponse; link_pr(LinkPrRequest) -> Receipt; unlink_pr(UnlinkPrRequest) -> Receipt; watch_pr(WatchPrRequest) -> Receipt;
    generate_guide(GenerateGuideRequest) -> Receipt; approve_pr(ApprovePrRequest) -> Receipt; withdraw_merge(WithdrawMergeRequest) -> Receipt; reply(ReplyRequest) -> Receipt; resolve_thread(ResolveThreadRequest) -> Receipt;
    stage_batch(StageBatchRequest) -> Receipt; list_harnesses(ListHarnessesRequest) -> ListHarnessesResponse; list_models(ListModelsRequest) -> ListModelsResponse; list_pools(ListPoolsRequest) -> ListPoolsResponse; list_accounts(ListAccountsRequest) -> ListAccountsResponse;
    list_pins(ListPinsRequest) -> ListPinsResponse; list_quotas(ListQuotasRequest) -> ListQuotasResponse; list_usage(ListUsageRequest) -> ListUsageResponse; get_mission_roi_summary(Target) -> MissionRoiSummary; list_capabilities(ListCapabilitiesRequest) -> ListCapabilitiesResponse;
    list_policies(ListPoliciesRequest) -> ListPoliciesResponse; list_fallback_entries(ListFallbackEntriesRequest) -> ListFallbackEntriesResponse; list_route_history(ListRouteHistoryRequest) -> ListRouteHistoryResponse; list_roles(ListRolesRequest) -> ListRolesResponse; list_mcp_servers(ListMcpServersRequest) -> ListMcpServersResponse;
    register_harness(RegisterHarnessRequest) -> Receipt; discover_models(DiscoverModelsRequest) -> Receipt; connect_account(ConnectAccountRequest) -> Receipt; set_fallback_policy(SetFallbackPolicyRequest) -> Receipt; failback(FailbackRequest) -> Receipt;
    update_role(UpdateRoleRequest) -> Receipt; set_mcp_server(SetMcpServerRequest) -> Receipt; set_account_status(SetAccountStatusRequest) -> Receipt; set_agent_route(SetAgentRouteRequest) -> Receipt; get_model_approval_policy(GetModelApprovalPolicyRequest) -> ModelApprovalPolicy;
    set_model_approval_policy(SetModelApprovalPolicyRequest) -> Receipt; approve_model(ApproveModelRequest) -> Receipt; deny_model(DenyModelRequest) -> Receipt; list_account_sources(ListAccountSourcesRequest) -> ListAccountSourcesResponse; add_account_source(AddAccountSourceRequest) -> Receipt;
    update_account_source(UpdateAccountSourceRequest) -> Receipt; remove_account_source(RemoveAccountSourceRequest) -> Receipt; reorder_account_sources(ReorderAccountSourcesRequest) -> Receipt; list_environments(ListEnvironmentsRequest) -> ListEnvironmentsResponse; list_routes(ListRoutesRequest) -> ListRoutesResponse;
    list_devices(ListDevicesRequest) -> ListDevicesResponse; list_leases(ListLeasesRequest) -> ListLeasesResponse; list_waiters(ListWaitersRequest) -> ListWaitersResponse; list_host_receipts(ListHostReceiptsRequest) -> ListHostReceiptsResponse; list_handoffs(ListHandoffsRequest) -> ListHandoffsResponse;
    begin_pairing(BeginPairingRequest) -> Receipt; pair_device(PairDeviceRequest) -> Receipt; revoke_device(RevokeDeviceRequest) -> Receipt; link_environment(LinkEnvironmentRequest) -> Receipt; unlink_environment(UnlinkEnvironmentRequest) -> Receipt;
    dispatch_branch(DispatchBranchRequest) -> Receipt; handoff_mission(HandoffMissionRequest) -> Receipt; prepare_transfer(PrepareTransferRequest) -> Receipt; deliver_peer_message(DeliverPeerMessageRequest) -> Receipt; acquire_lease(AcquireLeaseRequest) -> Receipt;
    release_lease(ReleaseLeaseRequest) -> Receipt; cancel_wait(CancelWaitRequest) -> Receipt; force_release(ForceReleaseRequest) -> Receipt; declare_resource(DeclareResourceRequest) -> Receipt; search(SearchRequest) -> SearchResponse;
    list_tab_bindings(ListTabBindingsRequest) -> ListTabBindingsResponse; bind_tab(BindTabRequest) -> Receipt; unbind_tab(UnbindTabRequest) -> Receipt; invoke_browser_tool(BrowserToolRequest) -> BrowserToolResponse; mint_bridge_token(MintBridgeTokenRequest) -> MintBridgeTokenResponse;
    revoke_bridge_token(RevokeBridgeTokenRequest) -> Receipt; get_update_status(GetUpdateStatusRequest) -> UpdateStatus; check_for_update(CheckForUpdateRequest) -> Receipt; stage_update(StageUpdateRequest) -> Receipt; apply_update(ApplyUpdateRequest) -> Receipt;
    cancel_update(CancelUpdateRequest) -> Receipt; set_update_policy(SetUpdatePolicyRequest) -> Receipt;
}

fn open_intercept_root(
    cx: &mut TestAppContext,
) -> (
    Arc<tokio::runtime::Runtime>,
    Arc<ScheduleInterceptControl>,
    Entity<DesktopSession>,
    Entity<RootView>,
    VisualTestContext,
) {
    let (rt, ctrl) = (test_rt(), Arc::new(ScheduleInterceptControl::default()));
    let (store, controls, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let client: Arc<dyn AkortClient> = Arc::new(ScheduleInterceptClient {
            inner: connected.client.clone(),
            ctrl: ctrl.clone(),
        });
        let store =
            AkortStore::with_storage(client, device_scope(), Arc::new(MemoryDeviceStorage::new()));
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, connected.shadow.clone(), mission_id)
    });
    let (session, root, vcx) = mount_session_root(cx, rt.clone(), store, controls, mission_id);
    (rt, ctrl, session, root, vcx)
}

#[gpui::test]
fn rejected_submission_preserves_draft_and_surfaces_error(cx: &mut TestAppContext) {
    let (rt, ctrl, session, _root, mut vcx) = open_intercept_root(cx);
    *ctrl.reject_upsert_reason.lock() = Some("invalid timezone Mars/Olympus".into());

    session.update(&mut vcx, |s, cx| s.open_new_schedule_form(cx));
    vcx.run_until_parked();

    session.update(&mut vcx, |s, cx| {
        s.mutate_schedule_draft(|d| d.trigger_kind = TriggerKindChoice::Cron, cx);
    });
    vcx.run_until_parked();

    let (title_in, cron_in, prompt_in) = session.update(&mut vcx, |s, cx| {
        (
            schedule_field_input(&s.schedule_form_draft, 0, cx),
            schedule_field_input(&s.schedule_form_draft, 4, cx),
            schedule_field_input(&s.schedule_form_draft, 6, cx),
        )
    });
    let type_into = |vcx: &mut VisualTestContext,
                     inp: &Entity<akort_gpui::text_input::TextInput>,
                     text: &str| {
        vcx.update(|window, cx| inp.update(cx, |i, cx| i.focus(window, cx)));
        vcx.simulate_input(text);
    };
    type_into(&mut vcx, &title_in, "Morning Cron Sweep");
    type_into(&mut vcx, &cron_in, "0 9 * * 1-5");
    type_into(&mut vcx, &prompt_in, "Run full nightly digest");
    vcx.run_until_parked();

    session.update(&mut vcx, submit_schedule_form);
    pump_until("rejected upsert settles", &rt, &session, &vcx, |s| {
        s.schedule_busy_ids.is_empty() && s.schedule_form_error.is_some()
    });

    session.read_with(&vcx, |s, cx| {
        assert!(s.schedule_form_open, "form must stay open on rejection");
        assert_eq!(s.schedule_form_draft.title, "Morning Cron Sweep");
        assert_eq!(s.schedule_form_draft.trigger_kind, TriggerKindChoice::Cron);
        assert_eq!(s.schedule_form_draft.cron_expression, "0 9 * * 1-5");
        assert_eq!(s.schedule_form_draft.prompt, "Run full nightly digest");
        assert!(
            s.schedule_form_error
                .as_deref()
                .is_some_and(|e| e.contains("invalid timezone Mars/Olympus")),
            "inline form error should surface rejection reason: {:?}",
            s.schedule_form_error
        );
        assert_eq!(title_in.read(cx).text(), "Morning Cron Sweep");
        assert_eq!(cron_in.read(cx).text(), "0 9 * * 1-5");
        assert_eq!(prompt_in.read(cx).text(), "Run full nightly digest");
    });

    // Accepting a retry clears the draft, resets inputs, and closes the form.
    *ctrl.reject_upsert_reason.lock() = None;
    session.update(&mut vcx, submit_schedule_form);
    pump_until("accepted retry resets draft", &rt, &session, &vcx, |s| {
        s.schedule_busy_ids.is_empty() && !s.schedule_form_open
    });
    session.read_with(&vcx, |s, cx| {
        assert!(s.schedule_form_draft.title.is_empty());
        assert!(s.schedule_form_draft.prompt.is_empty());
        assert!(s.schedule_form_error.is_none());
        assert!(title_in.read(cx).text().is_empty());
        assert!(prompt_in.read(cx).text().is_empty());
        assert!(
            s.snapshot
                .scheduled_tasks
                .values()
                .any(|t| t.title == "Morning Cron Sweep")
        );
    });
}

#[gpui::test]
fn overlapping_duplicate_submission_blocked_and_live_interest_skips_list_rpc(
    cx: &mut TestAppContext,
) {
    let (rt, ctrl, session, _root, mut vcx) = open_intercept_root(cx);
    let baseline_lists = ctrl.list_calls.load(Ordering::SeqCst);

    session.update(&mut vcx, |s, cx| {
        assert!(s.scheduled_tasks_live_synced());
        s.open_schedules(cx);
        s.open_new_schedule_form(cx);
    });
    vcx.run_until_parked();
    assert_eq!(
        ctrl.list_calls.load(Ordering::SeqCst),
        baseline_lists,
        "live interest skips list RPC on open"
    );

    let gate = Arc::new(Notify::new());
    *ctrl.hold_upsert.lock() = Some(gate.clone());

    session.update(&mut vcx, |s, cx| {
        s.mutate_schedule_draft(
            |d| {
                d.title = "Single Flight Task".into();
                d.prompt = "Verify deduplication".into();
            },
            cx,
        );
        submit_schedule_form(s, cx);
        submit_schedule_form(s, cx);
    });
    vcx.run_until_parked();
    rt.block_on(tokio::task::yield_now());

    session.update(&mut vcx, |s, cx| {
        assert!(s.schedule_busy_ids.contains(SCHEDULE_CREATE_BUSY_KEY));
        submit_schedule_form(s, cx);
    });
    vcx.run_until_parked();
    gate.notify_one();
    pump_until("single flight upsert completes", &rt, &session, &vcx, |s| {
        s.schedule_busy_ids.is_empty() && !s.schedule_form_open
    });

    assert_eq!(
        ctrl.upsert_calls.load(Ordering::SeqCst),
        1,
        "overlapping submissions must issue one RPC"
    );
    assert_eq!(
        ctrl.list_calls.load(Ordering::SeqCst),
        baseline_lists,
        "live interest skips list RPC after upsert"
    );
}

#[gpui::test]
fn two_independent_app_contexts_isolate_schedule_drafts(
    cx1: &mut TestAppContext,
    cx2: &mut TestAppContext,
) {
    let (_rt1, session1, _root1, mut vcx1) = open_shadow_root(cx1);
    let (_rt2, session2, _root2, mut vcx2) = open_shadow_root(cx2);

    session1.update(&mut vcx1, |s, cx| s.open_new_schedule_form(cx));
    session2.update(&mut vcx2, |s, cx| s.open_new_schedule_form(cx));
    vcx1.run_until_parked();
    vcx2.run_until_parked();

    let title1 = session1.update(&mut vcx1, |s, cx| {
        schedule_field_input(&s.schedule_form_draft, 0, cx)
    });
    let title2 = session2.update(&mut vcx2, |s, cx| {
        schedule_field_input(&s.schedule_form_draft, 0, cx)
    });

    vcx1.update(|window, cx| title1.update(cx, |i, cx| i.focus(window, cx)));
    vcx1.simulate_input("Session One Draft");
    session1.update(&mut vcx1, |s, cx| {
        s.mutate_schedule_draft(
            |d| {
                d.prompt = "Only in app 1".into();
                d.trigger_kind = TriggerKindChoice::Cron;
            },
            cx,
        );
    });
    vcx1.run_until_parked();

    session2.read_with(&vcx2, |s, cx| {
        assert!(s.schedule_form_draft.title.is_empty());
        assert!(s.schedule_form_draft.prompt.is_empty());
        assert_eq!(
            s.schedule_form_draft.trigger_kind,
            TriggerKindChoice::Interval
        );
        assert!(title2.read(cx).text().is_empty());
    });

    vcx2.update(|window, cx| title2.update(cx, |i, cx| i.focus(window, cx)));
    vcx2.simulate_input("Session Two Draft");
    vcx2.run_until_parked();

    session1.update(&mut vcx1, |s, cx| s.reset_schedule_form_draft(cx));
    vcx1.run_until_parked();

    session2.read_with(&vcx2, |s, cx| {
        assert_eq!(s.schedule_form_draft.title, "Session Two Draft");
        assert_eq!(title2.read(cx).text(), "Session Two Draft");
    });
}

#[gpui::test]
fn project_catalog_preserves_display_names_and_active_count_is_unified(cx: &mut TestAppContext) {
    let (_rt, session, _root, mut vcx) = open_shadow_root(cx);

    session.update(&mut vcx, |s, cx| {
        let atlas = v1::Project {
            r#ref: Some(v1::Ref {
                environment_id: ENV_LOCAL.into(),
                kind: "project".into(),
                id: "proj-atlas".into(),
                revision: 1,
            }),
            name: "Atlas Platform".into(),
            ..Default::default()
        };
        s.projects = vec![atlas.clone()];
        s.projects_loaded = true;
        let snap = Arc::make_mut(&mut s.snapshot);
        Arc::make_mut(&mut snap.projects).insert("proj-atlas".into(), atlas);
        Arc::make_mut(&mut snap.missions).insert(
            "m-ad-hoc".into(),
            v1::Mission {
                r#ref: Some(v1::Ref {
                    environment_id: ENV_LOCAL.into(),
                    kind: "mission".into(),
                    id: "m-ad-hoc".into(),
                    revision: 1,
                }),
                project_id: "proj-ad-hoc".into(),
                title: "Ad Hoc Mission".into(),
                ..Default::default()
            },
        );
        let tasks = Arc::make_mut(&mut snap.scheduled_tasks);
        tasks.clear();
        tasks.insert(
            "sched-failed-enabled".into(),
            v1::ScheduledTask {
                id: "sched-failed-enabled".into(),
                project_id: "proj-atlas".into(),
                title: "Enabled But Last Failed".into(),
                prompt: "Retry work".into(),
                enabled: true,
                last_run_status: Some(v1::ScheduledTaskRunStatus::Failed as i32),
                ..Default::default()
            },
        );
        tasks.insert(
            "sched-paused".into(),
            v1::ScheduledTask {
                id: "sched-paused".into(),
                project_id: "proj-ad-hoc".into(),
                title: "Paused Task".into(),
                prompt: "Idle".into(),
                enabled: false,
                ..Default::default()
            },
        );
        s.open_schedules(cx);
    });
    vcx.run_until_parked();

    session.read_with(&vcx, |s, _| {
        let (list, labels) = project_catalog(s);
        assert_eq!(
            labels.get("proj-atlas").map(String::as_str),
            Some("Atlas Platform"),
            "mission referencing proj-atlas must not overwrite catalog display name"
        );
        assert!(
            list.iter()
                .any(|(id, name)| id == "proj-atlas" && name == "Atlas Platform")
        );
        assert_eq!(
            labels.get("proj-ad-hoc").map(String::as_str),
            Some("proj-ad-hoc")
        );

        let failed_enabled = s
            .snapshot
            .scheduled_tasks
            .get("sched-failed-enabled")
            .expect("failed enabled task present");
        assert_eq!(schedule_status(failed_enabled), ScheduleStatus::Failed);
        assert_eq!(count_active_schedules(&s.snapshot.scheduled_tasks), 1);
    });
}
