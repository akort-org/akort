//! Keyboard: the shortcuts as they are bound.

use gpui::{Action, KeyBinding};

use super::parts::page_title;
use super::widgets::{col, row, rows_card, section, title_block};
use super::*;
use crate::views::shortcuts::{
    self, DismissTopLayer, NewThread, OpenRoutePicker, OpenSettings, PopOutActive, QuoteSelection,
    SwitchTab1, SwitchTab6, TogglePalette, TogglePanel, ToggleSidebar, ZoomIn, ZoomOut, ZoomReset,
};

struct Shortcut {
    label: &'static str,
    detail: Option<&'static str>,
    keys: Vec<SharedString>,
}

fn shortcut(label: &'static str, keys: Vec<SharedString>) -> Shortcut {
    Shortcut {
        label,
        detail: None,
        keys,
    }
}

/// The keys `action` is bound to on this platform, read from the real bindings.
fn keys_of(bindings: &[KeyBinding], action: &dyn Action) -> Option<SharedString> {
    let strokes = bindings
        .iter()
        .filter(|binding| binding.action().partial_eq(action))
        .filter_map(|binding| binding.keystrokes().first());
    strokes
        .map(|stroke| stroke.inner())
        .find(|stroke| {
            let mods = &stroke.modifiers;
            shortcuts::is_primary_mod(mods) || !(mods.control || mods.platform)
        })
        .map(|stroke| {
            if stroke.key == "escape" {
                return "Esc".into();
            }
            let key = stroke.key.to_uppercase();
            if stroke.modifiers.shift {
                shortcuts::shift_chord(&key)
            } else {
                shortcuts::chord(&key)
            }
        })
}

fn bound(bindings: &[KeyBinding], label: &'static str, actions: &[&dyn Action]) -> Shortcut {
    let keys = actions
        .iter()
        .filter_map(|action| {
            let keys = keys_of(bindings, *action);
            if keys.is_none() {
                tracing::warn!(action = action.name(), "shortcut is listed but not bound");
            }
            keys
        })
        .collect();
    shortcut(label, keys)
}

fn composer_shortcuts(bindings: &[KeyBinding]) -> Vec<Shortcut> {
    vec![
        shortcut("Send, or queue while an agent works", vec!["↵".into()]),
        shortcut("New line", vec!["⇧↵".into()]),
        shortcut("Steer now", vec![shortcuts::chord("↵")]),
        bound(
            bindings,
            "Quote the selected reply text",
            &[&QuoteSelection],
        ),
    ]
}

fn navigation_shortcuts(bindings: &[KeyBinding]) -> Vec<Shortcut> {
    let mut tabs = bound(
        bindings,
        "Switch side panel tabs",
        &[&SwitchTab1, &SwitchTab6],
    );
    if let [first, last] = tabs.keys.as_slice() {
        let last = last.trim_start_matches(shortcuts::mod_symbol());
        tabs.keys = vec![format!("{first}–{last}").into()];
    }
    vec![
        bound(bindings, "New thread", &[&NewThread]),
        bound(bindings, "Command palette", &[&TogglePalette]),
        bound(bindings, "Switch model or account", &[&OpenRoutePicker]),
        bound(bindings, "Settings", &[&OpenSettings]),
        Shortcut {
            detail: Some("While Settings is open."),
            ..shortcut("Search settings", vec!["/".into()])
        },
        Shortcut {
            detail: Some(
                "Clears a settings search first, then closes an open menu or window, then leaves Settings.",
            ),
            ..bound(bindings, "Close or go back", &[&DismissTopLayer])
        },
        bound(bindings, "Show or hide the sidebar", &[&ToggleSidebar]),
        bound(bindings, "Show or hide the side panel", &[&TogglePanel]),
        tabs,
        bound(bindings, "Open in its own window", &[&PopOutActive]),
        Shortcut {
            detail: Some("Zoom out, reset, zoom in."),
            ..bound(
                bindings,
                "Agent tree zoom",
                &[&ZoomOut, &ZoomReset, &ZoomIn],
            )
        },
    ]
}

fn render_rows(rows: Vec<Shortcut>, bump: f32) -> Div {
    rows_card(rows.into_iter().map(
        |Shortcut {
             label,
             detail,
             keys,
         }| {
            let selector = format!("shortcut:{label}:{}", keys.join(" "));
            let keys = row()
                .flex_none()
                .gap(px(6.0))
                .children(keys.into_iter().map(components::keycap));
            row()
                .gap(px(16.0))
                .min_h(px(40.0))
                .px(px(16.0))
                .py(px(8.0))
                .child(title_block(label, detail.map(Into::into), bump))
                .child(keys)
                .debug_selector(move || selector)
                .into_any_element()
        },
    ))
}

pub(in crate::views) fn render_keyboard(
    _session: &DesktopSession,
    layout: &LayoutRects,
    _cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    let bindings = shortcuts::root_keybindings();
    let composer = render_rows(composer_shortcuts(&bindings), bump);
    let navigation = render_rows(navigation_shortcuts(&bindings), bump);
    col()
        .gap(px(24.0))
        .child(page_title("Keyboard", None, None, bump))
        .child(section("COMPOSER", composer))
        .child(section("NAVIGATION", navigation))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn all() -> Vec<Shortcut> {
        let bindings = shortcuts::root_keybindings();
        let mut rows = composer_shortcuts(&bindings);
        rows.extend(navigation_shortcuts(&bindings));
        rows
    }

    #[test]
    fn every_root_binding_is_listed() {
        let listed: String = all()
            .iter()
            .flat_map(|row| &row.keys)
            .map(|keys| format!("[{keys}]"))
            .collect();
        let middle_tabs: BTreeSet<_> = ["2", "3", "4", "5"].map(shortcuts::chord).into();
        let bindings = shortcuts::root_keybindings();
        for binding in &bindings {
            let keys = keys_of(&bindings, binding.action()).expect("bound on this platform");
            let tab = keys == shortcuts::chord("1") || keys == shortcuts::chord("6");
            assert!(
                tab || middle_tabs.contains(&keys) || listed.contains(&format!("[{keys}]")),
                "{keys} is missing from {listed}"
            );
        }
        assert!(listed.contains(&format!("[{}–6]", shortcuts::chord("1"))));
    }

    #[test]
    fn rows_show_the_bound_keys() {
        let rows = all();
        let keys = |label: &str| {
            let row = rows.iter().find(|row| row.label == label);
            row.unwrap_or_else(|| panic!("{label}")).keys.clone()
        };
        assert_eq!(keys("Steer now"), [shortcuts::chord("↵")]);
        assert_eq!(keys("New line"), ["⇧↵"]);
        assert_eq!(
            keys("Quote the selected reply text"),
            [shortcuts::shift_chord("Q")]
        );
        assert_eq!(keys("Search settings"), ["/"]);
        assert_eq!(keys("Close or go back"), ["Esc"]);
        assert_eq!(keys("Settings"), [shortcuts::chord(",")]);
        assert_eq!(
            keys("Agent tree zoom"),
            ["-", "0", "="].map(shortcuts::chord)
        );
    }
}
