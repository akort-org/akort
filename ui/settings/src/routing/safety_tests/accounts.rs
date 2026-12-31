//! Accounts: a draft or sign-in is only ever sent for the provider it was made for.

use super::*;

use super::add_source::{Field, Way};

const TYPED: [Field; 3] = [
    Field::Name,
    Field::Address(Way::Proxy),
    Field::SecretRef(Way::Proxy),
];

fn input(h: &mut Harness, field: Field) -> Entity<TextInput> {
    h.session
        .update(&mut h.vcx, |_, cx| add_source::text_input(field, None, cx))
}

/// Types a proxy draft into the open form.
fn fill_form(h: &mut Harness, name: &str) {
    if !h.shows("add-source-submit-proxy") {
        h.click("add-way-proxy");
    }
    for (field, value) in TYPED.into_iter().zip([name, "https://proxy.example", ""]) {
        let input = input(h, field);
        input.update(&mut h.vcx, |input, cx| input.set_text(value, cx));
    }
    h.vcx.run_until_parked();
    if bound_provider(h).as_deref() == Some("claude") {
        for (paste, key) in [
            ("add-proxy-management-key-paste", "manage-1"),
            ("add-proxy-client-key-paste", "client-1"),
        ] {
            let item = gpui::ClipboardItem::new_string(key.to_owned());
            h.vcx.write_to_clipboard(item);
            h.click(paste);
        }
        return;
    }
    let id = h.session.entity_id();
    if add_source::with_form(id, |form| form.scheme(Way::Proxy)).is_none() {
        h.click("add-proxy-keychain");
    }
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
fn bound_provider(h: &Harness) -> Option<String> {
    let id = h.session.entity_id();
    add_source::with_form(id, |form| {
        form.binding().map(|bound| bound.provider.to_string())
    })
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
        ("antigravity", v1::HarnessConnection::Connected),
    ];
    register_only(&mut h, &providers);
    h.click("pools-add-source");
    fill_form(&mut h, "first");
    h.click("add-source-submit-proxy");
    h.drive();
    assert_eq!(
        stored_provider(&h, "claude-first").as_deref(),
        Some("claude")
    );

    register_only(
        &mut h,
        &[
            ("claude", v1::HarnessConnection::Connected),
            ("antigravity", v1::HarnessConnection::Connected),
        ],
    );
    h.click("add-account-provider-antigravity");
    assert_eq!(
        page(&h),
        add_account("antigravity"),
        "the page follows the form"
    );
    assert_eq!(
        typed(&mut h),
        ["", "", ""],
        "a stored draft leaves an empty form"
    );
    fill_form(&mut h, "second");
    h.click("add-source-submit-proxy");
    h.drive();
    assert_eq!(
        stored_provider(&h, "antigravity-second").as_deref(),
        Some("antigravity")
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
    assert_eq!(bound_provider(&h).as_deref(), Some("claude"));
    assert_eq!(typed(&mut h), draft);
    h.click("add-source-submit-proxy");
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
    h.click("add-source-submit-proxy");
    let endpoint = input(&mut h, Field::Address(Way::Proxy));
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
        !h.shows("add-source-submit-proxy"),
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
    assert_eq!(bound_provider(&h).as_deref(), Some("codex"));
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
        assert_eq!(bound_provider(&h).as_deref(), Some("codex"));
        assert_eq!(typed(&mut h), draft);
        h.click("add-source-submit-proxy");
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
    h.click("add-source-submit-proxy");
    h.drive();
    assert_eq!(stored_provider(&h, "codex-late").as_deref(), Some("codex"));
    assert!(matches!(
        add_source_submission_state(session_id),
        AddSourceSubmissionState::Succeeded { .. }
    ));
}

#[gpui::test]
fn a_renewal_of_a_provider_that_becomes_unusable_starts_nothing_else(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, false);
    h.session.update(&mut h.vcx, |s, cx| {
        s.apply_initial_view("settings-renew-paste-code")
            .expect("a known stem");
        cx.notify();
    });
    let id = h
        .session
        .read_with(&h.vcx, |s, _| s.renewals()[0].account.account_id.clone());
    let sent = h.sent("launch_local_account_login");
    assert!(h.controls.hold_provider("antigravity"));
    h.session
        .update(&mut h.vcx, |s, cx| s.refresh_account_sources(cx));
    h.drive();
    h.session.update(&mut h.vcx, |s, cx| {
        trigger_local_account_login(s, &id, "antigravity", None, None, cx);
    });
    h.drive();
    assert_eq!(h.sent("launch_local_account_login"), sent);
    h.session.read_with(&h.vcx, |s, _| {
        let [renewal] = s.renewals() else {
            panic!("one renewal");
        };
        assert!(renewal.is_for("antigravity", &id));
        assert!(s.named_sign_ins().is_empty());
    });
}

