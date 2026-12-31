//! Which layer has the keys: the dialog, the palette, then the drawer.

use akort_client::shadow::atlas::REQUEST_REFRESH;
use gpui::TestAppContext;

use super::*;

const DIALOG: &str = "action-prompt-modal";

fn answers(app: &Center) -> u64 {
    app.shadow().dispatch_count("answer_request")
}

fn is_open(app: &Center, request: &str) -> bool {
    app.read(|s| s.snapshot.requests[request].resolution.is_none())
}

/// Highlights the refresh question, opens a dialog over it and closes that again.
fn dialog_over_a_highlight(cx: &mut TestAppContext, press: fn(&mut Center)) {
    let mut app = Center::open(cx);
    app.record([failure("Address import")]);
    app.open_drawer();
    let drawer = app.focused();
    press(&mut app);
    app.press("j");
    app.seed_prompt("dialog", v1::PromptSurface::Modal);
    assert!(app.shows(DIALOG) && app.drawer_open());

    app.press("ctrl-enter");
    app.press("escape");
    assert!(!app.shows(DIALOG) && app.drawer_open());
    assert_eq!(app.focused(), drawer, "the drawer has the focus again");
    assert!(is_open(&app, REQUEST_REFRESH) && !app.read(|s| s.is_answering(REQUEST_REFRESH)));
    assert_eq!(answers(&app), 0);

    app.press("ctrl-enter");
    app.press("ctrl-enter");
    app.wait(|s| s.snapshot.requests[REQUEST_REFRESH].resolution.is_some());
    assert_eq!(answers(&app), 1, "the kept highlight ran once");
}

#[gpui::test]
fn a_dialog_keeps_ctrl_enter_from_the_highlighted_row_until_it_closes(cx: &mut TestAppContext) {
    dialog_over_a_highlight(cx, |_| {});
}

#[gpui::test]
fn the_same_holds_after_a_click_on_a_control_of_the_drawer(cx: &mut TestAppContext) {
    dialog_over_a_highlight(cx, |app| {
        app.click("cc-recent-clear");
        assert!(!app.shows("cc-recent-clear"), "the click was handled");
    });
}

#[gpui::test]
fn escape_closes_the_palette_before_the_drawer(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.open_drawer();
    app.press("ctrl-k");
    let open = |app: &Center| (app.read(|s| s.command_palette_open), app.drawer_open());
    assert_eq!(open(&app), (true, true));
    app.press("escape");
    assert_eq!(open(&app), (false, true));
    assert!(!app.composer_has_focus());
    app.press("escape");
    assert_eq!(open(&app), (false, false));
    assert!(app.composer_has_focus());
}
