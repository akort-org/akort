//! Step 01 with a sign-in that ends with a pasted code, in its row of the list.

use akort_client::v1;
use akort_gpui::session::{ManagementView, OnboardingStep};
use gpui::{ScrollDelta, ScrollEvent, TestAppContext, point, px};

use crate::onboarding_host::login;
use crate::paste_code_host::{App, LANDING, REJECTED_SIGN_IN_CODE, SIGN_IN_URL};

const ACCOUNT: &str = "antigravity-personal";
const ROW: &str = "accounts-row-sign-in-antigravity-personal";
const OPEN: &str = "paste-code-open-antigravity-personal";
const FIELD: &str = "paste-code-field-antigravity-personal";
const FINISH: &str = "paste-code-finish-antigravity-personal";
const DETAIL: &str = "accounts-detail-sign-in-antigravity-personal";
const DISMISS: &str = "accounts-dismiss-sign-in-antigravity-personal";
const AGAIN: &str = "accounts-sign-in-sign-in-antigravity-personal";

/// Step 01 with `found` Claude logins and a sign-in to Antigravity started.
fn started(cx: &mut TestAppContext, found: usize) -> App {
    let logins = (0..found).map(|at| {
        let key = format!("claude-acct:0f7d6a52-93d1-4c7b-8e55-1b2c3d4e5f6{at}");
        let folder = format!(".claude-{at}");
        login("claude", &folder, &key, v1::LoginKeyStrength::Account)
    });
    let mut app = App::open(cx, logins.collect());
    app.session.update(&mut app.vcx, |s, cx| {
        s.open_management(
            Some(ManagementView::Onboarding(OnboardingStep::Connect)),
            cx,
        );
    });
    app.settle();
    app.session.update(&mut app.vcx, |s, cx| {
        s.start_named_sign_in("antigravity", "Personal", cx);
    });
    app.settle();
    app
}

#[gpui::test]
fn a_pasted_landing_address_adds_the_account(cx: &mut TestAppContext) {
    let mut app = started(cx, 1);
    assert!(app.has("accounts-list-roomy"));
    assert!(app.has(&format!("{DETAIL}:Preparing the sign-in page…")));
    assert!(!app.has(FIELD));
    app.page_is_ready();
    assert_eq!(cx.opened_url(), None, "only the user opens the page");
    app.click(OPEN);
    assert_eq!(cx.opened_url().as_deref(), Some(SIGN_IN_URL));
    assert!(
        app.has("accounts-continue:Use 1 account"),
        "nobody has to wait"
    );
    assert!(app.has(DISMISS) && !app.has(AGAIN));

    app.paste(FIELD, LANDING);
    app.click(FINISH);
    assert!(app.has(&format!("{DETAIL}:Checking the code…")));
    assert!(!app.has(FIELD));
    app.settle();
    assert_eq!(*app.host.codes.lock(), [LANDING]);
    let added = |s: &akort_gpui::session::DesktopSession, _: &gpui::App| {
        s.snapshot.account_sources.contains_key(ACCOUNT)
    };
    assert!(app.session.read_with(&app.vcx, added));
    assert!(app.has("accounts-row-antigravity-personal"));
}

#[gpui::test]
fn a_failed_sign_in_starts_again_with_an_empty_field(cx: &mut TestAppContext) {
    let mut app = started(cx, 1);
    app.page_is_ready();
    app.paste(FIELD, REJECTED_SIGN_IN_CODE);
    app.vcx.simulate_keystrokes("enter");
    app.settle();
    assert!(app.has(&format!("{DETAIL}:The sign-in to Antigravity did not finish, so no account was added. Start again to get a new page.")));
    assert!(!app.has(FIELD));

    app.click(AGAIN);
    app.settle();
    app.page_is_ready();
    app.click(FINISH);
    app.settle();
    assert_eq!(
        *app.host.codes.lock(),
        [REJECTED_SIGN_IN_CODE],
        "the new field is empty"
    );
    app.click(DISMISS);
    assert!(!app.has(ROW) && !app.has(FIELD));
}

#[gpui::test]
fn the_form_fits_both_lists_in_a_narrow_window(cx: &mut TestAppContext) {
    for (found, list) in [(1, "accounts-list-roomy"), (6, "accounts-list-compact")] {
        let mut app = started(cx, found);
        app.page_is_ready();
        for width in [1512.0, 640.0, 320.0] {
            app.resize(width, 1600.0);
            assert!(app.has(list), "{list}");
            app.assert_form_fits(ACCOUNT, ROW);
            app.assert_form_fits(ACCOUNT, list);
        }
    }
}

#[gpui::test]
fn the_capture_shows_the_form_with_an_empty_field(cx: &mut TestAppContext) {
    let mut app = App::capture(cx, "w2-onboarding-connect-paste-code");
    let account = "antigravity-work";
    assert!(app.has(&format!("paste-code-open-{account}")));
    app.assert_field_is_empty(
        &format!("paste-code-field-{account}"),
        &format!("paste-code-finish-{account}"),
    );
}

/// At the usual size the last line is whole at once; in a small window it is after scrolling, and the button never moves.
#[gpui::test]
fn the_last_line_is_never_cut_off(cx: &mut TestAppContext) {
    const AREA: &str = "accounts-scroll";
    const NOTE: &str = "accounts-note:You do not have to wait. Work appears in Settings, Accounts once it is signed in.";
    let mut app = App::capture(cx, "w2-onboarding-connect-paste-code");
    for (width, height) in [(1512.0, 960.0), (640.0, 480.0)] {
        app.resize(width, height);
        app.settle();
        let (area, button) = (app.bounds(AREA), app.bounds("accounts-continue"));
        assert!(area.bottom() <= button.top(), "{area:?} {button:?}");
        if height > 900.0 {
            let note = app.bounds(NOTE);
            assert!(note.bottom() <= area.bottom(), "{note:?} {area:?}");
        }
        app.vcx.simulate_event(ScrollEvent {
            position: area.center(),
            delta: ScrollDelta::Pixels(point(px(0.0), px(-5000.0))),
            ..Default::default()
        });
        app.vcx.run_until_parked();
        let note = app.bounds(NOTE);
        assert!(
            note.top() >= area.top() && note.bottom() <= area.bottom(),
            "{width}x{height}: {note:?} is not inside {area:?}"
        );
        assert_eq!(app.bounds("accounts-continue"), button);
    }
}