#[gpui::test]
fn sign_in_again_without_a_provider_takes_the_one_of_the_account(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    let session_id = h.session.entity_id();
    let id = "antigravity-main";
    assert_eq!(stored_provider(&h, id).as_deref(), Some("antigravity"));
    h.session.update(&mut h.vcx, |s, cx| {
        trigger_local_account_login(s, id, "", None, None, cx);
    });
    h.drive();
    assert_eq!(local_login_state(session_id), LocalLoginUiState::Idle);
    h.session.read_with(&h.vcx, |s, _| {
        let [renewal] = s.renewals() else {
            panic!("one renewal");
        };
        assert!(renewal.is_for("antigravity", id));
    });

    let sent = h.sent("launch_local_account_login");
    for (source, text) in [
        ("gone", "This machine has no account gone any more."),
        (" ", "No account was chosen."),
    ] {
        h.session.update(&mut h.vcx, |s, cx| {
            trigger_local_account_login(s, source, "", None, None, cx);
        });
        h.drive();
        assert_eq!(h.sent("launch_local_account_login"), sent);
        assert!(matches!(
            local_login_state(session_id),
            LocalLoginUiState::Failed { message, .. } if message == text
        ));
    }
}

#[gpui::test]
fn sign_in_again_says_why_this_machine_cannot_use_the_provider(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    let session_id = h.session.entity_id();
    let general = "Accounts for this provider cannot be added from Akort.";
    for (blocker, text) in [("Needs a tool. ", "Needs a tool. "), ("", general)] {
        let mut providers = five_providers();
        providers[2].hooks = Some(NO_HOOKS);
        providers[2].login_blocker = blocker.to_owned();
        list(&mut h, listing(providers));
        h.session.update(&mut h.vcx, |s, cx| {
            trigger_local_account_login(s, "antigravity-main", "antigravity", None, None, cx);
        });
        assert!(matches!(
            local_login_state(session_id),
            LocalLoginUiState::Failed { message, .. } if message == text
        ));
    }
    assert_eq!(h.sent("launch_local_account_login"), 0);
}

