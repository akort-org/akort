//! One schedule: when it runs, what it does, and its actions.

use super::*;
use crate::v1::ScheduledTaskRunStatus as Run;
use akort_ui_kit::components::{card, danger_button, disabled_cta, heading, section_label, title};

fn last_run(task: &ScheduledTask) -> String {
    let status = task.last_run_status.and_then(|raw| Run::try_from(raw).ok());
    let at = format_timestamp_ms(task.last_run_at_ms);
    match (task.last_run_at_ms, status) {
        (None, _) => "Not run yet".into(),
        (_, Some(Run::Running)) => format!("Running since {at}"),
        (_, Some(Run::Failed)) => format!("{at} · Failed"),
        (_, Some(Run::Succeeded)) => format!("{at} · Succeeded"),
        _ => at,
    }
}

fn runs_in(s: &DesktopSession, task: &ScheduledTask) -> String {
    let place = match task.bound_mission_id.as_deref().filter(|id| !id.is_empty()) {
        Some(id) => s
            .snapshot
            .missions
            .get(id)
            .map_or_else(|| "An existing thread".to_owned(), |m| m.title.clone()),
        None => "A new thread each time".into(),
    };
    if task.fresh_session {
        format!("{place} · fresh session")
    } else {
        place
    }
}

fn render_actions(s: &DesktopSession, task: &ScheduledTask, cx: &mut Cx) -> Div {
    let actions = row(8.0).flex_none();
    if s.schedule_busy_ids.contains(&task.id) {
        let busy = |id, label| disabled_cta(id, label, "Finishing the last action");
        return actions
            .child(busy("schedule-run-busy", "Run now"))
            .child(busy("schedule-delete-busy", "Delete"));
    }
    let (run_id, delete_id) = (task.id.clone(), task.id.clone());
    let run = match run_blocked(task) {
        Some(reason) => any(disabled_cta("schedule-run-blocked", "Run now", reason)
            .debug_selector(|| "schedule-run-blocked".to_owned())),
        None => click(
            secondary_button("schedule-run-btn", "Run now")
                .debug_selector(|| "schedule-run-btn".to_owned()),
            cx,
            move |s, cx| s.run_scheduled_task_now(run_id.clone(), cx),
        ),
    };
    actions.child(run).child(click(
        danger_button("schedule-delete-btn", "Delete")
            .debug_selector(|| "schedule-delete-btn".to_owned()),
        cx,
        move |s, cx| {
            s.schedules_ui.delete_confirm = Some(delete_id.clone());
            cx.notify();
        },
    ))
}

fn render_delete_confirm(task: &ScheduledTask, bump: f32, cx: &mut Cx) -> Div {
    let id = task.id.clone();
    let keep = secondary_button("schedule-delete-keep", "Keep")
        .debug_selector(|| "schedule-delete-keep".to_owned());
    let delete = danger_button("schedule-delete-confirm", "Delete schedule")
        .debug_selector(|| "schedule-delete-confirm".to_owned());
    card().border_color(theme::BORDER_AMBER).p(px(16.0)).child(
        row(16.0)
            .justify_between()
            .child(
                col(2.0)
                    .flex_1()
                    .child(
                        title(size::NODE_TITLE + bump, format!("Delete “{}”?", task.title))
                            .truncate(),
                    )
                    .child(text(
                        size::CHROME_SMALL + bump,
                        theme::MUTED,
                        "It will not run again. Threads it already started are kept.",
                    )),
            )
            .child(
                row(8.0)
                    .flex_none()
                    .child(click(keep, cx, |s, cx| {
                        s.schedules_ui.delete_confirm = None;
                        cx.notify();
                    }))
                    .child(click(delete, cx, move |s, cx| {
                        s.delete_scheduled_task(id.clone(), cx)
                    })),
            ),
    )
}

pub(super) fn render_detail(
    s: &DesktopSession,
    task: &ScheduledTask,
    labels: &Labels,
    bump: f32,
    cx: &mut Cx,
) -> AnyElement {
    let body = size::NODE_TITLE + bump;
    let head = row(16.0)
        .items_start()
        .justify_between()
        .child(
            col(4.0)
                .flex_1()
                .child(
                    row(10.0)
                        .child(
                            heading(size::HEADING + bump, task.title.clone())
                                .min_w_0()
                                .truncate(),
                        )
                        .child(status_pill(task)),
                )
                .child(text(
                    body,
                    theme::BODY,
                    format_trigger_summary(task.trigger.as_ref()),
                )),
        )
        .child(render_actions(s, task, cx));

    let next = match task.next_run_at_ms.filter(|_| task.enabled) {
        Some(ms) => format_timestamp_ms(Some(ms)),
        None if is_finished(task) => "No more runs".into(),
        None if !task.enabled => "Paused".into(),
        None => "Not planned yet".into(),
    };
    let facts = [
        ("Next run", next),
        ("Last run", last_run(task)),
        (
            "Runs",
            format_run_count(task.run_count, task.max_iterations),
        ),
        ("Project", project_name(task, labels).to_owned()),
        ("Runs in", runs_in(s, task)),
    ];
    let mut when = card().px(px(16.0)).py(px(4.0)).child(
        row(16.0)
            .justify_between()
            .min_h(px(44.0))
            .child(text(body, theme::MUTED, "Enabled"))
            .child(enabled_switch("schedule-toggle-btn", s, task, cx)),
    );
    for (label, value) in facts {
        when = when.child(
            row(16.0)
                .justify_between()
                .min_h(px(40.0))
                .border_t_1()
                .border_color(theme::HAIRLINE)
                .child(text(body, theme::MUTED, label).flex_none())
                .child(text(body, theme::INK, value).min_w_0().truncate()),
        );
    }

    let mut content = col(16.0).child(head);
    if s.schedules_ui.delete_confirm.as_deref() == Some(task.id.as_str()) {
        content = content.child(render_delete_confirm(task, bump, cx));
    }
    if let Some(err) = task.last_error.as_deref().filter(|e| !e.trim().is_empty()) {
        content = content.child(error_note("schedule-detail-error", bump, err));
    }
    content = content.child(when).child(
        col(8.0).pt(px(4.0)).child(section_label("PROMPT")).child(
            card().p(px(16.0)).child(
                text(body, theme::BODY, task.prompt.clone())
                    .line_height(px(size::CONVERSATION_LINE + bump)),
            ),
        ),
    );
    if let Some(mission_id) = task
        .last_run_mission_id
        .clone()
        .filter(|id| !id.trim().is_empty())
    {
        let open = secondary_button("schedule-open-last-run", "Open last run");
        content = content.child(row(0.0).child(click(open, cx, move |s, cx| {
            s.select_mission(mission_id.clone(), cx)
        })));
    }
    pane("schedules-detail-pane", content)
}
