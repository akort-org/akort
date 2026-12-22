//! Cards, popovers, dialogs and input frames.

use gpui::{Div, ElementId, InteractiveElement, Stateful, Styled, div, px};

use crate::theme::{self, radius};

/// A resting card on the canvas; content masks are rectangular, so round a filled header yourself.
pub fn card() -> Div {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .overflow_hidden()
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .rounded(px(radius::CARD))
}

/// An inset block inside a card.
pub fn sub_card() -> Div {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .overflow_hidden()
        .bg(theme::NAV)
        .border_1()
        .border_color(theme::HAIRLINE)
        .rounded(px(radius::INPUT))
}

/// Frame for a text input; pass the input's handle to `track_focus` to light the focus edge.
pub fn input_shell() -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .min_w_0()
        .gap(px(8.0))
        .min_h(px(36.0))
        .px(px(12.0))
        .bg(theme::NAV)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .rounded(px(radius::INPUT))
        .hover(|s| s.border_color(theme::HOVER_EDGE))
        .focus(|s| s.border_color(theme::FOCUS))
}

/// Context menus and pickers.
pub fn l5_surface() -> Div {
    div()
        .bg(theme::MENU)
        .border_1()
        .border_color(theme::LIP)
        .rounded(px(radius::INPUT))
        .shadow_lg()
}

/// Palette and dialogs.
pub fn l6_surface() -> Div {
    div()
        .bg(theme::PALETTE)
        .border_1()
        .border_color(theme::LIP)
        .rounded(px(radius::CARD))
        .shadow_lg()
}

pub fn scrim(id: impl Into<ElementId>, alpha: f32) -> Stateful<Div> {
    div()
        .id(id)
        .absolute()
        .inset_0()
        .bg(theme::BG.alpha(alpha))
        .occlude()
}
