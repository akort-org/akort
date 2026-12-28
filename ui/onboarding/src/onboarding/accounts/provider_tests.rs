use akort_client::ProviderListing;

use akort_ui_kit::theme::Token;

use super::*;

/// A provider with a sign-in of its own, whose logins can be copied.
pub(in super::super) fn descriptor(key: &str, label: &str) -> v1::ProviderDescriptor {
    v1::ProviderDescriptor {
        provider_key: key.to_owned(),
        harness_key: key.replace('_', "-"),
        label: label.to_owned(),
        account_label: label.to_owned(),
        terminal_command: key.to_owned(),
        badge: Some(v1::ProviderBadge {
            letters: label.chars().take(2).collect(),
            fill_rgb: 0x010203,
            edge_rgb: 0x040506,
            text_rgb: 0x070809,
        }),
        hooks: Some(v1::ProviderHooks {
            auth_import: true,
            browser_login: true,
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Like the demo host's list.
pub(in super::super) fn demo_five() -> Vec<v1::ProviderDescriptor> {
    let mut open_code = descriptor("opencode", "OpenCode");
    open_code.hooks = Some(v1::ProviderHooks {
        auth_import: true,
        identity: true,
        browser_login: true,
        isolated_home: true,
        ..Default::default()
    });
    let mut local = descriptor("local_v1", "Local /v1");
    local.account_label = "Local endpoint".to_owned();
    local.terminal_command.clear();
    local.hooks = Some(v1::ProviderHooks {
        endpoint: true,
        ..Default::default()
    });
    vec![
        descriptor("claude", "Claude"),
        descriptor("codex", "Codex"),
        descriptor("antigravity", "Antigravity"),
        open_code,
        local,
    ]
}

pub(in super::super) fn listing(providers: Vec<v1::ProviderDescriptor>) -> StoreSnapshot {
    StoreSnapshot {
        provider_listing: ProviderListing::Ready {
            providers: providers.into(),
            dropped: 0,
        },
        ..Default::default()
    }
}

#[test]
fn a_view_takes_everything_from_the_descriptor() {
    let mut sixth = descriptor("sixth", "Sixth Sense");
    sixth.subscription = " Sixth Pro ".to_owned();
    sixth.login_blocker = " No browser. ".to_owned();
    let snapshot = listing(vec![descriptor("claude", "Claude"), sixth]);
    let view = ProviderView::of(&snapshot, " sixth ");
    assert_eq!((&*view.key, view.label.as_str()), ("sixth", "Sixth Sense"));
    assert_eq!(view.subscription, "Sixth Pro");
    assert_eq!(view.terminal_command, "sixth");
    assert_eq!(view.login_blocker.as_deref(), Some("No browser."));
    assert!(view.hooks.auth_import && !view.can_sign_in());
    assert_eq!(view.order, 1);
    let mark = ProviderMark {
        letters: "Si".to_owned(),
        fill: Token(0x010203),
        edge: Token(0x040506),
        text: Token(0x070809),
    };
    assert_eq!(view.mark, mark);
}

#[test]
fn an_unlisted_provider_is_neutral_and_shown_by_its_key() {
    for snapshot in [StoreSnapshot::default(), listing(demo_five())] {
        let view = ProviderView::of(&snapshot, "gone");
        assert_eq!((&*view.key, view.label.as_str()), ("gone", "gone"));
        assert_eq!(view.account_label, "gone");
        assert_eq!(view.mark, ProviderMark::of(None));
        assert!(!view.hooks.auth_import && !view.can_sign_in());
        assert_eq!(view.order, usize::MAX);
    }
}

#[test]
fn both_spellings_of_a_key_are_one_provider() {
    let snapshot = listing(demo_five());
    let views = ["local_v1", "local-v1"].map(|key| ProviderView::of(&snapshot, key));
    assert_eq!(views[0], views[1]);
    assert_eq!(&*views[0].key, "local_v1");
    let unlisted = ProviderView::of(&StoreSnapshot::default(), "local-v1");
    assert_eq!(&*unlisted.key, "local_v1");
}
