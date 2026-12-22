//! View seam: each surface renders inside `Entity<DesktopSession>::update`, so `cx.listener` mutates the shared session directly.

pub mod agent_chat;
// Unused until lanes P3 (Coordinator) and P4 (agent chat, pop-outs) wire it; they remove this.
#[allow(dead_code, unused_imports)]
pub(crate) mod chat_view;
pub mod coordinator;
pub mod design_inspector;
pub mod details;
pub mod docs;
pub mod environments;
pub mod grid;
pub mod home;
pub mod import_wizard;
pub(crate) mod mission_lookup;
pub mod needs_you;
pub mod onboarding;
pub mod overlays;
pub mod plan;
pub mod popout;
pub mod project_settings;
pub mod prs;
pub mod repaint;
pub mod routing;
#[cfg(test)]
pub(crate) mod scale_counters;
#[cfg(test)]
pub(crate) mod scale_support;
#[cfg(test)]
mod scale_tests;
pub(crate) mod scan_slot;
pub mod schedules;
pub mod settings;
pub mod shell;
pub mod shortcuts;
pub mod sidebar;
#[cfg(test)]
pub(crate) mod test_support;
pub mod tree;

use gpui::{
    AnyElement, Div, FontWeight, IntoElement, ParentElement, SharedString, Styled, div, px,
};

use crate::layout::Rect;
use crate::theme;

/// An absolutely positioned box at a logical layout rectangle.
pub fn placed(rect: Rect) -> Div {
    div()
        .absolute()
        .left(px(rect.x))
        .top(px(rect.y))
        .w(px(rect.w))
        .h(px(rect.h))
        .overflow_hidden()
}

/// A rectangle relative to `parent`, for children placed inside an already positioned box.
pub fn local(rect: Rect, parent: Rect) -> Rect {
    Rect::new(rect.x - parent.x, rect.y - parent.y, rect.w, rect.h)
}

/// 36px toolbar band with a section title, shared across view surfaces.
pub fn toolbar(title: impl Into<SharedString>, bump: f32) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .flex_none()
        .h(px(crate::layout::PANEL_TOOLBAR_H))
        .px(px(14.0))
        .gap(px(8.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .font_family(theme::FONT_SANS)
        .text_size(theme::type_px(theme::size::CHROME, bump))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::INK)
        .child(title.into())
}

/// Honest placeholder body: what the surface will show and the live count backing it.
pub fn placeholder(
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    bump: f32,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .child(toolbar(title, bump))
        .child(
            div()
                .flex_1()
                .p(px(16.0))
                .font_family(theme::FONT_SANS)
                .text_size(theme::type_px(theme::size::CHROME, bump))
                .text_color(theme::TERTIARY)
                .child(detail.into()),
        )
        .into_any_element()
}
