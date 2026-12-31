mod items;
mod request;

use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, ClickEvent, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div, px,
};

use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::format::relative_age;
use akort_ui_kit::theme::{self, Token, radius};
use akort_ui_session::command_center::{Action, EventKey, NeedsKey, OngoingKey, RecentItem};

// Lane 6b removes these two allows once drawer and page import from rows.
#[allow(unused_imports)]
pub(crate) use items::{EventCallbacks, event_row, job_row, thread_row};
#[allow(unused_imports)]
pub(crate) use request::{
    RequestCallbacks, RequestCardContent, recommended_option_label, request_row,
};

pub(crate) const DRAWER_WIDTH: f32 = 420.0;
pub(crate) const DRAWER_WIDE_WIDTH: f32 = 480.0;
pub(crate) const DRAWER_FULL_BELOW: f32 = 480.0;
pub(crate) const DRAWER_HEADER_H: f32 = 44.0;
pub(crate) const DRAWER_SLIDE_PX: f32 = 12.0;
pub(crate) const DRAWER_ANIM_MS: u64 = 120;

pub(crate) const RECENT_COLUMN_W: f32 = 320.0;
pub(crate) const RECENT_COLUMN_MIN_MAIN_W: f32 = 1268.0;

pub(crate) const SECTION_HEADER_H: f32 = 28.0;
pub(crate) const REQUEST_CARD_PAD: f32 = 12.0;
pub(crate) const JOB_ROW_H: f32 = 36.0;
pub(crate) const THREAD_ROW_H: f32 = 52.0;
pub(crate) const EVENT_ROW_H: f32 = 44.0;
pub(crate) const ROW_BTN_H: f32 = 24.0;
pub(crate) const MORE_LINE_H: f32 = 28.0;
pub(crate) const UNREAD_DOT_SIZE: f32 = 6.0;
pub(crate) const STATUS_DOT_SIZE: f32 = 7.0;

pub(crate) const DRAWER_MAX_REQUESTS: usize = 3;
pub(crate) const DRAWER_MAX_JOBS: usize = 5;
pub(crate) const DRAWER_MAX_THREADS: usize = 6;
pub(crate) const DRAWER_MAX_EVENTS: usize = 20;

pub(crate) const DRAWER_SURFACE: Token = theme::MENU;
pub(crate) const DRAWER_BORDER: Token = theme::LIP;
pub(crate) const REQUEST_BLOCKING_BORDER: Token = theme::BORDER_AMBER;
pub(crate) const REQUEST_DEFAULT_BORDER: Token = theme::CARD_EDGE;
pub(crate) const ROW_HOVER_BG: Token = theme::RAISED;
pub(crate) const ROW_HIGHLIGHT_BG: Token = theme::SURFACE_ACTIVE;
pub(crate) const UNREAD_DOT_COLOR: Token = theme::DANGER;

pub(crate) type ClickCallback = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;
/// For `Action::Stop`, both clicks arrive the same way; the owner checks the armed row before stopping.
pub(crate) type ActionCallback = Rc<dyn Fn(Action, &ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RowFlags {
    pub highlighted: bool,
    pub hovered: bool,
    pub stop_armed: bool,
    pub reduce_motion: bool,
}

pub(crate) struct SectionAction {
    pub id: SharedString,
    pub label: SharedString,
    pub danger: bool,
    pub on_click: ClickCallback,
}

pub(crate) fn compact_age(at_secs: Option<i64>, now_secs: i64) -> Option<String> {
    let raw = relative_age(at_secs, now_secs)?;
    Some(match raw.as_str() {
        "just now" => "now".to_owned(),
        _ => raw.strip_suffix(" ago").unwrap_or(&raw).to_owned(),
    })
}

pub(crate) fn compact_age_ms(at_ms: i64, now_ms: i64) -> Option<String> {
    if at_ms <= 0 {
        return None;
    }
    compact_age(Some(at_ms / 1_000), now_ms / 1_000)
}

pub(crate) fn format_since_date(at_ms: i64) -> Option<String> {
    if at_ms <= 0 {
        return None;
    }
    chrono::DateTime::from_timestamp_millis(at_ms).map(|dt| dt.format("%-d %b").to_string())
}

pub(crate) fn needs_element_id(key: &NeedsKey) -> String {
    match key {
        NeedsKey::Request(id) => format!("cc-req-{id}"),
        NeedsKey::Recovery(batch_id) => format!("cc-recovery-{batch_id}"),
    }
}

pub(crate) fn ongoing_element_id(key: &OngoingKey) -> String {
    match key {
        OngoingKey::Import(id) => format!("cc-job-import-{id}"),
        OngoingKey::Update => "cc-job-update".to_owned(),
        OngoingKey::Thread(id) => format!("cc-thread-{id}"),
    }
}

pub(crate) fn event_element_id(item: &RecentItem) -> Option<String> {
    match item.keys.first()? {
        EventKey::Host(id) => Some(format!("cc-event-host-{id}")),
        EventKey::Device(id) => Some(format!("cc-event-device-{id}")),
    }
}

pub(crate) fn action_label(action: &Action, stop_armed: bool) -> &'static str {
    match action {
        Action::CancelImport(_) | Action::CancelUpdate => "Cancel",
        Action::RetryImport(_) => "Retry",
        Action::StageUpdate(_) => "Download",
        Action::OpenUpdates => "Install",
        Action::Pause(_) => "Pause",
        Action::Resume(_) | Action::ResumeRecovery(_) => "Resume",
        Action::Stop(_) if stop_armed => "Confirm stop",
        Action::Stop(_) => "Stop",
        Action::RunSchedule(_) => "Run now",
    }
}

