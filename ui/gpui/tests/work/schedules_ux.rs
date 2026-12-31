//! Schedules: form checks that match the daemon, blocked actions, recorded outcomes and list failures.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use akort_client::v1::scheduled_task_trigger::Kind;
use akort_client::{ClientError, v1};
use akort_gpui::session::DesktopSession;
use akort_gpui::views::schedules::{build_upsert_request, form_errors, submit_schedule_form};
use akort_ui_session::schedule_form::{
    ScheduleField, ScheduleFormDraft, TriggerKindChoice, resume_blocked, run_blocked,
};
use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};

use crate::schedules_support::*;

const DAEMON_TITLE_LIMIT: usize = 200;
const DAEMON_PROMPT_LIMIT: usize = 32 * 1024;

fn draft(kind: TriggerKindChoice) -> ScheduleFormDraft {
    ScheduleFormDraft {
        title: "Triage".into(),
        prompt: "Go".into(),
        trigger_kind: kind,
        ..Default::default()
    }
}

fn fields(d: &ScheduleFormDraft) -> Vec<ScheduleField> {
    form_errors(d).into_iter().map(|(field, _)| field).collect()
}

fn task(id: &str, kind: Kind) -> v1::ScheduledTask {
    v1::ScheduledTask {
        id: id.into(),
        project_id: "proj-atlas".into(),
        title: "Nightly sweep".into(),
        prompt: "Audit diffs".into(),
        trigger: Some(v1::ScheduledTaskTrigger { kind: Some(kind) }),
        ..Default::default()
    }
}

fn once(run_at_ms: i64) -> Kind {
    Kind::Once(v1::OnceTrigger { run_at_ms })
}

fn interval() -> Kind {
    Kind::Interval(v1::IntervalTrigger { every_ms: 900_000 })
}

fn show_only(
    session: &Entity<DesktopSession>,
    vcx: &mut VisualTestContext,
    task: Option<v1::ScheduledTask>,
) {
    session.update(vcx, |s, cx| {
        let tasks = Arc::make_mut(&mut Arc::make_mut(&mut s.snapshot).scheduled_tasks);
        tasks.clear();
        s.selected_schedule_id = task.as_ref().map(|t| t.id.clone());
        tasks.extend(task.map(|t| (t.id.clone(), t)));
        s.open_schedules(cx);
    });
    vcx.run_until_parked();
}

fn click(vcx: &mut VisualTestContext, selector: &'static str) {
    let bounds = vcx.debug_bounds(selector).expect(selector);
    vcx.simulate_click(bounds.center(), Modifiers::default());
    vcx.run_until_parked();
}

#[test]
fn text_limits_are_counted_in_bytes_like_the_daemon() {
    let mut d = draft(TriggerKindChoice::Interval);
    d.title = "a".repeat(DAEMON_TITLE_LIMIT);
    d.prompt = "a".repeat(DAEMON_PROMPT_LIMIT);
    assert!(fields(&d).is_empty());

    d.title = "é".repeat(DAEMON_TITLE_LIMIT / 2 + 3);
    d.prompt.push('a');
    let errors = form_errors(&d);
    assert_eq!(
        errors,
        [
            (
                ScheduleField::Title,
                "Too long: remove at least 3 characters".to_owned()
            ),
            (
                ScheduleField::Prompt,
                "Too long: remove at least 1 character".to_owned()
            ),
        ]
    );
    assert!(build_upsert_request(&d, Some("p"), None).is_err());
}

#[test]
fn a_past_one_off_is_rejected() {
    let mut d = draft(TriggerKindChoice::Once);
    d.once_datetime = "2001-01-01 09:00".into();
    assert_eq!(fields(&d), [ScheduleField::Once]);
    d.once_datetime = "2999-01-01 09:00".into();
    assert!(fields(&d).is_empty());
}

#[test]
fn unknown_timezones_are_reported_beside_other_trigger_problems() {
    for kind in [TriggerKindChoice::FixedTime, TriggerKindChoice::Cron] {
        let mut d = draft(kind);
        d.cron_expression = "0 9 * * *".into();
        for known in ["", "UTC", "local", "America/New_York"] {
            d.timezone = known.into();
            assert!(fields(&d).is_empty(), "{kind:?} {known}");
        }
        d.timezone = "Mars/Olympus".into();
        assert_eq!(fields(&d), [ScheduleField::Timezone]);
        d.fixed_time = "9".into();
        d.cron_expression = "0 9".into();
        assert_eq!(fields(&d).len(), 2, "both problems show for {kind:?}");
    }
    let mut d = draft(TriggerKindChoice::Interval);
    d.timezone = "Mars/Olympus".into();
    assert!(fields(&d).is_empty(), "an interval has no timezone");
}

