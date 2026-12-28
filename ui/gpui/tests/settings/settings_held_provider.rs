//! Add account on a machine that cannot use one of its providers.

use std::sync::Arc;

use akort_client::{ProviderListing, v1};
use akort_gpui::session::SettingsPage;
use gpui::TestAppContext;

use crate::paste_code_host::App;

const HELD: &str = "add-account-provider-antigravity";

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
    let mut app = App::capture(cx, "settings-add-account-held");
    add_hookless_provider(&mut app);
    app.assert_held(HELD, "settings-scroll");
    assert!(app.has("add-account-provider-opencode"));
    assert!(
        !app.has("add-account-provider-nohooks"),
        "it gives no reason"
    );
    let codex = SettingsPage::AddAccount(Some("codex".into()));
    let page = app
        .session
        .read_with(&app.vcx, |s, _| s.settings_page.clone());
    assert_eq!(page, codex);

    app.session.update(&mut app.vcx, |s, cx| {
        s.open_settings(SettingsPage::AddAccount(Some("antigravity".into())), cx);
    });
    app.settle();
    assert!(app.has(HELD));
    app.click("add-account-sign-in");
    app.settle();
    let started = |s: &akort_gpui::session::DesktopSession, _: &gpui::App| s.named_sign_ins().len();
    assert_eq!(
        app.session.read_with(&app.vcx, started),
        0,
        "not even when asked for"
    );
}

#[gpui::test]
fn the_next_board_shows_the_provider_as_usable_again(cx: &mut TestAppContext) {
    for next in ["settings-add-account", "w2-onboarding-connect-add"] {
        let mut app = App::capture(cx, "settings-add-account-held");
        app.session.update(&mut app.vcx, |s, cx| {
            s.apply_initial_view(next).expect("a stem");
            cx.notify();
        });
        app.settle();
        app.session.read_with(&app.vcx, |s, _| {
            let mut providers = s.snapshot.provider_listing.providers().iter();
            let shown = providers.find(|provider| provider.provider_key == "antigravity");
            assert_eq!(shown.expect("listed").login_blocker, "", "{next}");
        });
    }
}
