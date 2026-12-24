//! Status, count and filter pills, role tiles and keycaps.

use gpui::{
    Div, ElementId, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    Styled, div, px,
};

use super::{any, icon, running_icon, sans};
use crate::theme::{self, AgentState, RECONNECTING, Token, radius};
use crate::v1;

/// Colour family for a pill that is not an agent state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tone {
    #[default]
    Neutral,
    Positive,
    Info,
    Warn,
    Accent,
    Danger,
}

impl Tone {
    pub const fn fg(self) -> Token {
        match self {
            Self::Neutral => theme::MUTED,
            Self::Positive => theme::RUNNING_DOT,
            Self::Info => theme::WAITING_DOT,
            Self::Warn => theme::NEEDS_YOU_DOT,
            Self::Accent => theme::ACCENT,
            Self::Danger => theme::DANGER,
        }
    }

    pub const fn fill(self) -> Token {
        match self {
            Self::Neutral => theme::RAISED,
            Self::Positive => theme::STATUS_POSITIVE,
            Self::Info => theme::STATUS_BLUE,
            Self::Warn => theme::STATUS_WARN,
            Self::Accent => theme::STATUS_PURPLE,
            Self::Danger => theme::STATUS_RED,
        }
    }
}

fn pill(fg: Token, fill: Token) -> Div {
    sans(theme::size::TRAY_LABEL)
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(5.0))
        .h(px(20.0))
        .px(px(8.0))
        .rounded_full()
        .bg(fill)
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
}

/// Status text on its tinted fill, led by a dot.
pub fn state_pill(label: impl Into<SharedString>, fg: Token, fill: Token) -> Div {
    pill(fg, fill)
        .child(div().flex_none().size(px(6.0)).rounded_full().bg(fg))
        .child(label.into())
}

/// A [`state_pill`] coloured by `tone`.
pub fn tone_pill(label: impl Into<SharedString>, tone: Tone) -> Div {
    state_pill(label, tone.fg(), tone.fill())
}

/// A one-line [`state_pill`] whose text follows the type `bump`.
pub fn state_pill_scaled(label: impl Into<SharedString>, fg: Token, fill: Token, bump: f32) -> Div {
    state_pill(label, fg, fill)
        .whitespace_nowrap()
        .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
}

pub fn count_pill(n: usize, tone: Tone) -> Div {
    pill(tone.fg(), tone.fill())
        .justify_center()
        .min_w(px(20.0))
        .px(px(6.0))
        .font_family(theme::FONT_MONO)
        .text_size(px(theme::size::MONO_COUNTER))
        .child(n.to_string())
}

/// Glyph + color + accessible state name; never color alone.
pub fn status_badge(state: AgentState) -> Div {
    pill(state.color(), state.fill())
        .child(icon(state.icon_name(), 12.0, state.color()))
        .child(state.label())
}

pub fn status_badge_animated(id: impl Into<ElementId>, state: v1::AgentState) -> impl IntoElement {
    let theme_state = AgentState::from_wire(Some(state as i32)).unwrap_or(AgentState::Stopped);
    let color = theme_state.color();
    let glyph = if state == v1::AgentState::Running {
        any(running_icon(id, 12.0, color))
    } else {
        any(icon(theme_state.icon_name(), 12.0, color))
    };
    pill(color, theme_state.fill())
        .child(glyph)
        .child(theme_state.label())
}

/// The Reconnecting overlay: warn fill, reconnect text, `rotate-cw`. Decorates a state, never replaces it.
pub fn reconnecting_badge(attempt: Option<u32>) -> Div {
    let label: SharedString = match attempt {
        Some(n) => format!("{} · attempt {n}", RECONNECTING.label).into(),
        None => RECONNECTING.label.into(),
    };
    pill(RECONNECTING.text, RECONNECTING.fill)
        .child(icon(RECONNECTING.glyph, 12.0, RECONNECTING.text))
        .child(label)
}

pub fn pill_chip(label: impl Into<SharedString>, active: bool) -> Div {
    let chip = sans(theme::size::CHROME_SMALL)
        .flex()
        .flex_none()
        .items_center()
        .h(px(24.0))
        .px(px(10.0))
        .rounded_full()
        .border_1()
        .focus(|s| s.border_color(theme::FOCUS))
        .font_weight(if active {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .child(label.into());
    if active {
        chip.bg(theme::TINT)
            .border_color(theme::PRIMARY)
            .text_color(theme::INK)
            .hover(|s| s.border_color(theme::FOCUS))
    } else {
        chip.bg(theme::PANEL)
            .border_color(theme::CARD_EDGE)
            .text_color(theme::MUTED)
            .hover(|s| {
                s.bg(theme::RAISED)
                    .border_color(theme::HOVER_EDGE)
                    .text_color(theme::BODY)
            })
    }
}

/// Neutral role glyph tile; roles never borrow state colors.
pub fn role_tile(role_key: &str) -> Div {
    sans(theme::size::CHROME)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(24.0))
        .rounded(px(radius::CHIP))
        .bg(theme::TILE)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::BODY)
        .child(icon(theme::role_icon_name(role_key), 14.0, theme::BODY))
}

pub fn keycap(label: impl Into<SharedString>) -> Div {
    div()
        .font_family(theme::FONT_MONO)
        .text_size(px(theme::size::MONO_COUNTER))
        .flex()
        .items_center()
        .justify_center()
        .h(px(18.0))
        .min_w(px(18.0))
        .px(px(4.0))
        .rounded(px(radius::CHIP))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::LINE)
        .text_color(theme::TERTIARY)
        .child(label.into())
}
