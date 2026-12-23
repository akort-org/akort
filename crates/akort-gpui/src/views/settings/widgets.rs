//! Cards, rows, switches and disclosures shared by every Settings section.

use gpui::{
    AnyElement, App, ClickEvent, Context, Div, ElementId, Entity, Focusable as _,
    InteractiveElement, IntoElement, ParentElement, RenderOnce, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Window, div, px,
};

use super::SettingsUiState;
use crate::components::{self, Tone};
use crate::session::DesktopSession;
use crate::text_input::TextInput;
use crate::theme::{self, Token};

pub(in crate::views) fn row() -> Div {
    div().flex().flex_row().items_center().min_w_0()
}

pub(in crate::views) fn col() -> Div {
    div().flex().flex_col().min_w_0()
}

/// A caps label above its card.
pub(in crate::views) fn section(label: impl Into<SharedString>, body: impl IntoElement) -> Div {
    col()
        .gap(px(10.0))
        .child(components::section_label(label))
        .child(body)
}

/// Rows split by hairlines, for a card that also has a header.
pub(in crate::views) fn divided(rows: impl IntoIterator<Item = AnyElement>) -> Div {
    let mut list = col();
    for (idx, item) in rows.into_iter().enumerate() {
        if idx > 0 {
            list = list.child(components::hairline_h());
        }
        list = list.child(item);
    }
    list
}

/// A card holding only [`divided`] rows.
pub(in crate::views) fn rows_card(rows: impl IntoIterator<Item = AnyElement>) -> Div {
    components::card().child(divided(rows))
}

/// Title and optional explanation on the left, one control on the right.
pub(in crate::views) fn setting_row(
    title: impl Into<SharedString>,
    detail: Option<SharedString>,
    control: impl IntoElement,
    bump: f32,
) -> Div {
    row()
        .justify_between()
        .gap(px(16.0))
        .min_h(px(48.0))
        .px(px(16.0))
        .py(px(10.0))
        .child(title_block(title, detail, bump))
        .child(row().flex_none().gap(px(8.0)).child(control))
}

pub(in crate::views) fn title_block(
    title: impl Into<SharedString>,
    detail: Option<SharedString>,
    bump: f32,
) -> Div {
    col()
        .flex_1()
        .gap(px(3.0))
        .child(components::title(theme::size::NODE_TITLE + bump, title))
        .children(detail.map(|text| {
            components::metadata(theme::size::CHROME_SMALL + bump, text).line_height(px(17.0))
        }))
}

pub(in crate::views) fn value_row(
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    bump: f32,
) -> Div {
    row()
        .justify_between()
        .gap(px(16.0))
        .min_h(px(40.0))
        .px(px(16.0))
        .py(px(8.0))
        .child(components::text(theme::size::CHROME + bump, theme::MUTED, label).flex_none())
        .child(
            components::text(theme::size::CHROME + bump, theme::BODY, value)
                .min_w_0()
                .truncate(),
        )
}

/// As [`value_row`], for ids, paths and SHAs.
pub(in crate::views) fn code_row(
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    bump: f32,
) -> Div {
    row()
        .justify_between()
        .gap(px(16.0))
        .min_h(px(36.0))
        .child(components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, label).flex_none())
        .child(
            components::mono(theme::size::MONO_COUNTER + bump, theme::BODY, value)
                .min_w_0()
                .truncate(),
        )
}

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

pub(in crate::views) fn switch(id: impl Into<ElementId>, on: bool) -> Stateful<Div> {
    let (track, thumb) = if on {
        (theme::PRIMARY, theme::ON_PRIMARY)
    } else {
        (theme::RAISED, theme::TERTIARY)
    };
    switch_track(id, on, track, thumb)
        .cursor_pointer()
        .hover(|s| s.border_color(theme::EDGE_IDLE))
        .focus(|s| s.border_color(theme::FOCUS))
        .tooltip(components::text_tooltip(if on {
            "On. Click to turn off."
        } else {
            "Off. Click to turn on."
        }))
}

pub(in crate::views) fn switch_unavailable(
    id: impl Into<ElementId>,
    reason: impl Into<SharedString>,
) -> Stateful<Div> {
    switch_track(id, false, theme::NAV, theme::EDGE)
        .cursor_not_allowed()
        .tooltip(components::text_tooltip(reason))
}

/// A switch that cannot change right now but still shows its confirmed value.
pub(in crate::views) fn switch_locked(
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
        .tooltip(components::text_tooltip(format!(
            "{state}. {}",
            reason.into()
        )))
}

