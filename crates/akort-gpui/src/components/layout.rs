//! Page scaffolding, empty states, rules and progress.

use gpui::{Div, ParentElement, SharedString, Styled, div, px, relative};

use super::{icon, text, title};
use crate::theme::{self, Token, radius};

/// A centred column of at most `max_w` for page bodies.
pub fn page_column(max_w: f32) -> Div {
    div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .max_w(px(max_w))
        .mx_auto()
}

/// Balanced empty state filling its container; append at most one action.
pub fn empty_state(
    icon_name: &'static str,
    heading: impl Into<SharedString>,
    body: impl Into<SharedString>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .size_full()
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .p(px(24.0))
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(40.0))
                .mb(px(4.0))
                .rounded(px(radius::INPUT))
                .bg(theme::RAISED)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(icon(icon_name, 18.0, theme::MUTED)),
        )
        .child(title(theme::size::HEADING, heading).text_center())
        .child(
            text(theme::size::NODE_TITLE, theme::MUTED, body)
                .max_w(px(360.0))
                .line_height(px(20.0))
                .text_center(),
        )
}

pub fn hairline_h() -> Div {
    div().w_full().h(px(1.0)).flex_none().bg(theme::HAIRLINE)
}

pub fn hairline_v() -> Div {
    div().h_full().w(px(1.0)).flex_none().bg(theme::HAIRLINE)
}

/// 2px track with a `fraction` (0..=1) fill.
pub fn progress_bar(fraction: f32, fill: Token) -> Div {
    div()
        .w_full()
        .h(px(2.0))
        .rounded(px(1.0))
        .bg(theme::TRACK)
        .child(
            div()
                .h_full()
                .w(relative(fraction.clamp(0.0, 1.0)))
                .rounded(px(1.0))
                .bg(fill),
        )
}
