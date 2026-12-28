//! Step 01's add form on a machine that cannot use one of its providers.

use std::sync::Arc;

use akort_client::{ProviderListing, v1};
use gpui::TestAppContext;

use crate::paste_code_host::App;

fn add_hookless_provider(app: &mut App) {
    let nohooks = v1::ProviderDescriptor {
        provider_key: "nohooks".to_owned(),
        harness_key: "nohooks".to_owned(),
        label: "No hooks".to_owned(),
        account_label: "No hooks".to_owned(),
        badge: Some(v1::ProviderBadge {
            letters: "Nh".to_owned(),
            fill_rgb: 0x1E222D,
            edge_rgb: 0x32394B,
            text_rgb: 0xD5D9E4,
        }),
        hooks: Some(v1::ProviderHooks::default()),
        ..Default::default()
    };
    app.session.update(&mut app.vcx, |s, cx| {
        let mut snap = (*s.snapshot).clone();
        let ProviderListing::Ready { providers, dropped } = &snap.provider_listing else {
            panic!("provider listing must be ready");
        };
        let mut list = providers.to_vec();
        list.push(nohooks);
        snap.provider_listing = ProviderListing::Ready {
            providers: list.into(),
            dropped: *dropped,
        };
        s.snapshot = Arc::new(snap);
        cx.notify();
    });
    app.vcx.run_until_parked();
}

#[gpui::test]
fn a_held_provider_is_a_card_that_nothing_picks(cx: &mut TestAppContext) {
    let mut app = App::capture(cx, "w2-onboarding-connect-add-held");
    add_hookless_provider(&mut app);
    app.assert_held("accounts-add-provider-antigravity", "accounts-scroll");
    assert!(app.has("accounts-add-provider-opencode"));
    assert!(
        !app.has("accounts-add-provider-nohooks"),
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
