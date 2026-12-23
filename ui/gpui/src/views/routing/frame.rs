//! Small pieces the account and model views share.

use super::*;

pub(super) fn disabled_icon_button(
    id: impl Into<gpui::ElementId>,
    icon_name: &'static str,
    tooltip: &'static str,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(28.0))
        .cursor_not_allowed()
        .tooltip(components::text_tooltip(tooltip))
        .child(components::icon(icon_name, 14.0, theme::EDGE))
}

pub(super) fn quota_color(used_fraction: f32) -> Token {
    if used_fraction >= 0.95 {
        theme::DANGER
    } else if used_fraction >= 0.6 {
        theme::NEEDS_YOU_DOT
    } else {
        theme::RUNNING_DOT
    }
}
