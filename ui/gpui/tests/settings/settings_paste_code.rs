//! Add account with a sign-in that ends with a pasted code.

use akort_gpui::session::SettingsPage;
use gpui::TestAppContext;

use crate::paste_code_host::{App, LANDING, REJECTED_SIGN_IN_CODE, SIGN_IN_URL};

const WORK: &str = "antigravity-work";
const OPEN: &str = "paste-code-open-antigravity-work";
const FIELD: &str = "paste-code-field-antigravity-work";
const FINISH: &str = "paste-code-finish-antigravity-work";
const ENDED: &str = "add-account-refusal:The sign-in to Antigravity did not finish, so no account was added. Start again to get a new page.";

/// Add account for Antigravity with the sign-in of "Work" started.
fn started(cx: &mut TestAppContext) -> App {
    let mut app = App::open(cx, Vec::new());
    app.session.update(&mut app.vcx, |s, cx| {
        s.open_settings(SettingsPage::AddAccount(Some("antigravity".into())), cx);
    });
    app.settle();
    app.click("add-account-name");
    app.vcx.simulate_input("Work");
    app.vcx.run_until_parked();
    app.click("add-account-sign-in");
    app.settle();
    app
}

#[gpui::test]
fn a_pasted_landing_address_adds_the_account(cx: &mut TestAppContext) {
    let mut app = started(cx);
    assert!(app.has("add-account-code-step:Preparing the sign-in page…"));
    assert!(!app.has(FIELD));
    app.page_is_ready();
    assert_eq!(cx.opened_url(), None, "only the user opens the page");
    app.click(OPEN);
    assert_eq!(cx.opened_url().as_deref(), Some(SIGN_IN_URL));

    app.click(FINISH);
    assert!(app.has(FIELD), "nothing to send yet");
    app.paste(FIELD, LANDING);
    app.click(FINISH);
    assert!(app.has("add-account-code-step:Checking the code…"));
    assert!(!app.has(FIELD));
    app.settle();
    assert_eq!(*app.host.codes.lock(), [LANDING]);
    assert!(app.has("add-account-connected:Work is connected"));
}

#[gpui::test]
fn a_failed_sign_in_starts_again_with_an_empty_field(cx: &mut TestAppContext) {
    let mut app = started(cx);
    app.page_is_ready();
    app.paste(FIELD, REJECTED_SIGN_IN_CODE);
    app.click(FINISH);
    app.settle();
    assert!(app.has(ENDED));
    assert!(!app.has(FIELD));

    app.click("add-account-again");
    app.settle();
    app.page_is_ready();
    app.click(FINISH);
    app.settle();
    assert_eq!(
        *app.host.codes.lock(),
        [REJECTED_SIGN_IN_CODE],
        "the new field is empty"
    );
    app.paste(FIELD, LANDING);
    app.vcx.simulate_keystrokes("enter");
    app.settle();
    assert!(app.has("add-account-connected:Work is connected"));
}

#[gpui::test]
fn the_form_fits_a_narrow_window(cx: &mut TestAppContext) {
    let mut app = started(cx);
    app.page_is_ready();
    for width in [1512.0, 640.0, 320.0] {
        app.resize(width, 1600.0);
        app.assert_form_fits(WORK, "settings-scroll");
    }
}

#[gpui::test]
fn the_capture_shows_the_form_with_an_empty_field(cx: &mut TestAppContext) {
    let mut app = App::capture(cx, "settings-add-account-paste-code");
    assert!(app.has(OPEN) && app.has(FIELD));
    app.assert_field_is_empty(FIELD, FINISH);
}
