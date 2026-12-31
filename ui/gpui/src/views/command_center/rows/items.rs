use std::sync::atomic::{AtomicBool, Ordering};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::theme::{self, Token, radius};
use akort_ui_session::command_center::{
    Action, EventClass, OngoingItem, Progress, RecentItem, Severity,
};

use super::{
    ActionCallback, ClickCallback, EVENT_ROW_H, JOB_ROW_H, ROW_BTN_H, ROW_HIGHLIGHT_BG,
    ROW_HOVER_BG, RowFlags, STATUS_DOT_SIZE, THREAD_ROW_H, UNREAD_DOT_COLOR, UNREAD_DOT_SIZE,
    action_label, action_slug, col_flex, compact_age_ms, compact_button, event_element_id,
    ongoing_element_id, row_flex,
};

#[derive(Default)]
pub(crate) struct EventCallbacks {
    pub on_click: Option<ClickCallback>,
    pub on_action: Option<ActionCallback>,
    pub on_dismiss: Option<ClickCallback>,
}

fn job_glyph(base_id: &str, progress: Progress, reduce_motion: bool) -> AnyElement {
    match progress {
        Progress::Idle => {
            components::icon("arrow-down", 13.0, theme::RUNNING_DOT).into_any_element()
        }
        Progress::Busy | Progress::Counted { .. } if reduce_motion => {
            components::icon("loader", 13.0, theme::RUNNING_DOT).into_any_element()
        }
        Progress::Busy | Progress::Counted { .. } => {
            let anim_id = SharedString::from(format!("{base_id}-spin"));
            components::running_icon(anim_id, 13.0, theme::RUNNING_DOT).into_any_element()
        }
    }
}

pub(crate) fn job_row(
    item: &OngoingItem,
    flags: RowFlags,
    bump: f32,
    on_click: Option<ClickCallback>,
    on_action: Option<ActionCallback>,
) -> AnyElement {
    let base_id = ongoing_element_id(&item.key);
    let selector = base_id.clone();
    let progress_fraction = match item.progress {
        Progress::Counted { done, total } if total > 0 => Some(done as f32 / total as f32),
        _ => None,
    };
    let has_extra = item.detail.is_some() || progress_fraction.is_some();

    let mut copy = col_flex().flex_1().gap(px(2.0)).child(
        components::title(theme::size::NODE_TITLE + bump, item.title.clone())
            .min_w_0()
            .truncate(),
    );
    if let Some(detail) = item.detail.as_ref().filter(|d| !d.trim().is_empty()) {
        copy = copy.child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                detail.clone(),
            )
            .min_w_0()
            .truncate(),
        );
    }

    let lead = row_flex()
        .flex_1()
        .gap(px(8.0))
        .child(job_glyph(&base_id, item.progress, flags.reduce_motion))
        .child(copy);

    let mut top = row_flex()
        .w_full()
        .justify_between()
        .gap(px(8.0))
        .child(lead);
    if let (Some(action), Some(on_action)) = (item.actions.first(), on_action) {
        let btn_id = SharedString::from(format!("{base_id}-{}", action_slug(action)));
        let label = action_label(action, false);
        let action_clone = action.clone();
        top = top.child(
            compact_button(btn_id, label, theme::RAISED, false, false, bump).on_click(
                move |event, window, cx| {
                    cx.stop_propagation();
                    on_action(action_clone.clone(), event, window, cx);
                },
            ),
        );
    }

    let mut container = col_flex()
        .id(SharedString::from(base_id))
        .debug_selector(move || selector.clone())
        .w_full()
        .px(px(8.0))
        .rounded(px(radius::BTN))
        .when(has_extra, |el| el.py(px(6.0)).gap(px(6.0)))
        .when(!has_extra, |el| el.h(px(JOB_ROW_H)).justify_center())
        .when(flags.highlighted, |el| el.bg(ROW_HIGHLIGHT_BG))
        .when(!flags.highlighted && flags.hovered, |el| {
            el.bg(ROW_HOVER_BG)
        })
        .when(!flags.highlighted && !flags.hovered, |el| {
            el.hover(|s| s.bg(ROW_HOVER_BG))
        })
        .when_some(on_click, |el, on_click| {
            el.cursor_pointer()
                .on_click(move |event, window, cx| on_click(event, window, cx))
        })
        .child(top);
    if let Some(fraction) = progress_fraction {
        container = container.child(components::progress_bar(fraction, theme::RUNNING_DOT));
    }
    container.into_any_element()
}

