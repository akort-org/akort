//! Accounts, usage and registry: what the page shows is what an action is sent for.

use std::sync::Arc;

use gpui::TestAppContext;

use super::*;
use crate::views::settings::test_support::Harness;

static UI: Mutex<()> = Mutex::new(());

/// Starts from default page state; hold the guard while the test runs.
fn fresh_ui() -> parking_lot::MutexGuard<'static, ()> {
    let guard = UI.lock();
    *ui_state().lock() = RoutingUiState::default();
    guard
}

fn harness_row(key: &str, connection: v1::HarnessConnection) -> v1::Harness {
    v1::Harness {
        harness_key: key.to_owned(),
        label: key.to_uppercase(),
        adapter_key: key.to_owned(),
        connection: Some(connection as i32),
        ..Default::default()
    }
}

fn registry(rows: &[(&str, v1::HarnessConnection)]) -> StoreSnapshot {
    let mut snapshot = StoreSnapshot::default();
    for (key, connection) in rows {
        Arc::make_mut(&mut snapshot.harnesses)
            .insert((*key).to_owned(), harness_row(key, *connection));
    }
    snapshot
}

fn show(h: &mut Harness, tab: RoutingTab) {
    h.session.update(&mut h.vcx, |s, cx| {
        s.open_management(Some(ManagementView::Routing(tab)), cx);
    });
    h.vcx.run_until_parked();
}

/// Leaves only `rows` registered, with no accounts or sources.
fn register_only(h: &mut Harness, rows: &[(&str, v1::HarnessConnection)]) {
    let only = registry(rows);
    h.edit_snapshot(|snapshot| {
        snapshot.harnesses = only.harnesses;
        snapshot.accounts = Arc::default();
        snapshot.account_sources = Arc::default();
    });
}

fn use_kind(h: &mut Harness, kind: v1::AccountSourceKind) {
    let id = h.session.entity_id();
    add_source::with_form(id, |form| form.kind = kind);
    h.session.update(&mut h.vcx, |_, cx| cx.notify());
    h.vcx.run_until_parked();
}

/// Types a custom-endpoint draft into the open form.
fn fill_form(h: &mut Harness, id: &str) {
    use_kind(h, v1::AccountSourceKind::Custom);
    let values = [id, "Team", "team@example.com", "https://proxy.example"];
    for (index, value) in values.into_iter().enumerate() {
        let input = h
            .session
            .update(&mut h.vcx, |_, cx| add_source::text_input(index, cx));
        input.update(&mut h.vcx, |input, cx| input.set_text(value, cx));
    }
    h.vcx.run_until_parked();
}

fn typed(h: &mut Harness) -> [String; 4] {
    std::array::from_fn(|index| {
        let input = h
            .session
            .update(&mut h.vcx, |_, cx| add_source::text_input(index, cx));
        input.read_with(&h.vcx, |input, _| input.text().to_owned())
    })
}

