//! The schedule list: one card per schedule.

use super::*;
use crate::components::{card, title};

fn render_row(
    s: &DesktopSession,
    task: &ScheduledTask,
    selected: bool,
    labels: &Labels,
    bump: f32,
    cx: &mut Cx,
) -> AnyElement {
    let small = size::CHROME_SMALL + bump;
    let run = match (task.next_run_at_ms, task.last_run_at_ms) {
        (Some(ms), _) if task.enabled => model::format_short_ms(ms).map(|at| format!("Next {at}")),
        (_, Some(ms)) => model::format_short_ms(ms).map(|at| format!("Last ran {at}")),
        _ => None,
    };
    let mut meta = project_name(task, labels).to_owned();
    if let Some(run) = run {
        meta = format!("{meta} · {run}");
    }
    let id = task.id.clone();
    let mut item = card()
        .id(SharedString::from(format!("schedule-row-{}", task.id)))
        .flex_none()
        .gap(px(6.0))
        .p(px(14.0))
        .cursor_pointer()
        .hover(|s| s.border_color(theme::HOVER_EDGE));
    if selected {
        item = item.bg(theme::TINT).border_color(theme::BORDER_PRIMARY);
    }
    let item = item
        .child(
            row(10.0)
                .justify_between()
                .child(
                    title(size::NODE_TITLE + bump, task.title.clone())
                        .flex_1()
                        .min_w_0()
                        .truncate(),
                )
                .child(enabled_switch(
                    format!("schedule-row-switch-{}", task.id),
                    s,
                    task,
                    cx,
                )),
        )
        .child(
            text(
                small,
                theme::BODY,
                format_trigger_summary(task.trigger.as_ref()),
            )
            .truncate(),
        )
        .child(
            row(10.0)
                .justify_between()
                .pt(px(2.0))
                .child(
                    text(small, theme::MUTED, meta)
                        .flex_1()
                        .min_w_0()
                        .truncate(),
                )
                .child(status_pill(task)),
        );
    click(item, cx, move |s, cx| s.select_schedule(id.clone(), cx))
}

/// `width` is the master column; `None` fills a single-pane layout.
pub(super) fn render_list(
    s: &DesktopSession,
    tasks: &[&ScheduledTask],
    selected_id: Option<&str>,
    labels: &Labels,
    width: Option<f32>,
    bump: f32,
    cx: &mut Cx,
) -> AnyElement {
    let rows: Vec<_> = tasks
        .iter()
        .map(|t| render_row(s, t, selected_id == Some(t.id.as_str()), labels, bump, cx))
        .collect();
    let list = col(12.0)
        .id("schedules-master-list")
        .overflow_y_scroll()
        .p(px(16.0));
    let list = match width {
        Some(w) => list
            .flex_none()
            .w(px(w))
            .h_full()
            .border_r_1()
            .border_color(theme::HAIRLINE),
        None => list.flex_1().min_h_0().w_full(),
    };
    if rows.is_empty() {
        return any(list.child(
            text(
                size::CHROME + bump,
                theme::MUTED,
                "No schedules match this filter.",
            )
            .p(px(8.0)),
        ));
    }
    any(list.children(rows))
}