#[gpui::test]
fn a_renewal_with_someone_elses_login_names_that_account_and_the_way_out(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, false);
    h.session.update(&mut h.vcx, |s, cx| {
        s.apply_initial_view("settings-renew-paste-code")
            .expect("a known stem");
        cx.notify();
    });
    h.vcx.run_until_parked();
    let (id, name) = h.session.read_with(&h.vcx, |s, _| {
        let account = &s.renewals()[0].account;
        (account.account_id.clone(), account.label.clone())
    });
    let request = h
        .store
        .snapshot()
        .receipts
        .iter()
        .find_map(|(request, receipt)| {
            let session = receipt.result.as_ref()?;
            (session.kind == "local_account_login").then(|| request.clone())
        });
    let request = request.expect("the renewal's receipt");
    h.edit_snapshot(|snapshot| {
        let mut other = snapshot.account_sources[&id].clone();
        other.label = "Other".to_owned();
        Arc::make_mut(&mut snapshot.account_sources).insert("other".to_owned(), other);
        let receipts = Arc::make_mut(&mut snapshot.receipts);
        let receipt = receipts.get_mut(&request).expect("it is there");
        receipt.phase = Some(v1::ReceiptPhase::Rejected as i32);
        receipt.issue = Some(v1::Issue {
            code: Some(v1::IssueCode::GateBlocked as i32),
            blockers: Some(v1::Ref {
                kind: "account_sources".to_owned(),
                id: "other".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        });
    });
    let text = format!(
        "renewal-{id}:Already connected as Other. The account {name} was turned off. Sign in again with the right person, then turn it on."
    );
    assert!(h.shows(text.leak()));
    assert!(h.shows(format!("renewal-again-{id}").leak()));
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
    h.click("add-source-submit-proxy");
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
            ("antigravity", v1::HarnessConnection::Available),
        ],
    );
    assert!(!h.shows("first-account-cursor"), "cursor takes no accounts");
    assert!(h.shows("first-account-opencode"), "opencode takes accounts");
    h.click("first-account-antigravity");
    assert_eq!(page(&h), add_account("antigravity"));
    fill_form(&mut h, "starter");
    h.click("add-source-submit-proxy");
    h.drive();
    assert_eq!(
        stored_provider(&h, "antigravity-starter").as_deref(),
        Some("antigravity")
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

fn list(h: &mut Harness, providers: ProviderListing) {
    h.edit_snapshot(|snapshot| snapshot.provider_listing = providers);
}

#[gpui::test]
fn add_account_offers_the_hosts_providers_in_its_order(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    register_only(&mut h, &[]);
    let mut providers = five_providers();
    providers.insert(0, described("sixth", "Sixth Sense", SIGNS_IN));
    providers.push(described("nohooks", "NoHooks", NO_HOOKS));
    list(&mut h, listing(providers));
    show(&mut h, SettingsPage::AddAccount(None));
    let cards = [
        "add-account-provider-sixth",
        "add-account-provider-claude",
        "add-account-provider-codex",
        "add-account-provider-antigravity",
        "add-account-provider-opencode",
        "add-account-provider-local_v1",
    ];
    let places: Vec<_> = cards
        .iter()
        .map(|card| {
            let bounds = h.vcx.debug_bounds(card);
            let origin = bounds.unwrap_or_else(|| panic!("{card} is offered")).origin;
            (f32::from(origin.y), f32::from(origin.x))
        })
        .collect();
    assert!(places.is_sorted(), "{places:?}");
    assert!(!h.shows("add-account-provider-nohooks"));
    assert_eq!(bound_provider(&h), None, "nothing is preselected");

    h.click("add-account-provider-sixth");
    assert_eq!(bound_provider(&h).as_deref(), Some("sixth"));
    let taken = h.session.read_with(&h.vcx, |s, _| {
        add_account::name_taken_text(&s.snapshot, "sixth")
    });
    assert!(taken.starts_with("Sixth Sense already"), "{taken}");
}

#[gpui::test]
fn add_account_shows_only_the_ways_a_provider_has(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    for key in ["claude", "codex", "antigravity"] {
        show(&mut h, add_account(key));
        assert!(h.shows("add-account-sign-in"), "{key}");
        assert!(h.shows("add-way-folder"), "{key}");
        assert!(!h.shows("add-way-custom"), "{key} has no endpoint");
    }
    show(&mut h, add_account("local_v1"));
    assert!(h.shows("add-account-no-sign-in") && !h.shows("add-account-sign-in"));
    assert!(!h.shows("add-way-folder"));
    assert!(h.shows("add-custom-address"), "its form is open");
    assert!(!h.shows("add-custom-secret") && !h.shows("add-custom-keychain"));

    let keyed = v1::ProviderHooks {
        endpoint_accepts_stored_key: true,
        ..ENDPOINT
    };
    list(
        &mut h,
        listing(vec![described("local_v1", "Local /v1", keyed)]),
    );
    assert!(h.shows("add-custom-secret") && h.shows("add-custom-keychain"));
}

#[gpui::test]
fn add_account_sends_no_key_to_an_endpoint_that_takes_none(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    show(&mut h, add_account("local_v1"));
    for (field, value) in [
        (Field::Name, "Desk"),
        (Field::Address(Way::Custom), "http://127.0.0.1:9000/v1"),
    ] {
        let input = input(&mut h, field);
        input.update(&mut h.vcx, |input, cx| input.set_text(value, cx));
    }
    let id = h.session.entity_id();
    add_source::with_form(id, |form| form.toggle_scheme(Way::Custom, "keychain"));
    h.vcx.run_until_parked();
    h.click("add-source-submit-custom");
    h.drive();
    let sources = h.store.snapshot().account_sources.clone();
    let stored = sources.values().find(|source| source.label == "Desk");
    let stored = stored.expect("the endpoint is added");
    assert_eq!(stored.harness_key, "local_v1");
    assert_eq!(stored.secret_ref, None);
}

#[gpui::test]
fn add_account_says_what_blocks_a_sign_in_and_keeps_the_folder(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    show(&mut h, add_account("antigravity"));
    let name = input(&mut h, Field::Name);
    name.update(&mut h.vcx, |input, cx| input.set_text("Work", cx));
    let mut providers = five_providers();
    providers[2].login_blocker = "Antigravity is not installed.".to_owned();
    list(&mut h, listing(providers));
    assert!(h.shows("add-account-provider-antigravity"));
    assert!(h.shows("add-account-blocker:Antigravity is not installed."));
    h.click("add-account-sign-in");
    h.drive();
    assert_eq!(h.sent("launch_local_account_login"), 0);
    h.click("add-way-folder");
    assert!(h.shows("add-source-submit-folder"));

    list(&mut h, listing(five_providers()));
    assert!(!h.shows("add-account-blocker:Antigravity is not installed."));
    h.click("add-account-sign-in");
    h.drive();
    assert_eq!(h.sent("launch_local_account_login"), 1);
}

#[gpui::test]
fn add_account_shows_a_provider_this_machine_cannot_use_without_offering_it(
    cx: &mut TestAppContext,
) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    show(&mut h, add_account("antigravity"));
    let name = input(&mut h, Field::Name);
    name.update(&mut h.vcx, |input, cx| input.set_text("Work", cx));
    // The page reads a list with a blocker again, so the host holds it too.
    assert!(h.controls.hold_provider("antigravity"));
    let mut providers = five_providers();
    providers[2].hooks = Some(v1::ProviderHooks {
        identity: true,
        isolated_home: true,
        ..NO_HOOKS
    });
    providers[2].login_blocker = "Needs a tool. Install it.".to_owned();
    providers.push(described("nohooks", "NoHooks", NO_HOOKS));
    list(&mut h, listing(providers));
    assert!(h.shows("add-account-provider-antigravity:Needs a tool. Install it."));
    assert!(
        !h.shows("add-account-blocker:Needs a tool. Install it."),
        "said once"
    );
    assert!(h.shows("add-account-provider-opencode"));
    assert!(!h.shows("add-account-provider-nohooks"));
    let binding = |h: &Harness| add_source::with_form(h.session.entity_id(), |f| f.binding());
    assert_eq!(binding(&h), None, "it is not chosen any more");
    let typed = |h: &Harness| add_source::with_form(h.session.entity_id(), |f| f.name.clone());
    assert_eq!(typed(&h), "Work", "what was typed stays");
    h.click("add-account-provider-antigravity");
    h.click("add-account-sign-in");
    h.drive();
    assert_eq!(h.sent("launch_local_account_login"), 0);
    assert_eq!(binding(&h), None);

    list(&mut h, listing(five_providers()));
    assert!(binding(&h).is_some(), "its page is still open");
}

