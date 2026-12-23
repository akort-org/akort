//! Accounts: a draft or sign-in is only ever sent for the provider it was made for.

use super::*;

use super::add_source::{Field, Way};

const TYPED: [Field; 3] = [
    Field::Name,
    Field::Address(Way::Custom),
    Field::SecretRef(Way::Custom),
];

fn input(h: &mut Harness, field: Field) -> Entity<TextInput> {
    h.session
        .update(&mut h.vcx, |_, cx| add_source::text_input(field, None, cx))
}

/// Types a custom-endpoint draft into the open form.
fn fill_form(h: &mut Harness, name: &str) {
    if !h.shows("add-source-submit-custom") {
        h.click("add-way-custom");
    }
    for (field, value) in TYPED.into_iter().zip([name, "https://proxy.example", ""]) {
        let input = input(h, field);
        input.update(&mut h.vcx, |input, cx| input.set_text(value, cx));
    }
    h.vcx.run_until_parked();
}

fn typed(h: &mut Harness) -> [String; 3] {
    TYPED.map(|field| {
        let input = input(h, field);
        input.read_with(&h.vcx, |input, _| input.text().to_owned())
    })
}

fn provider(key: &str) -> SettingsPage {
    SettingsPage::Provider(key.to_owned())
}

fn add_account(key: &str) -> SettingsPage {
    SettingsPage::AddAccount(Some(key.to_owned()))
}

fn page(h: &Harness) -> SettingsPage {
    h.session.read_with(&h.vcx, |s, _| s.settings_page.clone())
}

/// The provider the form on screen sends its draft for.
fn bound_provider(h: &Harness) -> Option<&'static str> {
    let id = h.session.entity_id();
    add_source::with_form(id, |form| form.binding().map(|bound| bound.provider))
}

fn stored_provider(h: &Harness, id: &str) -> Option<String> {
    h.store
        .snapshot()
        .account_sources
        .get(id)
        .map(|source| source.harness_key.clone())
}

#[gpui::test]
fn an_account_is_added_to_the_provider_on_screen(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    show(&mut h, provider("claude"));
    let providers = [
        ("claude", v1::HarnessConnection::Connected),
        ("opencode", v1::HarnessConnection::Connected),
    ];
    register_only(&mut h, &providers);
    h.click("unified-sources-add-local-cli");
    assert!(matches!(
        local_login_state(h.session.entity_id()),
        LocalLoginUiState::Launching { target_label, .. } if target_label == "claude"
    ));
    // The login shows as pending at once, which publishes the store's own registry over the edited one.
    register_only(&mut h, &providers);
    h.click("pools-add-source");
    fill_form(&mut h, "first");
    h.click("add-source-submit-custom");
    h.drive();
    assert_eq!(
        stored_provider(&h, "claude-first").as_deref(),
        Some("claude")
    );

    register_only(
        &mut h,
        &[
            ("claude", v1::HarnessConnection::Connected),
            ("opencode", v1::HarnessConnection::Connected),
        ],
    );
    h.click("add-account-provider-opencode");
    assert_eq!(
        page(&h),
        add_account("opencode"),
        "the page follows the form"
    );
    assert_eq!(
        typed(&mut h),
        ["", "", ""],
        "a stored draft leaves an empty form"
    );
    fill_form(&mut h, "second");
    h.click("add-source-submit-custom");
    h.drive();
    assert_eq!(
        stored_provider(&h, "opencode-second").as_deref(),
        Some("opencode")
    );
}

#[gpui::test]
fn an_open_draft_keeps_its_provider_when_the_registry_changes(cx: &mut TestAppContext) {
    use v1::HarnessConnection::Connected;
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    show(&mut h, provider("claude"));
    register_only(&mut h, &[("claude", Connected)]);
    h.click("pools-add-source");
    fill_form(&mut h, "drafted");
    let draft = typed(&mut h);

    ui_state().lock().selected_harness = "codex".to_owned();
    register_only(&mut h, &[("claude", Connected), ("codex", Connected)]);
    assert_eq!(bound_provider(&h), Some("claude"));
    assert_eq!(typed(&mut h), draft);
    h.click("add-source-submit-custom");
    h.drive();
    assert_eq!(
        stored_provider(&h, "claude-drafted").as_deref(),
        Some("claude")
    );
}

#[gpui::test]
fn edits_made_while_an_account_is_being_added_are_kept(cx: &mut TestAppContext) {
    use v1::HarnessConnection::Connected;
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    show(&mut h, provider("claude"));
    register_only(&mut h, &[("claude", Connected)]);
    h.click("pools-add-source");
    fill_form(&mut h, "sent");
    h.click("add-source-submit-custom");
    let endpoint = input(&mut h, Field::Address(Way::Custom));
    endpoint.update(&mut h.vcx, |input, cx| {
        input.set_text("https://second.example", cx);
    });
    h.drive();
    assert_eq!(
        stored_provider(&h, "claude-sent").as_deref(),
        Some("claude")
    );
    assert_eq!(typed(&mut h), ["sent", "https://second.example", ""]);
}