#[test]
fn cron_expressions_that_never_run_or_run_too_long_are_rejected() {
    let mut d = draft(TriggerKindChoice::Cron);
    for (expression, ok) in [
        ("0 0 29 2 *", true),
        ("0 0 31 2 *", false),
        ("0 0 31 2 1", true),
        ("0 0 * * 7", true),
        ("0 0 */31 2 *", true),
    ] {
        d.cron_expression = expression.into();
        assert_eq!(fields(&d).is_empty(), ok, "{expression}");
    }
    let minutes: Vec<_> = (0..60).map(|m| m.to_string()).collect();
    d.cron_expression = format!("{} * * * *", minutes.join(","));
    assert_eq!(fields(&d), [ScheduleField::Cron]);

    let mut d = draft(TriggerKindChoice::Interval);
    d.interval_minutes = (u64::MAX / 60_000).to_string();
    assert_eq!(fields(&d), [ScheduleField::Interval]);
}

#[test]
fn completed_and_missed_schedules_say_why_they_cannot_start() {
    let mut done = task("done", once(1_000));
    done.run_count = 1;
    assert!(run_blocked(&done).is_some());
    assert!(resume_blocked(&done, 2_000).is_some());

    let missed = task("missed", once(1_000));
    assert_eq!(run_blocked(&missed), None, "the daemon still runs it now");
    assert!(resume_blocked(&missed, 2_000).is_some());
    assert_eq!(resume_blocked(&missed, 500), None);

    let mut capped = task("capped", interval());
    capped.max_iterations = Some(2);
    capped.run_count = 1;
    assert_eq!(resume_blocked(&capped, 0), None);
    capped.run_count = 2;
    assert!(run_blocked(&capped).is_some() && resume_blocked(&capped, 0).is_some());
}

#[gpui::test]
fn field_errors_survive_edits_after_a_failed_submit(cx: &mut TestAppContext) {
    let (_rt, ctrl, session, _root, mut vcx) = open_intercept_root(cx);
    session.update(&mut vcx, |s, cx| s.open_new_schedule_form(cx));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("schedule-error-Title").is_none());

    session.update(&mut vcx, submit_schedule_form);
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("schedule-error-Title").is_some());
    assert!(vcx.debug_bounds("schedule-error-Prompt").is_some());

    session.update(&mut vcx, |s, cx| {
        s.mutate_schedule_draft(|d| d.title = "Triage".into(), cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("schedule-error-Title").is_none());
    assert!(
        vcx.debug_bounds("schedule-error-Prompt").is_some(),
        "fixing one field must not hide the others"
    );
    assert_eq!(ctrl.upsert_calls.load(Ordering::SeqCst), 0);

    session.update(&mut vcx, |s, cx| {
        s.set_schedule_form_open(false, cx);
        s.set_schedule_form_open(true, cx);
    });
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("schedule-error-Prompt").is_none());
}

#[gpui::test]
fn a_thread_from_another_project_is_caught_before_submitting(cx: &mut TestAppContext) {
    let (rt, ctrl, session, _root, mut vcx) = open_intercept_root(cx);
    session.update(&mut vcx, |s, cx| {
        s.open_new_schedule_form(cx);
        s.mutate_schedule_draft(
            |d| {
                *d = draft(TriggerKindChoice::Interval);
                d.bind_current_thread = true;
                d.project_id = "proj-beacon".into();
            },
            cx,
        );
        submit_schedule_form(s, cx);
        assert!(s.schedule_busy_ids.is_empty());
        s.mutate_schedule_draft(|d| d.bind_current_thread = false, cx);
        submit_schedule_form(s, cx);
        assert!(!s.schedule_busy_ids.is_empty());
    });
    pump_until("create", &rt, &session, &vcx, |s| {
        s.schedule_busy_ids.is_empty()
    });
    assert_eq!(ctrl.upsert_calls.load(Ordering::SeqCst), 1);
}

#[gpui::test]
fn a_completed_schedule_offers_neither_run_nor_resume(cx: &mut TestAppContext) {
    let (_rt, ctrl, session, _root, mut vcx) = open_intercept_root(cx);
    let mut done = task("sched-done", once(1_000));
    done.run_count = 1;
    show_only(&session, &mut vcx, Some(done));

    assert!(vcx.debug_bounds("schedule-run-btn").is_none());
    click(&mut vcx, "schedule-run-blocked");
    click(&mut vcx, "schedule-toggle-btn");
    click(&mut vcx, "schedule-row-switch-sched-done");
    session.read_with(&vcx, |s, _| assert!(s.schedule_busy_ids.is_empty()));
    assert_eq!(ctrl.run_calls.load(Ordering::SeqCst), 0);
    assert_eq!(ctrl.upsert_calls.load(Ordering::SeqCst), 0);
}

