//! Notices below the project list: a list was too long to load in full, or nothing could be loaded.

use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};

use super::{col, hrow};
use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

const TRUNCATED: &str = "Some lists are too long to show in full";
const LOAD_FAILED: &str = "Projects and threads could not be loaded";
const REASON_LINES: usize = 3;

fn notice(selector: &'static str, icon: AnyElement, body: Div) -> Div {
    hrow()
        .debug_selector(move || selector.to_owned())
        .flex_none()
        .items_start()
        .gap(px(8.0))
        .px(px(18.0))
        .py(px(4.0))
        .child(div().flex_none().child(icon))
        .child(body.flex_1().min_w_0())
}

fn line(text: impl Into<SharedString>, bump: f32) -> Div {
    components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, text)
}

pub(super) fn render_truncated_notice(bump: f32) -> AnyElement {
    let icon = components::icon("info", 12.0, theme::TERTIARY).into_any_element();
    notice("rail-lists-truncated", icon, line(TRUNCATED, bump)).into_any_element()
}

pub(super) fn render_load_failed_notice(
    reason: &SharedString,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let icon = components::icon("circle-x", 12.0, theme::DANGER).into_any_element();
    let retry = components::secondary_button("rail-load-retry", "Retry")
        .debug_selector(|| "rail-load-retry".to_owned())
        .on_click(cx.listener(|session, _: &ClickEvent, _, _| session.store.reconnect_now()));
    let body = col()
        .gap(px(4.0))
        .child(line(LOAD_FAILED, bump).text_color(theme::BODY))
        .child(line(reason.clone(), bump).line_clamp(REASON_LINES))
        .child(div().flex().pt(px(4.0)).child(retry));
    notice("rail-load-failed", icon, body).into_any_element()
}

#[cfg(test)]
#[path = "truncated_notice_tests.rs"]
mod tests;
