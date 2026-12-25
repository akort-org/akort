//! "Sign in again" for an account whose provider takes a pasted code, on the demo host.

use akort_client::NamedLoginOutcome;
use akort_client::named_login_outcome;
use akort_gpui::session::{SettingsAnchor, SettingsPage};
use gpui::TestAppContext;

use crate::paste_code_host::{App, LANDING, REJECTED_SIGN_IN_CODE, SIGN_IN_URL};

const OLD: &str = "antigravity-old";
const AGAIN: &str = "source-cli-login-antigravity-old";
const OPEN: &str = "paste-code-open-antigravity-old";
const FIELD: &str = "paste-code-field-antigravity-old";
const FINISH: &str = "paste-code-finish-antigravity-old";
const DISMISS: &str = "renewal-dismiss-antigravity-old";
const RENEWED: &str = "renewal-antigravity-old:Old is signed in again.";
const FAILED: &str = "renewal-antigravity-old:The sign-in to Antigravity did not finish. Start again to get a new page. The account Old is still here.";
const DISMISSED: &str =
    "local-login:You stopped signing in to Old again. The account Old is still here.";

fn show_sources(app: &mut App) {
    app.session.update(&mut app.vcx, |s, cx| {
        let page = SettingsPage::Provider("antigravity".into());
        s.open_settings_at(page, SettingsAnchor::SignInOrder, cx);
    });
    app.settle();
}

fn sign_in(app: &mut App, name: &str) {
    app.session.update(&mut app.vcx, |s, cx| {
        s.start_named_sign_in("antigravity", name, cx);
    });
    app.settle();
    app.page_is_ready();
}

/// The provider's page with the account "Old" on it.
fn with_account(cx: &mut TestAppContext) -> App {
    let mut app = App::open(cx, Vec::new());
    sign_in(&mut app, "Old");
    app.session.update(&mut app.vcx, |s, cx| {
        s.finish_named_sign_in("antigravity", OLD, LANDING.to_owned(), cx)
            .expect("taken");
    });
    app.settle();
    app.session.update(&mut app.vcx, |s, cx| {
        s.dismiss_named_sign_in("antigravity", OLD, cx);
    });
    app.host.codes.lock().clear();
    show_sources(&mut app);
    app
}

fn renew(app: &mut App) {
    app.click(AGAIN);
    app.settle();
    assert!(app.has("add-account-code-step:Preparing the sign-in page…"));
    app.page_is_ready();
    assert!(app.has(FIELD));
}

#[gpui::test]
fn a_pasted_code_renews_the_account(cx: &mut TestAppContext) {
    let mut app = with_account(cx);
    renew(&mut app);
    app.click(OPEN);
    assert_eq!(cx.opened_url().as_deref(), Some(SIGN_IN_URL));
    for width in [1512.0, 640.0, 320.0] {
        app.resize(width, 1600.0);
        app.assert_form_fits(OLD, "settings-scroll");
    }
    app.resize(1512.0, 1600.0);
    app.paste(FIELD, LANDING);
    app.click(FINISH);
    assert!(app.has("add-account-code-step:Checking the code…") && !app.has(FIELD));
    app.settle();
    assert_eq!(*app.host.codes.lock(), [LANDING]);
    assert!(app.has(RENEWED));
    app.click(DISMISS);
    assert!(!app.has(RENEWED) && !app.has(DISMISSED), "it had ended");
}

#[gpui::test]
fn a_bad_code_fails_and_a_new_start_works(cx: &mut TestAppContext) {
    let mut app = with_account(cx);
    renew(&mut app);
    app.paste(FIELD, REJECTED_SIGN_IN_CODE);
    app.click(FINISH);
    app.settle();
    assert!(app.has(FAILED) && !app.has(FIELD));
    let listed = |s: &akort_gpui::session::DesktopSession, _: &gpui::App| {
        s.snapshot.account_sources.contains_key(OLD)
    };
    assert!(app.session.read_with(&app.vcx, listed));

    app.click("renewal-again-antigravity-old");
    app.settle();
    app.page_is_ready();
    app.assert_field_is_empty(FIELD, FINISH);
    app.vcx.simulate_keystrokes("enter");
    app.settle();
    assert!(app.has(RENEWED));
}

#[gpui::test]
fn a_dismissed_renewal_leaves_a_note_and_a_new_start_replaces_it(cx: &mut TestAppContext) {
    let mut app = with_account(cx);
    renew(&mut app);
    let snapshot = app.session.read_with(&app.vcx, |s, _| s.snapshot.clone());
    let mut receipts = snapshot.receipts.iter();
    let first = receipts.find_map(|(request, receipt)| {
        let session = receipt.result.as_ref()?;
        (session.kind == "local_account_login").then(|| request.clone())
    });
    let first = first.expect("the renewal's receipt");
    app.paste(FIELD, "4/half");
    app.click(DISMISS);
    assert!(app.has(DISMISSED) && !app.has(FIELD));

    renew(&mut app);
    assert!(!app.has(DISMISSED));
    let snapshot = app.session.read_with(&app.vcx, |s, _| s.snapshot.clone());
    let replaced = named_login_outcome(&snapshot, &first);
    assert_eq!(replaced, NamedLoginOutcome::Failed, "the host ended it");
    app.assert_field_is_empty(FIELD, FINISH);
    app.click(FINISH);
    app.settle();
    assert!(app.has(RENEWED));
}

#[gpui::test]
fn a_waiting_renewal_is_there_after_a_visit_elsewhere(cx: &mut TestAppContext) {
    let mut app = with_account(cx);
    renew(&mut app);
    app.paste(FIELD, "4/half");
    app.session.update(&mut app.vcx, |s, cx| {
        s.open_settings(SettingsPage::Models, cx);
    });
    app.settle();
    assert!(!app.has(FIELD));
    show_sources(&mut app);
    assert!(app.has(FIELD));
    app.assert_field_is_empty(FIELD, FINISH);
    app.click(FINISH);
    app.settle();
    assert!(app.has(RENEWED));
}

#[gpui::test]
fn a_renewal_and_a_named_sign_in_do_not_mix(cx: &mut TestAppContext) {
    const WORK_FIELD: &str = "paste-code-field-antigravity-work";
    let mut app = with_account(cx);
    renew(&mut app);
    app.session.update(&mut app.vcx, |s, cx| {
        s.open_settings(SettingsPage::AddAccount(Some("antigravity".into())), cx);
    });
    app.settle();
    app.click("add-account-name");
    app.vcx.simulate_input("Work");
    app.vcx.run_until_parked();
    app.click("add-account-sign-in");
    app.settle();
    app.page_is_ready();
    assert!(app.has(FIELD) && app.has(WORK_FIELD));

    app.paste(WORK_FIELD, "4/work");
    app.paste(FIELD, "4/old");
    app.click(FINISH);
    app.settle();
    assert!(app.has(RENEWED) && app.has(WORK_FIELD));
    app.click("paste-code-finish-antigravity-work");
    app.settle();
    assert!(app.has("add-account-connected:Work is connected"));
    assert_eq!(*app.host.codes.lock(), ["4/old", "4/work"]);
}

#[gpui::test]
fn the_capture_waits_for_the_code_of_a_renewal(cx: &mut TestAppContext) {
    let mut app = App::capture(cx, "settings-renew-paste-code");
    let id = app.session.read_with(&app.vcx, |s, _| {
        let [renewal] = s.renewals() else {
            panic!("one renewal");
        };
        renewal.account.account_id.clone()
    });
    assert!(app.has(&format!("paste-code-field-{id}")));
}