#[gpui::test]
fn add_account_and_accounts_say_why_no_provider_is_listed(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    let denied = "provider-listing:This device cannot manage accounts on this host.";
    for (missing, text) in [
        (ProviderListing::Denied, denied),
        (
            ProviderListing::Unloaded,
            "provider-listing:Loading providers…",
        ),
    ] {
        register_only(&mut h, &[]);
        list(&mut h, missing.clone());
        for page in [SettingsPage::AddAccount(None), SettingsPage::Accounts] {
            show(&mut h, page);
            list(&mut h, missing.clone());
            assert!(h.shows(text), "{text}");
            for gone in [
                "add-account-provider-claude",
                "first-account-claude",
                "add-way-proxy",
            ] {
                assert!(!h.shows(gone), "{gone} under {text}");
            }
        }
        h.edit_snapshot(|snapshot| {
            let account = v1::Account {
                harness_key: "codex".to_owned(),
                ..Default::default()
            };
            Arc::make_mut(&mut snapshot.accounts).insert("old".to_owned(), account);
        });
        assert!(h.shows("accounts-row-old") && h.shows(text));
    }
    let mut providers = listing(five_providers());
    if let ProviderListing::Ready { dropped, .. } = &mut providers {
        *dropped = 2;
    }
    list(&mut h, providers);
    let dropped = "provider-listing:Akort could not read 2 providers this host lists.";
    assert!(h.shows(dropped));
    show(&mut h, SettingsPage::AddAccount(None));
    assert!(h.shows(dropped) && h.shows("add-account-provider-claude"));
}

