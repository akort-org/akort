//! On/off switches.

use gpui::{
    Div, ElementId, InteractiveElement, ParentElement, SharedString, Stateful,
    StatefulInteractiveElement, Styled, div, px,
};

use super::text_tooltip;
use crate::theme::{self, Token, radius};

fn switch_track(id: impl Into<ElementId>, on: bool, track: Token, thumb: Token) -> Stateful<Div> {
    let base = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .w(px(34.0))
        .h(px(20.0))
        .p(px(2.0))
        .rounded_full()
        .border_1()
        .border_color(if on { track } else { theme::HOVER_EDGE })
        .bg(track)
        .child(div().size(px(14.0)).rounded_full().bg(thumb));
    if on { base.justify_end() } else { base }
}

pub fn switch(id: impl Into<ElementId>, on: bool) -> Stateful<Div> {
    let (track, thumb) = if on {
        (theme::PRIMARY, theme::ON_PRIMARY)
    } else {
        (theme::RAISED, theme::TERTIARY)
    };
    switch_track(id, on, track, thumb)
        .cursor_pointer()
        .hover(|s| s.border_color(theme::EDGE_IDLE))
        .focus(|s| s.border_color(theme::FOCUS))
        .tooltip(text_tooltip(if on {
            "On. Click to turn off."
        } else {
            "Off. Click to turn on."
        }))
}

pub fn switch_unavailable(
    id: impl Into<ElementId>,
    reason: impl Into<SharedString>,
) -> Stateful<Div> {
    switch_track(id, false, theme::NAV, theme::EDGE)
        .cursor_not_allowed()
        .tooltip(text_tooltip(reason))
}

/// A switch that cannot change right now but still shows its confirmed value.
pub fn switch_locked(
    id: impl Into<ElementId>,
    on: bool,
    reason: impl Into<SharedString>,
) -> Stateful<Div> {
    let (track, thumb) = if on {
        (theme::EDGE, theme::BODY)
    } else {
        (theme::NAV, theme::EDGE)
    };
    let state = if on { "On" } else { "Off" };
    switch_track(id, on, track, thumb)
        .cursor_not_allowed()
        .tooltip(text_tooltip(format!("{state}. {}", reason.into())))
}

/// The smaller, borderless track and knob of an on/off switch; the caller adds the id and handler.
pub fn switch_compact(on: bool) -> Div {
    let (track, knob) = if on {
        (theme::PRIMARY, theme::ON_PRIMARY)
    } else {
        (theme::SURFACE_ACTIVE, theme::MUTED)
    };
    let base = div()
        .flex()
        .flex_none()
        .items_center()
        .w(px(32.0))
        .h(px(18.0))
        .p(px(2.0))
        .rounded(px(radius::PILL))
        .bg(track);
    if on { base.justify_end() } else { base }
        .child(div().size(px(14.0)).rounded(px(radius::PILL)).bg(knob))
}
