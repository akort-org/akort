//! Type roles and small text helpers.

use gpui::{Div, FontWeight, IntoElement, ParentElement, SharedString, Styled, div, px};

use super::sans;
use crate::theme::{self, Token};

pub fn section_label(text: impl Into<SharedString>) -> Div {
    sans(theme::size::SECTION)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::TERTIARY)
        .child(text.into())
}

/// Muted single-line text in the sans face.
pub fn text(size: f32, color: Token, content: impl Into<SharedString>) -> Div {
    sans(size).text_color(color).child(content.into())
}

/// Primary title text for strong contrast against secondary metadata.
pub fn title(size: f32, content: impl Into<SharedString>) -> Div {
    sans(size)
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::INK)
        .child(content.into())
}

/// Emphasized section or view heading.
pub fn heading(size: f32, content: impl Into<SharedString>) -> Div {
    sans(size)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::INK)
        .child(content.into())
}

/// Secondary metadata copy.
pub fn metadata(size: f32, content: impl Into<SharedString>) -> Div {
    sans(size)
        .font_weight(FontWeight::NORMAL)
        .text_color(theme::MUTED)
        .child(content.into())
}

/// Mono counters, IDs, paths and SHAs.
pub fn mono(size: f32, color: Token, content: impl Into<SharedString>) -> Div {
    div()
        .font_family(theme::FONT_MONO)
        .text_size(px(size))
        .text_color(color)
        .child(content.into())
}

/// Shorthand for an element into `AnyElement` in view code.
pub fn any(element: impl IntoElement) -> gpui::AnyElement {
    element.into_any_element()
}