/// Repaints the page and says whether that read the list; an answered read clears the last error.
fn reads_the_list(h: &mut Harness) -> bool {
    h.session.update(&mut h.vcx, |s, cx| {
        s.set_last_error_for_test(Some("before".to_owned()));
        cx.notify();
    });
    h.drive();
    h.session
        .read_with(&h.vcx, |s, _| s.last_error.as_deref() != Some("before"))
}

#[gpui::test]
fn add_account_reads_a_missing_or_blocked_list_once_per_visit(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    let mut blocked = five_providers();
    blocked[0].login_blocker = "Not installed.".to_owned();
    for (providers, reads) in [
        (listing(five_providers()), false),
        (ProviderListing::Unloaded, true),
        (listing(blocked), true),
    ] {
        show(&mut h, SettingsPage::Models);
        h.drive();
        list(&mut h, providers.clone());
        h.session.update(&mut h.vcx, |s, cx| {
            s.set_last_error_for_test(Some("before".to_owned()));
            s.open_settings(SettingsPage::AddAccount(None), cx);
        });
        assert_eq!(reads_the_list(&mut h), reads, "{providers:?}");
        list(&mut h, providers.clone());
        assert!(!reads_the_list(&mut h), "a repaint does not read it again");
    }
}

#[gpui::test]
fn compare_and_provider_pages_read_an_unloaded_provider_list_once_per_visit(
    cx: &mut TestAppContext,
) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    for page in [SettingsPage::CompareProviders, provider("codex")] {
        for (providers, reads) in [
            (listing(five_providers()), false),
            (ProviderListing::Unloaded, true),
        ] {
            show(&mut h, SettingsPage::Models);
            h.drive();
            list(&mut h, providers.clone());
            h.session.update(&mut h.vcx, |s, cx| {
                s.set_last_error_for_test(Some("before".to_owned()));
                s.open_settings(page.clone(), cx);
            });
            assert_eq!(reads_the_list(&mut h), reads, "{page:?}: {providers:?}");
            list(&mut h, providers.clone());
            assert!(!reads_the_list(&mut h), "a repaint does not read it again");
        }
    }
}
