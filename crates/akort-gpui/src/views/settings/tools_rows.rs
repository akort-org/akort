//! Rows the App and Tools pages share: the body of a disclosure and a value that can be copied.

use super::widgets::{code_row, col};
use super::*;

/// The open part of a `parts::disclosure_row`.
pub(super) fn disclosure_body() -> Div {
    col().gap(px(12.0)).px(px(16.0)).py(px(14.0))
}

/// An id, path or revision with a Copy button named `id`.
pub(super) fn copy_row(
    id: &'static str,
    label: &'static str,
    value: String,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let copied = value.clone();
    let copy = components::ghost_button(id, "Copy")
        .debug_selector(move || id.to_owned())
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
            s.push_info_toast(format!("{label} copied"), None, cx);
        }));
    widgets::row()
        .gap(px(8.0))
        .child(code_row(label, value, bump).flex_1())
        .child(copy)
}