fn shown_provider(h: &mut Harness) -> Option<String> {
    let id = h.session.entity_id();
    h.session.read_with(&h.vcx, |s, _| {
        account_setup::page_target(&s.snapshot, id).map(|target| target.harness)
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
    show(&mut h, RoutingTab::Pools);
    register_only(
        &mut h,
        &[
            ("claude", v1::HarnessConnection::Connected),
            ("opencode", v1::HarnessConnection::Connected),
        ],
    );
    assert_eq!(ui_state().lock().selected_harness, "codex");
    h.click("unified-sources-add-local-cli");
    assert!(matches!(
        local_login_state(h.session.entity_id()),
        LocalLoginUiState::Launching { target_label, .. } if target_label == "claude"
    ));
    h.click("pools-add-source");
    use_kind(&mut h, v1::AccountSourceKind::Local);
    h.click("add-source-cli-login");
    assert!(matches!(
        local_login_state(h.session.entity_id()),
        LocalLoginUiState::Launching { target_label, .. } if target_label == "claude"
    ));
    fill_form(&mut h, "first");
    h.click("add-source-submit");
    h.drive();
    assert_eq!(stored_provider(&h, "first").as_deref(), Some("claude"));

    register_only(
        &mut h,
        &[
            ("claude", v1::HarnessConnection::Connected),
            ("opencode", v1::HarnessConnection::Connected),
        ],
    );
    h.click("add-source-harness-opencode");
    let selected = ui_state().lock().selected_harness.clone();
    assert_eq!(selected, "opencode", "the page follows the form");
    assert_eq!(
        typed(&mut h),
        ["", "", "", ""],
        "a stored draft leaves an empty form"
    );
    fill_form(&mut h, "second");
    h.click("add-source-submit");
    h.drive();
    assert_eq!(stored_provider(&h, "second").as_deref(), Some("opencode"));
}

#[gpui::test]
fn an_open_draft_keeps_its_provider_when_the_registry_changes(cx: &mut TestAppContext) {
    use v1::HarnessConnection::Connected;
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    show(&mut h, RoutingTab::Pools);
    register_only(&mut h, &[("claude", Connected)]);
    h.click("pools-add-source");
    fill_form(&mut h, "drafted");
    let draft = typed(&mut h);

    ui_state().lock().selected_harness = "codex".to_owned();
    register_only(&mut h, &[("claude", Connected), ("codex", Connected)]);
    assert_eq!(shown_provider(&mut h).as_deref(), Some("claude"));
    assert_eq!(typed(&mut h), draft);
    h.click("add-source-submit");
    h.drive();
    assert_eq!(stored_provider(&h, "drafted").as_deref(), Some("claude"));
}

#[gpui::test]
fn choosing_another_provider_drops_what_belonged_to_the_first(cx: &mut TestAppContext) {
    use v1::HarnessConnection::Connected;
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    let id = h.session.entity_id();
    show(&mut h, RoutingTab::Pools);
    register_only(&mut h, &[("claude", Connected), ("codex", Connected)]);
    ui_state().lock().selected_harness = "claude".to_owned();
    register_only(&mut h, &[("claude", Connected), ("codex", Connected)]);
    h.click("pools-add-source");
    fill_form(&mut h, "drafted");
    let draft = typed(&mut h);

    h.session.update(&mut h.vcx, |_, cx| {
        account_setup::select_provider("codex", cx);
    });
    h.vcx.run_until_parked();
    assert!(!add_source::is_open(id), "browsing closes the form");
    h.session.update(&mut h.vcx, |_, cx| {
        account_setup::select_provider("claude", cx);
    });
    h.vcx.run_until_parked();
    h.click("pools-add-source");
    assert_eq!(
        typed(&mut h),
        draft,
        "the same provider gets its draft back"
    );

    h.click("add-source-harness-codex");
    assert_eq!(shown_provider(&mut h).as_deref(), Some("codex"));
    assert_eq!(typed(&mut h), ["drafted", "Team", "", ""]);
}

#[gpui::test]
fn a_draft_whose_provider_vanished_is_kept_but_not_sent(cx: &mut TestAppContext) {
    use v1::HarnessConnection::{Connected, Disabled};
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    let session_id = h.session.entity_id();
    show(&mut h, RoutingTab::Pools);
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
        assert_eq!(shown_provider(&mut h).as_deref(), Some("codex"));
        assert_eq!(typed(&mut h), draft);
        h.click("add-source-submit");
        h.click("unified-sources-add-local-cli");
        use_kind(&mut h, v1::AccountSourceKind::Local);
        h.click("add-source-cli-login");
        use_kind(&mut h, v1::AccountSourceKind::Custom);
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
    h.click("add-source-submit");
    h.drive();
    assert_eq!(stored_provider(&h, "late").as_deref(), Some("codex"));
    assert!(matches!(
        add_source_submission_state(session_id),
        AddSourceSubmissionState::Succeeded { .. }
    ));
}

#[gpui::test]
fn the_first_account_can_be_added_with_an_empty_registry(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    show(&mut h, RoutingTab::Pools);
    register_only(&mut h, &[]);
    assert!(h.shows("first-account-claude"));
    assert!(h.shows("first-account-local_v1"));
    h.click("first-account-codex");
    fill_form(&mut h, "very-first");
    h.click("add-source-submit");
    h.drive();
    assert_eq!(h.sent("add_account_source"), 1);
    assert_eq!(stored_provider(&h, "very-first").as_deref(), Some("codex"));

    register_only(&mut h, &[]);
    h.click("pools-add-source");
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
    assert_eq!(
        shown_provider(&mut h).as_deref(),
        Some("opencode"),
        "an account without a registry row is still shown"
    );
}

#[gpui::test]
fn role_rules_that_appear_while_editing_are_not_overwritten(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    let session_id = h.session.entity_id();
    let role = "implementer".to_owned();
    show(&mut h, RoutingTab::Roles);
    let saves = h.sent("set_fallback_policy");
    let was_on = {
        let mut st = ui_state().lock();
        let draft = st
            .role_drafts
            .get_mut(&(session_id, role.clone()))
            .expect("the page loaded a draft");
        assert_eq!(draft.base, None, "seeded without rules of its own");
        draft.on_macro_quota = !draft.on_macro_quota;
        draft.dirty = true;
        !draft.on_macro_quota
    };
    h.edit_snapshot(|snapshot| {
        Arc::make_mut(&mut snapshot.policies).insert(
            "policy-role-implementer".to_owned(),
            v1::FallbackPolicy {
                r#ref: Some(v1::Ref {
                    id: "policy-role-implementer".to_owned(),
                    revision: 7,
                    ..Default::default()
                }),
                scope: Some(v1::fallback_policy::Scope::RoleKey(role.clone())),
                trigger: Some(v1::FallbackTrigger {
                    on_macro_quota: was_on,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
    });
    h.click("chain-save");
    h.click("chain-reload");
    let st = ui_state().lock();
    let draft = &st.role_drafts[&(session_id, role)];
    assert_eq!(
        draft.base,
        Some(("policy-role-implementer".to_owned(), 7)),
        "the form now shows the saved rules"
    );
    assert_eq!(draft.on_macro_quota, was_on);
    assert!(!draft.dirty);
    drop(st);
    h.drive();
    assert_eq!(h.sent("set_fallback_policy"), saves);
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
    show(&mut h, RoutingTab::Pools);
    register_only(
        &mut h,
        &[
            ("cursor", v1::HarnessConnection::Available),
            ("claude", v1::HarnessConnection::Available),
            ("opencode", v1::HarnessConnection::Available),
        ],
    );
    assert!(
        h.shows("pools-add-source"),
        "setup starts without a selection"
    );
    h.click("master-avail-opencode");
    assert_eq!(
        h.session.read_with(&h.vcx, |s, _| s.active_management),
        Some(ManagementView::Routing(RoutingTab::Pools))
    );
    h.click("pools-add-source");
    fill_form(&mut h, "starter");
    h.click("add-source-submit");
    h.drive();
    assert_eq!(stored_provider(&h, "starter").as_deref(), Some("opencode"));
    h.click("pools-add-source");

    ui_state().lock().selected_harness = "codex".to_owned();
    register_only(&mut h, &[("cursor", v1::HarnessConnection::Available)]);
    assert!(!h.shows("pools-add-source"));
    assert!(
        h.shows("first-account-claude"),
        "the host needs no registry row"
    );
    h.click("pools-open-registry");
    assert_eq!(
        h.session.read_with(&h.vcx, |s, _| s.active_management),
        Some(ManagementView::Routing(RoutingTab::Registry))
    );
}

#[test]
fn one_resolver_picks_the_selection_then_connected_then_supported() {
    use v1::HarnessConnection::{Available, Connected, Disabled};
    let resolve = |rows: &[(&str, v1::HarnessConnection)], selected: &str| {
        account_setup::resolve_account_target(&registry(rows), selected)
            .map(|target| (target.harness, target.binding.map(|b| b.provider)))
    };
    let mixed = [
        ("cursor", Available),
        ("claude", Available),
        ("grok", Connected),
    ];
    assert_eq!(resolve(&mixed, "gone"), Some(("grok".to_owned(), None)));
    assert_eq!(
        resolve(&mixed, "claude"),
        Some(("claude".to_owned(), Some("claude")))
    );
    assert_eq!(
        resolve(&mixed[..2], "gone"),
        Some(("claude".to_owned(), Some("claude")))
    );
    assert_eq!(resolve(&mixed[..1], "gone"), None);
    assert_eq!(
        resolve(&[("local-v1", Available)], "gone"),
        Some(("local-v1".to_owned(), Some("local_v1")))
    );
    let providers = |rows: &[(&str, v1::HarnessConnection)]| {
        account_setup::setup_choices(&registry(rows))
            .into_iter()
            .map(|choice| choice.provider)
            .collect::<Vec<_>>()
    };
    assert_eq!(providers(&[]), akort_proto::ACCOUNT_PROVIDERS);
    assert_eq!(providers(&mixed), ["claude"]);
    assert!(!providers(&[("claude", Disabled)]).contains(&"claude"));
}

#[gpui::test]
fn live_users_see_no_controls_that_only_change_the_page(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    for live in [true, false] {
        let mut h = Harness::open(cx, live);
        show(&mut h, RoutingTab::Pools);
        assert_eq!(h.shows("pools-handoff-preference"), !live);
        show(&mut h, RoutingTab::Roles);
        assert_eq!(h.shows("roles-pool-rules"), !live);
        assert_eq!(h.shows("roles-guideline-scope"), !live);
    }
}

#[gpui::test]
fn agent_usage_names_its_agent_or_says_none_is_selected(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    ui_state().lock().usage_scope = UsageScope::Thread;
    let mut h = Harness::open(cx, true);
    show(&mut h, RoutingTab::Usage);
    assert!(!h.shows("usage-agent-empty"));
    h.session.read_with(&h.vcx, |s, _| {
        let (id, title) = usage::measured_agent(s).expect("coordinator is measured");
        assert_eq!(s.coordinator_agent_id(), Some(id.clone()));
        assert_eq!(s.snapshot.agents[&id].title, title);
        assert!(!s.snapshot.usage_samples.is_empty());
        for nobody in [None, Some("")] {
            assert_eq!(
                scoped_delegation_efficiency(&s.snapshot, UsageScope::Thread, nobody, None, "")
                    .actual_total_tokens,
                0,
                "no agent never means the whole workspace"
            );
        }
        assert_eq!(
            scoped_delegation_efficiency(&s.snapshot, UsageScope::Provider, None, None, "")
                .actual_total_tokens,
            0
        );
    });

    h.session.update(&mut h.vcx, |s, cx| {
        s.active_mission_id = String::new();
        s.inline_agent = None;
        s.selected_agent_id = None;
        cx.notify();
    });
    h.vcx.run_until_parked();
    assert!(h.shows("usage-agent-empty"));
}

#[test]
fn an_empty_registry_says_why_it_is_empty() {
    use v1::HarnessConnection::{Connected, Disabled};
    let (none, _) = registry::nothing_to_connect(&StoreSnapshot::default());
    assert_eq!(none, "No providers registered");
    let (title, body) =
        registry::nothing_to_connect(&registry(&[("claude", Connected), ("codex", Connected)]));
    assert_eq!(title, "No other providers to connect");
    assert_eq!(
        body,
        "2 providers are already connected. Manage them under Accounts."
    );
    let (off, _) = registry::nothing_to_connect(&registry(&[("claude", Disabled)]));
    assert_eq!(off, "Every provider is turned off");
}
