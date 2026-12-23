//! Tooltips.

use gpui::{
    AnyView, App, AppContext as _, Context, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, Styled, Window, px,
};

use super::{keycap, sans};
use crate::theme::{self, radius};

struct TooltipView {
    label: SharedString,
    shortcut: Option<SharedString>,
}

impl Render for TooltipView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let selector = self.label.clone();
        let mut row = sans(theme::size::CHROME_SMALL)
            .debug_selector(move || format!("tooltip:{selector}"))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(8.0))
            .py(px(5.0))
            .rounded(px(radius::CHIP))
            .bg(theme::MENU)
            .border_1()
            .border_color(theme::LIP)
            .shadow_md()
            .text_color(theme::INK)
            .child(self.label.clone());
        if let Some(shortcut) = self.shortcut.clone() {
            row = row.child(keycap(shortcut));
        }
        row
    }
}

pub fn text_tooltip(
    label: impl Into<SharedString>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let label = label.into();
    move |_window, cx| {
        let label = label.clone();
        cx.new(|_| TooltipView {
            label,
            shortcut: None,
        })
        .into()
    }
}

pub fn tooltip_with_shortcut(
    label: impl Into<SharedString>,
    shortcut: impl Into<SharedString>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let label = label.into();
    let shortcut = shortcut.into();
    move |_window, cx| {
        let label = label.clone();
        let shortcut = shortcut.clone();
        cx.new(|_| TooltipView {
            label,
            shortcut: Some(shortcut),
        })
        .into()
    }
}
