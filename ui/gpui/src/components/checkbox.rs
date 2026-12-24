//! Checkbox marks; the caller adds the id and handler.

use gpui::prelude::FluentBuilder as _;
use gpui::{Div, FontWeight, ParentElement, Styled, div, px};

use super::icon;
use crate::theme::{self, Token};

const BRAND_INDIGO: Token = Token(0x6366F1);
const BG_SIDEBAR: Token = Token(0x0D0E12);
const BORDER_CARD: Token = Token(0x282E3D);

pub fn checkbox(checked: bool) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .size(px(18.0))
        .rounded(px(4.0))
        .bg(if checked { BRAND_INDIGO } else { BG_SIDEBAR })
        .border_1()
        .border_color(if checked { BRAND_INDIGO } else { BORDER_CARD })
        .when(checked, |el| {
            el.child(icon("check", 12.0, theme::ON_PRIMARY))
        })
}

/// A smaller box with a text tick.
pub fn checkbox_compact(checked: bool) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .size(px(15.0))
        .rounded(px(4.0))
        .bg(if checked { BRAND_INDIGO } else { BG_SIDEBAR })
        .border_1()
        .border_color(if checked { BRAND_INDIGO } else { BORDER_CARD })
        .text_size(px(10.0))
        .font_weight(FontWeight::BOLD)
        .text_color(theme::ON_PRIMARY)
        .when(checked, |box_el| box_el.child("✓"))
}