pub(crate) fn action_slug(action: &Action) -> &'static str {
    match action {
        Action::CancelImport(_) => "cancel-import",
        Action::RetryImport(_) => "retry-import",
        Action::StageUpdate(_) => "stage-update",
        Action::CancelUpdate => "cancel-update",
        Action::OpenUpdates => "open-updates",
        Action::Pause(_) => "pause",
        Action::Resume(_) => "resume",
        Action::Stop(_) => "stop",
        Action::ResumeRecovery(_) => "resume-recovery",
        Action::RunSchedule(_) => "run-schedule",
    }
}

pub(crate) fn section_header(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    count: Option<(usize, Tone)>,
    action: Option<SectionAction>,
    bump: f32,
) -> AnyElement {
    let id = id.into();
    let selector = id.to_string();
    let mut lead = row_flex()
        .gap(px(8.0))
        .child(components::section_label(label));
    if let Some((n, tone)) = count {
        lead = lead.child(components::count_pill(n, tone));
    }
    let mut header = row_flex()
        .id(id)
        .debug_selector(move || selector.clone())
        .w_full()
        .h(px(SECTION_HEADER_H))
        .justify_between()
        .gap(px(8.0))
        .child(lead);
    if let Some(action) = action {
        let action_selector = action.id.to_string();
        let text_color = if action.danger {
            theme::DANGER
        } else {
            theme::MUTED
        };
        let on_click = action.on_click;
        header = header.child(
            div()
                .id(action.id)
                .debug_selector(move || action_selector.clone())
                .flex()
                .flex_none()
                .items_center()
                .h(px(ROW_BTN_H))
                .px(px(6.0))
                .rounded(px(radius::BTN))
                .font_family(theme::FONT_SANS)
                .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                .font_weight(FontWeight::MEDIUM)
                .text_color(text_color)
                .cursor_pointer()
                .when(action.danger, |el| {
                    el.bg(theme::STATUS_RED)
                        .border_1()
                        .border_color(theme::DANGER)
                })
                .when(!action.danger, |el| el.hover(|s| s.text_color(theme::INK)))
                .on_click(move |event, window, cx| {
                    cx.stop_propagation();
                    on_click(event, window, cx);
                })
                .child(action.label),
        );
    }
    header.into_any_element()
}

pub(crate) fn more_line(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    urgent: bool,
    bump: f32,
    on_view_all: Option<ClickCallback>,
) -> AnyElement {
    let id = id.into();
    let selector = id.to_string();
    let label_color = if urgent { theme::DANGER } else { theme::MUTED };
    let mut line = row_flex()
        .id(id.clone())
        .debug_selector(move || selector.clone())
        .w_full()
        .h(px(MORE_LINE_H))
        .px(px(8.0))
        .justify_between()
        .gap(px(8.0))
        .child(
            components::text(theme::size::CHROME_SMALL + bump, label_color, label)
                .min_w_0()
                .truncate(),
        );
    if let Some(on_view_all) = on_view_all {
        let btn_id = SharedString::from(format!("{id}-all"));
        let btn_selector = btn_id.to_string();
        line = line.child(
            div()
                .id(btn_id)
                .debug_selector(move || btn_selector.clone())
                .flex_none()
                .font_family(theme::FONT_SANS)
                .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                .text_color(theme::MUTED)
                .cursor_pointer()
                .hover(|s| s.text_color(theme::INK))
                .on_click(move |event, window, cx| {
                    cx.stop_propagation();
                    on_view_all(event, window, cx);
                })
                .child("View all"),
        );
    }
    line.into_any_element()
}

