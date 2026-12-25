//! Step 01's add form on a machine that cannot use one of its providers.

use gpui::TestAppContext;

use crate::paste_code_host::App;

#[gpui::test]
fn a_held_provider_is_a_card_that_nothing_picks(cx: &mut TestAppContext) {
    let mut app = App::capture(cx, "w2-onboarding-connect-add-held");
    app.assert_held("accounts-add-provider-antigravity", "accounts-scroll");
    assert!(
        !app.has("accounts-add-provider-opencode"),
        "it gives no reason"
    );
    app.click("accounts-add-sign-in");
    app.settle();
    app.session.read_with(&app.vcx, |s, _| {
        let [started] = s.named_sign_ins() else {
            panic!("one sign-in");
        };
        assert!(started.is_for("codex", "codex-client-work"));
    });
}
