//! Keyboard shortcut reference.

use super::parts::page_title;
use super::widgets::{col, row, rows_card, section};
use super::*;

pub(in crate::views) fn render_keyboard(
    _session: &DesktopSession,
    layout: &LayoutRects,
    _cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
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
        .child(page_title("Keyboard", None, None, bump))
        .child(section("COMPOSER", card(composer_shortcut_rows())))
        .child(section("NAVIGATION", card(navigation_shortcut_rows())))
}

fn composer_shortcut_rows() -> Vec<(&'static str, Vec<SharedString>)> {
    vec![
        ("Send / Queue", vec!["↵".into()]),
        ("Newline", vec!["⇧↵".into()]),
        ("Steer now", vec![shortcuts::chord("↵")]),
    ]
}

fn navigation_shortcut_rows() -> Vec<(&'static str, Vec<SharedString>)> {
    vec![
        ("New thread", vec![shortcuts::chord("N")]),
        (
            "Switch model / Context handoff",
            vec![shortcuts::chord("M")],
        ),
        ("Settings", vec![shortcuts::chord(",")]),
        ("Command palette", vec![shortcuts::chord("K")]),
        (
            "Toggle sidebar or portrait drawer",
            vec![shortcuts::chord("B")],
        ),
        ("Toggle side panel", vec![shortcuts::chord("J")]),
        ("Dismiss topmost overlay layer", vec!["Esc".into()]),
        ("Switch Control Panel tabs", vec![shortcuts::chord("1–6")]),
        ("Pop out active surface", vec![shortcuts::shift_chord("O")]),
        (
            "Reset / zoom in / zoom out",
            vec![
                shortcuts::chord("0"),
                shortcuts::chord("="),
                shortcuts::chord("-"),
            ],
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composer_shortcuts_lock_enter_shift_enter_and_mod_enter() {
        let rows = composer_shortcut_rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].0, "Send / Queue");
        assert_eq!(rows[0].1, vec![SharedString::from("↵")]);
        assert_eq!(rows[1].0, "Newline");
        assert_eq!(rows[1].1, vec![SharedString::from("⇧↵")]);
        assert_eq!(rows[2].0, "Steer now");
        assert_eq!(rows[2].1, vec![shortcuts::chord("↵")]);
        assert_ne!(rows[2].1[0].as_ref(), "⇧↵");
    }

    #[test]
    fn navigation_shortcuts_include_locked_chords() {
        let rows = navigation_shortcut_rows();
        let map: std::collections::HashMap<&str, Vec<String>> = rows
            .into_iter()
            .map(|(label, keys)| (label, keys.into_iter().map(|k| k.to_string()).collect()))
            .collect();
        assert_eq!(map["New thread"], vec![shortcuts::chord("N").to_string()]);
        assert_eq!(
            map["Switch model / Context handoff"],
            vec![shortcuts::chord("M").to_string()]
        );
        assert_eq!(map["Settings"], vec![shortcuts::chord(",").to_string()]);
        assert_eq!(
            map["Command palette"],
            vec![shortcuts::chord("K").to_string()]
        );
    }
}
