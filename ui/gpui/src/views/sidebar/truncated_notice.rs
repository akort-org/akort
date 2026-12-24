//! Says that a list was too long to load in full.

use gpui::{AnyElement, InteractiveElement, IntoElement, ParentElement, Styled, div, px};

use super::hrow;
use akort_ui_kit::components;
use akort_ui_kit::theme;

const COPY: &str = "Some lists are too long to show in full";

pub(super) fn render_truncated_notice(bump: f32) -> AnyElement {
    hrow()
        .debug_selector(|| "rail-lists-truncated".to_owned())
        .flex_none()
        .items_start()
        .gap(px(8.0))
        .px(px(18.0))
        .py(px(4.0))
        .child(
            div()
                .flex_none()
                .child(components::icon("info", 12.0, theme::TERTIARY)),
        )
        .child(
            components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, COPY)
                .flex_1()
                .min_w_0(),
        )
        .into_any_element()
}

#[cfg(test)]
#[path = "truncated_notice_tests.rs"]
mod tests;
