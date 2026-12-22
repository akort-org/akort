//! Keyboard shortcut reference.

use super::widgets::{col, row, rows_card, section};
use super::*;

pub(super) fn render_keyboard_tab(bump: f32) -> Div {
    let card = |rows: Vec<(&'static str, Vec<SharedString>)>| {
        rows_card(rows.into_iter().map(|(label, keys)| {
            row()
                .justify_between()
                .gap(px(16.0))
                .min_h(px(40.0))
                .px(px(16.0))
                .child(components::text(
                    theme::size::NODE_TITLE + bump,
                    theme::BODY,
                    label,
                ))
                .child(
                    row()
                        .flex_none()
                        .gap(px(6.0))
                        .children(keys.into_iter().map(components::keycap)),
                )
                .into_any_element()
        }))
    };
    col()
        .gap(px(24.0))
        .child(section("COMPOSER", card(composer_shortcut_rows())))
        .child(section("NAVIGATION", card(navigation_shortcut_rows())))
}
