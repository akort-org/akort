//! Says when a thread has older messages than the ones loaded here.

use gpui::{AnyElement, InteractiveElement, IntoElement, ParentElement, Styled, div};

use crate::components;
use crate::theme;

const COPY: &str = "Older messages aren't loaded here";

pub(crate) fn render_older_notice(bump: f32) -> AnyElement {
    div()
        .debug_selector(|| "older-messages-not-loaded".to_owned())
        .flex_none()
        .w_full()
        .min_w_0()
        .flex()
        .justify_center()
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::TERTIARY,
            COPY,
        ))
        .into_any_element()
}

#[cfg(test)]
#[path = "older_notice_tests.rs"]
mod tests;
