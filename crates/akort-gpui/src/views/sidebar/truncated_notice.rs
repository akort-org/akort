//! Says that a list was too long to load in full.

use super::*;

const COPY: &str = "Some lists are too long to show in full";

pub(super) fn render_truncated_notice(session: &DesktopSession, bump: f32) -> Option<AnyElement> {
    (!session.snapshot.truncated_lists.is_empty()).then(|| {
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
    })
}

#[cfg(test)]
#[path = "truncated_notice_tests.rs"]
mod tests;
