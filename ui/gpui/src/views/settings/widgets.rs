//! Disclosures of the Settings sections, beside the shared form widgets.

use gpui::{
    ClickEvent, Context, Div, InteractiveElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, px,
};

use super::SettingsUiState;
use crate::components;
pub(in crate::views) use crate::components::{switch, switch_locked, switch_unavailable};
pub(in crate::views) use crate::form::{
    code_row, col, divided, field, input_frame, notice, row, rows_card, section, setting_row,
    title_block,
};
use crate::session::DesktopSession;
use crate::theme;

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