/// Both clicks on `Action::Stop` invoke `on_action` the same way; the owner checks the armed row before stopping.
pub(crate) fn thread_row(
    item: &OngoingItem,
    flags: RowFlags,
    bump: f32,
    on_click: Option<ClickCallback>,
    on_action: Option<ActionCallback>,
) -> AnyElement {
    let base_id = ongoing_element_id(&item.key);
    let selector = base_id.clone();

    let dot_color = if item.needs_you {
        theme::NEEDS_YOU_DOT
    } else if matches!(item.progress, Progress::Busy | Progress::Counted { .. }) {
        theme::RUNNING_DOT
    } else {
        theme::WAITING_DOT
    };

    let mut copy = col_flex().flex_1().gap(px(2.0)).child(
        components::title(theme::size::NODE_TITLE + bump, item.title.clone())
            .min_w_0()
            .truncate(),
    );
    if let Some(summary) = item.detail.as_ref().filter(|s| !s.trim().is_empty()) {
        copy = copy.child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                summary.clone(),
            )
            .min_w_0()
            .truncate(),
        );
    }

    let lead = row_flex()
        .flex_1()
        .gap(px(8.0))
        .child(
            div()
                .flex_none()
                .size(px(STATUS_DOT_SIZE))
                .rounded_full()
                .bg(dot_color),
        )
        .child(copy);

    let show_actions = flags.hovered || flags.highlighted || flags.stop_armed;
    let mut row = row_flex()
        .id(SharedString::from(base_id.clone()))
        .debug_selector(move || selector.clone())
        .w_full()
        .h(px(THREAD_ROW_H))
        .px(px(8.0))
        .justify_between()
        .gap(px(8.0))
        .rounded(px(radius::BTN))
        .when(flags.highlighted, |el| el.bg(ROW_HIGHLIGHT_BG))
        .when(!flags.highlighted && flags.hovered, |el| {
            el.bg(ROW_HOVER_BG)
        })
        .when(!flags.highlighted && !flags.hovered, |el| {
            el.hover(|s| s.bg(ROW_HOVER_BG))
        })
        .when_some(on_click, |el, on_click| {
            el.cursor_pointer()
                .on_click(move |event, window, cx| on_click(event, window, cx))
        })
        .child(lead);

    if show_actions
        && !item.actions.is_empty()
        && let Some(on_action) = on_action
    {
        let mut actions = row_flex().flex_none().gap(px(4.0));
        for action in &item.actions {
            let is_stop = matches!(action, Action::Stop(_));
            let armed = is_stop && flags.stop_armed;
            let btn_id = SharedString::from(format!("{base_id}-{}", action_slug(action)));
            let label = action_label(action, armed);
            let cb = on_action.clone();
            let action_clone = action.clone();
            actions = actions.child(
                compact_button(btn_id, label, theme::PANEL, armed, is_stop && !armed, bump)
                    .on_click(move |event, window, cx| {
                        cx.stop_propagation();
                        cb(action_clone.clone(), event, window, cx);
                    }),
            );
        }
        row = row.child(actions);
    }

    row.into_any_element()
}

fn event_glyph(item: &RecentItem) -> (&'static str, Token) {
    match item.class {
        EventClass::Failure => ("circle-x", theme::DANGER),
        EventClass::Route => ("arrow-left-right", theme::WAITING_DOT),
        EventClass::Finished => match item.severity {
            Severity::Error => ("circle-x", theme::DANGER),
            Severity::Warning => ("triangle-alert", theme::NEEDS_YOU_DOT),
            Severity::Info => ("circle-dot", theme::WAITING_DOT),
            Severity::Success => ("circle-check", theme::RUNNING_DOT),
        },
    }
}

fn event_detail_line(item: &RecentItem) -> Option<String> {
    let project = item
        .project
        .as_ref()
        .map(|p| p.name.trim())
        .filter(|n| !n.is_empty());
    let detail = item
        .detail
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty());
    match (project, detail) {
        (Some(p), Some(d)) => Some(format!("{p} · {d}")),
        (Some(p), None) => Some(p.to_owned()),
        (None, Some(d)) => Some(d.to_owned()),
        (None, None) => None,
    }
}

