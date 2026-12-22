//! Says when a thread has older messages than the ones loaded here.

use akort_client::StoreSnapshot;
use gpui::{AnyElement, InteractiveElement, IntoElement, ParentElement, Styled, div};

use crate::components;
use crate::theme;

const COPY: &str = "Older messages aren't loaded here";

/// Whether the oldest message on screen is not the thread's first; `hidden` counts loaded items not shown yet.
pub(crate) fn has_unloaded_history(
    snapshot: &StoreSnapshot,
    thread_id: &str,
    hidden: usize,
) -> bool {
    hidden == 0 && snapshot.threads_with_older.contains(thread_id)
}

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
