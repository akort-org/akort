use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use akort_client::shadow::atlas::{ENV_LOCAL, MISSION_LIVE};
use akort_client::{AkortStore, BackendMode, MemoryDeviceStorage, connect, v1};
use akort_gpui::RootView;
use akort_gpui::session::{DesktopSession, ManagementView, SCHEDULE_CREATE_BUSY_KEY};
use akort_gpui::text_input::{TextInputConfig, input_for};
use akort_gpui::views::schedules::{
    build_upsert_request, form_errors, schedule_field_input, submit_schedule_form,
};
use akort_gpui::views::shortcuts::register_keybindings;
use akort_ui_session::schedule_form::{
    ScheduleField, ScheduleFormDraft, ScheduleStatus, TriggerKindChoice, count_active_schedules,
    format_run_count, format_timestamp_ms, format_trigger_summary, project_catalog,
    schedule_status,
};
use chrono::NaiveDateTime;
use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};
use tokio::sync::Notify;

use crate::schedules_support::*;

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
    draft.once_datetime = "2999-12-21 10:00".into();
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
        s.projects = Arc::new(vec![atlas.clone()]);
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