static LOGGED_EMPTY_EVENT_KEYS: AtomicBool = AtomicBool::new(false);

pub(crate) fn event_row(
    item: &RecentItem,
    now_ms: i64,
    flags: RowFlags,
    bump: f32,
    callbacks: EventCallbacks,
) -> Option<AnyElement> {
    let Some(base_id) = event_element_id(item) else {
        if !LOGGED_EMPTY_EVENT_KEYS.swap(true, Ordering::Relaxed) {
            tracing::error!(
                title = %item.title,
                "command center event row has no keys; skipping render"
            );
        }
        return None;
    };
    let selector = base_id.clone();
    let (icon_name, icon_color) = event_glyph(item);
    let title_color = if item.class == EventClass::Failure {
        theme::INK
    } else {
        theme::BODY
    };

    let mut copy = col_flex().flex_1().child(
        components::text(theme::size::CHROME + bump, title_color, item.title.clone())
            .font_weight(FontWeight::NORMAL)
            .min_w_0()
            .truncate(),
    );
    if let Some(detail) = event_detail_line(item) {
        copy = copy.child(
            components::text(theme::size::TRAY_LABEL + bump, theme::MUTED, detail)
                .min_w_0()
                .truncate(),
        );
    }

    let mut lead = row_flex().flex_1().gap(px(8.0));
    if item.unread && item.class == EventClass::Failure {
        lead = lead.child(
            div()
                .flex_none()
                .size(px(UNREAD_DOT_SIZE))
                .rounded_full()
                .bg(UNREAD_DOT_COLOR),
        );
    }
    lead = lead
        .child(components::icon(icon_name, 13.0, icon_color))
        .child(copy);

    let show_controls = flags.hovered || flags.highlighted;
    let mut trail = row_flex().flex_none().gap(px(4.0));
    if show_controls {
        if let (Some(action), Some(on_action)) = (item.action.as_ref(), callbacks.on_action) {
            let btn_id = SharedString::from(format!("{base_id}-{}", action_slug(action)));
            let label = action_label(action, false);
            let action_clone = action.clone();
            trail = trail.child(
                compact_button(btn_id, label, theme::PANEL, false, false, bump).on_click(
                    move |event, window, cx| {
                        cx.stop_propagation();
                        on_action(action_clone.clone(), event, window, cx);
                    },
                ),
            );
        } else if item.jump.is_some()
            && let Some(on_click) = callbacks.on_click.as_ref()
        {
            let _ = on_click;
            let btn_id = SharedString::from(format!("{base_id}-open"));
            trail = trail.child(compact_button(
                btn_id,
                "Open",
                theme::PANEL,
                false,
                false,
                bump,
            ));
        }
        if let Some(on_dismiss) = callbacks.on_dismiss {
            let dismiss_id = SharedString::from(format!("{base_id}-dismiss"));
            let dismiss_selector = dismiss_id.to_string();
            trail = trail.child(
                div()
                    .id(dismiss_id)
                    .debug_selector(move || dismiss_selector.clone())
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(ROW_BTN_H))
                    .rounded(px(radius::BTN))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::PANEL))
                    .on_click(move |event, window, cx| {
                        cx.stop_propagation();
                        on_dismiss(event, window, cx);
                    })
                    .child(components::icon("x", 12.0, theme::MUTED)),
            );
        }
    }
    if let Some(age) = compact_age_ms(item.at_ms, now_ms) {
        trail = trail.child(
            components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, age).flex_none(),
        );
    }

    let row = row_flex()
        .id(SharedString::from(base_id))
        .debug_selector(move || selector.clone())
        .w_full()
        .h(px(EVENT_ROW_H))
        .px(px(8.0))
        .justify_between()
        .gap(px(8.0))
        .rounded(px(radius::BTN))
        .when(flags.highlighted, |el| el.bg(ROW_HIGHLIGHT_BG))
        .when(!flags.highlighted && flags.hovered, |el| {
            el.bg(ROW_HOVER_BG)
        })
        .when(!flags.highlighted && !flags.hovered, |el| {
            el.hover(|s| s.bg(ROW_HOVER_BG))
        })
        .when_some(callbacks.on_click, |el, on_click| {
            el.cursor_pointer()
                .on_click(move |event, window, cx| on_click(event, window, cx))
        })
        .child(lead)
        .child(trail)
        .into_any_element();
    Some(row)
}