#[gpui::test]
fn deleting_waits_for_confirmation(cx: &mut TestAppContext) {
    let (_rt, _ctrl, session, _root, mut vcx) = open_intercept_root(cx);
    show_only(&session, &mut vcx, Some(task("sched-del", interval())));
    let busy = |vcx: &VisualTestContext| {
        session.read_with(vcx, |s, _| s.schedule_busy_ids.contains("sched-del"))
    };

    click(&mut vcx, "schedule-delete-btn");
    assert!(!busy(&vcx), "the first click only asks");
    click(&mut vcx, "schedule-delete-keep");
    assert!(vcx.debug_bounds("schedule-delete-confirm").is_none());

    click(&mut vcx, "schedule-delete-btn");
    click(&mut vcx, "schedule-delete-confirm");
    assert!(busy(&vcx), "confirming sends the delete");
}

#[gpui::test]
fn run_now_reports_the_recorded_outcome(cx: &mut TestAppContext) {
    let (rt, ctrl, session, _root, mut vcx) = open_intercept_root(cx);
    let req = build_upsert_request(
        &draft(TriggerKindChoice::Interval),
        Some("proj-atlas"),
        None,
    )
    .expect("valid draft");
    session.update(&mut vcx, |s, cx| {
        s.upsert_scheduled_task(req, "Schedule created", true, cx);
    });
    pump_until("create", &rt, &session, &vcx, |s| {
        s.schedule_busy_ids.is_empty() && s.selected_schedule_id.is_some()
    });
    let id = session.read_with(&vcx, |s, _| s.selected_schedule_id.clone().unwrap());
    let run = |vcx: &mut VisualTestContext| {
        session.update(vcx, |s, cx| {
            s.clear_toasts_for_test();
            s.run_scheduled_task_now(id.clone(), cx);
        });
        pump_until("run", &rt, &session, vcx, |s| {
            s.schedule_busy_ids.is_empty()
        });
        session.read_with(vcx, |s, _| {
            s.toasts
                .iter()
                .map(|t| t.title.to_string())
                .collect::<Vec<_>>()
        })
    };

    assert_eq!(run(&mut vcx), ["Schedule run started"]);
    *ctrl.failed_dispatch.lock() = Some("no eligible route".into());
    assert_eq!(run(&mut vcx), ["“Triage” did not start: no eligible route"]);
    *ctrl.failed_dispatch.lock() = None;
    *ctrl.fail_list.lock() = Some(ClientError::Transport("offline".into()));
    let unknown = run(&mut vcx);
    assert!(
        unknown.len() == 1 && unknown[0].starts_with("Could not confirm that the run started"),
        "{unknown:?}"
    );
}

#[gpui::test]
fn a_failed_first_list_request_stays_visible_until_a_retry_succeeds(cx: &mut TestAppContext) {
    for error in [
        ClientError::Transport("offline".into()),
        ClientError::IncompatibleProtocol("schedules are not served".into()),
    ] {
        let (rt, ctrl, session, _root, mut vcx) = open_intercept_root_on(cx, Some(error.clone()));
        session.update(&mut vcx, |s, cx| s.open_schedules(cx));
        pump_until("list fails", &rt, &session, &vcx, |s| {
            s.schedules_ui.list_error.is_some() && s.projects_loaded
        });
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            let shown = s.schedules_ui.list_error.as_deref();
            assert_eq!(shown, Some(error.to_string().as_str()));
            assert_eq!(s.snapshot.revision, s.store.snapshot().revision);
        });
        assert!(vcx.debug_bounds("schedules-empty").is_none(), "{error}");

        *ctrl.fail_list.lock() = None;
        let before = ctrl.list_calls.load(Ordering::SeqCst);
        click(&mut vcx, "schedules-retry");
        pump_until("retry succeeds", &rt, &session, &vcx, |s| {
            s.schedules_ui.is_listed && ctrl.list_calls.load(Ordering::SeqCst) > before
        });
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("schedules-retry").is_none());
        assert!(
            vcx.debug_bounds("schedules-empty").is_some(),
            "an answered empty list is not still loading: {error}"
        );
    }
}