#[gpui::test]
fn choosing_another_provider_drops_what_belonged_to_the_first(cx: &mut TestAppContext) {
    use v1::HarnessConnection::Connected;
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    show(&mut h, provider("claude"));
    register_only(&mut h, &[("claude", Connected), ("codex", Connected)]);
    h.click("pools-add-source");
    fill_form(&mut h, "drafted");
    let draft = typed(&mut h);

    show(&mut h, provider("codex"));
    assert!(
        !h.shows("add-source-submit-custom"),
        "browsing leaves the form"
    );
    show(&mut h, provider("claude"));
    h.click("pools-add-source");
    assert_eq!(
        typed(&mut h),
        draft,
        "the same provider gets its draft back"
    );

    h.click("add-account-provider-codex");
    assert_eq!(bound_provider(&h), Some("codex"));
    assert_eq!(typed(&mut h), ["drafted", "", ""]);
}

#[gpui::test]
fn a_draft_whose_provider_vanished_is_kept_but_not_sent(cx: &mut TestAppContext) {
    use v1::HarnessConnection::{Connected, Disabled};
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    let session_id = h.session.entity_id();
    show(&mut h, provider("codex"));
    register_only(&mut h, &[("codex", Connected)]);
    h.click("pools-add-source");
    fill_form(&mut h, "late");
    let draft = typed(&mut h);

    for registry in [
        &[("claude", Connected)][..],
        &[][..],
        &[("claude", Connected), ("codex", Disabled)][..],
    ] {
        register_only(&mut h, registry);
        assert_eq!(bound_provider(&h), Some("codex"));
        assert_eq!(typed(&mut h), draft);
        h.click("add-source-submit-custom");
        h.click("add-account-sign-in");
    }
    let refusal = h.session.read_with(&h.vcx, |s, _| {
        let codex =
            account_setup::ProviderBinding::new(&registry(&[("codex", Connected)]), "codex")
                .expect("codex takes accounts");
        assert!(
            codex
                .refusal(&s.snapshot)
                .is_some_and(|why| why.contains("turned off"))
        );
        codex.refusal(&registry(&[("claude", Connected)]))
    });
    assert_eq!(
        refusal.as_deref(),
        Some(
            "Codex is no longer available on this machine. Pick another provider, or try again when it is back."
        )
    );

    h.drive();
    assert_eq!(h.sent("add_account_source"), 0);
    assert_eq!(h.sent("launch_local_account_login"), 0);

    register_only(&mut h, &[("codex", Connected)]);
    h.click("add-source-submit-custom");
    h.drive();
    assert_eq!(stored_provider(&h, "codex-late").as_deref(), Some("codex"));
    assert!(matches!(
        add_source_submission_state(session_id),
        AddSourceSubmissionState::Succeeded { .. }
    ));
}

#[gpui::test]
fn the_first_account_can_be_added_with_an_empty_registry(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    show(&mut h, SettingsPage::Accounts);
    register_only(&mut h, &[]);
    assert!(h.shows("first-account-claude"));
    assert!(h.shows("first-account-local_v1"));
    h.click("first-account-codex");
    fill_form(&mut h, "very-first");
    h.click("add-source-submit-custom");
    h.drive();
    assert_eq!(h.sent("add_account_source"), 1);
    assert_eq!(
        stored_provider(&h, "codex-very-first").as_deref(),
        Some("codex")
    );

    register_only(&mut h, &[]);
    h.click("add-account-cancel");
    assert_eq!(page(&h), SettingsPage::Accounts);
    assert!(h.shows("first-account-codex"), "closing returns to setup");
    h.edit_snapshot(|snapshot| {
        Arc::make_mut(&mut snapshot.accounts).insert(
            "very-first".to_owned(),
            v1::Account {
                harness_key: "opencode".to_owned(),
                ..Default::default()
            },
        );
    });
    assert!(
        h.shows("accounts-row-very-first"),
        "an account without a registry row is still shown"
    );
}

#[gpui::test]
fn a_sign_in_never_reuses_another_providers_source(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    let session_id = h.session.entity_id();
    h.edit_snapshot(|snapshot| {
        Arc::make_mut(&mut snapshot.account_sources).insert(
            "shared".to_owned(),
            v1::AccountSource {
                harness_key: "codex".to_owned(),
                ..Default::default()
            },
        );
    });
    h.session.update(&mut h.vcx, |s, cx| {
        trigger_local_account_login(s, "shared", "claude", None, None, cx);
    });
    h.drive();
    assert!(matches!(
        local_login_state(session_id),
        LocalLoginUiState::Failed { message, .. } if message.contains("already belongs to a Codex")
    ));
    assert_eq!(h.sent("launch_local_account_login"), 0);
}

#[gpui::test]
fn the_first_account_can_be_added_with_only_available_providers(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    show(&mut h, SettingsPage::Accounts);
    register_only(
        &mut h,
        &[
            ("cursor", v1::HarnessConnection::Available),
            ("claude", v1::HarnessConnection::Available),
            ("opencode", v1::HarnessConnection::Available),
        ],
    );
    assert!(!h.shows("first-account-cursor"), "it takes no accounts");
    h.click("first-account-opencode");
    assert_eq!(page(&h), add_account("opencode"));
    fill_form(&mut h, "starter");
    h.click("add-source-submit-custom");
    h.drive();
    assert_eq!(
        stored_provider(&h, "opencode-starter").as_deref(),
        Some("opencode")
    );
    h.click("add-account-cancel");

    register_only(&mut h, &[("cursor", v1::HarnessConnection::Available)]);
    assert!(
        h.shows("first-account-claude"),
        "the host needs no registry row"
    );
    h.click("accounts-other");
    assert_eq!(page(&h), SettingsPage::OtherProviders);
}