pub(crate) fn since_line(id: impl Into<SharedString>, since_ms: i64, bump: f32) -> AnyElement {
    let id = id.into();
    let selector = id.to_string();
    let copy = match format_since_date(since_ms) {
        Some(date) => format!("Showing events since {date}"),
        None => "Showing older events".to_owned(),
    };
    row_flex()
        .id(id)
        .debug_selector(move || selector.clone())
        .w_full()
        .px(px(8.0))
        .py(px(6.0))
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::TERTIARY,
            copy,
        ))
        .into_any_element()
}

pub(crate) fn empty_state(body: impl Into<SharedString>) -> AnyElement {
    components::empty_state("circle-check", "All quiet", body)
        .debug_selector(|| "cc-empty-state".to_owned())
        .into_any_element()
}

pub(super) fn row_flex() -> Div {
    div().flex().flex_row().items_center().min_w_0()
}

pub(super) fn col_flex() -> Div {
    div().flex().flex_col().min_w_0()
}

pub(super) fn compact_button(
    id: SharedString,
    label: &'static str,
    fill: Token,
    danger: bool,
    muted: bool,
    bump: f32,
) -> Stateful<Div> {
    let selector = id.to_string();
    let base = div()
        .id(id)
        .debug_selector(move || selector.clone())
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(ROW_BTN_H))
        .px(px(8.0))
        .rounded(px(radius::BTN))
        .border_1()
        .font_family(theme::FONT_SANS)
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .child(label);
    if danger {
        base.bg(theme::STATUS_RED)
            .border_color(theme::DANGER)
            .text_color(theme::DANGER)
    } else if muted {
        base.bg(fill)
            .border_color(theme::CARD_EDGE)
            .text_color(theme::MUTED)
            .hover(|s| {
                s.bg(theme::STATUS_RED)
                    .border_color(theme::DANGER)
                    .text_color(theme::DANGER)
            })
    } else {
        base.bg(fill)
            .border_color(theme::CARD_EDGE)
            .text_color(theme::BODY)
            .hover(|s| {
                s.bg(theme::RAISED)
                    .border_color(theme::HOVER_EDGE)
                    .text_color(theme::INK)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_age_formats_relative_buckets() {
        assert_eq!(compact_age(Some(1_000), 1_020).as_deref(), Some("now"));
        assert_eq!(compact_age(Some(1_000), 1_240).as_deref(), Some("4m"));
        assert_eq!(compact_age(Some(1_000), 8_200).as_deref(), Some("2h"));
        assert_eq!(compact_age(Some(1_000), 173_800).as_deref(), Some("2d"));
        assert_eq!(compact_age(Some(2_000), 1_000), None);
        assert_eq!(compact_age(None, 1_000), None);
        assert_eq!(compact_age_ms(0, 10_000), None);
        assert_eq!(compact_age_ms(1_000_000, 1_240_000).as_deref(), Some("4m"));
    }

    #[test]
    fn format_since_date_formats_day_and_month() {
        let may_12_2026_ms = 1_778_544_000_000_i64;
        assert_eq!(format_since_date(may_12_2026_ms).as_deref(), Some("12 May"));
        assert_eq!(format_since_date(0), None);
    }

    #[test]
    fn element_ids_carry_item_identity() {
        assert_eq!(
            needs_element_id(&NeedsKey::Request("req-42".into())),
            "cc-req-req-42"
        );
        assert_eq!(
            needs_element_id(&NeedsKey::Recovery("batch-7".into())),
            "cc-recovery-batch-7"
        );
        assert_eq!(
            ongoing_element_id(&OngoingKey::Thread("m-9".into())),
            "cc-thread-m-9"
        );
        assert_eq!(
            ongoing_element_id(&OngoingKey::Import("imp-3".into())),
            "cc-job-import-imp-3"
        );
        assert_eq!(ongoing_element_id(&OngoingKey::Update), "cc-job-update");
        let empty_event = RecentItem {
            keys: Vec::new(),
            at_ms: 1_000,
            severity: akort_ui_session::command_center::Severity::Error,
            class: akort_ui_session::command_center::EventClass::Failure,
            title: "broken".into(),
            detail: None,
            times: 1,
            project: None,
            jump: None,
            action: None,
            unread: true,
        };
        assert_eq!(event_element_id(&empty_event), None);
    }
}