/// A framed input as wide as its place; a click anywhere in the frame focuses it.
#[derive(IntoElement)]
pub(in crate::views) struct InputFrame(Entity<TextInput>);

pub(in crate::views) fn input_frame(input: Entity<TextInput>) -> InputFrame {
    InputFrame(input)
}

impl RenderOnce for InputFrame {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let focus = self.0.focus_handle(cx);
        components::input_shell()
            .id(("input-frame", self.0.entity_id()))
            .track_focus(&focus)
            .w_full()
            .cursor_text()
            .child(div().flex_1().min_w_0().child(self.0))
            .on_click(move |_, window, cx| window.focus(&focus, cx))
    }
}

pub(in crate::views) fn field(
    label: impl Into<SharedString>,
    input: Entity<TextInput>,
    bump: f32,
) -> Div {
    col()
        .flex_1()
        .gap(px(6.0))
        .child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            label,
        ))
        .child(input_frame(input))
}

/// One-line outcome strip; append at most one action.
pub(in crate::views) fn notice(tone: Tone, text: impl Into<SharedString>, bump: f32) -> Div {
    let icon_name = match tone {
        Tone::Danger => "circle-x",
        Tone::Positive => "circle-check",
        Tone::Warn => "triangle",
        _ => "info",
    };
    row()
        .gap(px(10.0))
        .px(px(12.0))
        .py(px(10.0))
        .rounded(px(theme::radius::INPUT))
        .bg(tone.fill())
        .child(components::icon(icon_name, 14.0, tone.fg()))
        .child(
            components::text(theme::size::CHROME_SMALL + bump, theme::BODY, text)
                .flex_1()
                .min_w_0(),
        )
}

pub(in crate::views) fn is_open(key: &str, cx: &mut Context<DesktopSession>) -> bool {
    cx.default_global::<SettingsUiState>()
        .open_details
        .contains(key)
}

pub(in crate::views) fn toggle_open(key: SharedString, cx: &mut Context<DesktopSession>) {
    let details = &mut cx.default_global::<SettingsUiState>().open_details;
    if !details.remove(&key) {
        details.insert(key);
    }
}

/// Collapsed-by-default technical detail; `body` is built only while open.
pub(in crate::views) fn disclosure(
    key: &'static str,
    label: impl Into<SharedString>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
    body: impl FnOnce(&mut Context<DesktopSession>) -> Div,
) -> Div {
    let open = is_open(key, cx);
    let toggle = row()
        .id(key)
        .gap(px(6.0))
        .h(px(40.0))
        .px(px(16.0))
        .cursor_pointer()
        .child(components::icon(
            if open {
                "chevron-down"
            } else {
                "chevron-right"
            },
            13.0,
            theme::MUTED,
        ))
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            label,
        ))
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            toggle_open(key.into(), cx);
            cx.notify();
        }));
    let mut wrap = col().child(toggle);
    if open {
        wrap = wrap.child(
            body(cx)
                .flex()
                .flex_col()
                .gap(px(12.0))
                .px(px(16.0))
                .pt(px(4.0))
                .pb(px(16.0)),
        );
    }
    wrap
}

/// Bar above a card's rows: title, quiet count or note, actions.
pub(in crate::views) fn card_header(
    title: impl Into<SharedString>,
    note: Option<SharedString>,
    bump: f32,
) -> Div {
    row()
        .justify_between()
        .gap(px(12.0))
        .min_h(px(44.0))
        .px(px(16.0))
        .py(px(8.0))
        .rounded_t(px(theme::radius::CARD - 1.0))
        .bg(theme::RAISED)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            row()
                .flex_1()
                .gap(px(8.0))
                .child(components::title(theme::size::NODE_TITLE + bump, title).flex_none())
                .children(note.map(|text| {
                    components::metadata(theme::size::CHROME_SMALL + bump, text)
                        .min_w_0()
                        .truncate()
                })),
        )
}

/// Selectable list row; append its content.
pub(in crate::views) fn list_row(id: impl Into<ElementId>, active: bool) -> Stateful<Div> {
    let base = row()
        .id(id)
        .flex_none()
        .gap(px(8.0))
        .min_h(px(36.0))
        .px(px(10.0))
        .py(px(6.0))
        .rounded(px(theme::radius::BTN))
        .cursor_pointer();
    if active {
        base.bg(theme::SURFACE_ACTIVE)
    } else {
        base.hover(|s| s.bg(theme::RAISED))
    }
}
