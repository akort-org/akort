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

fn fill_form(h: &mut Harness, id: &str) {
    let mut st = ui_state().lock();
    st.add_source_kind = v1::AccountSourceKind::Custom;
    st.add_source_id = id.to_owned();
    st.add_source_label = "Team".to_owned();
    st.add_source_upstream = "team@example.com".to_owned();
    st.add_source_endpoint = "https://proxy.example".to_owned();
    drop(st);
    h.session.update(&mut h.vcx, |_, cx| cx.notify());
    h.vcx.run_until_parked();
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
    ui_state().lock().add_source_kind = v1::AccountSourceKind::Local;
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
    fill_form(&mut h, "second");
    h.click("add-source-submit");
    h.drive();
    assert_eq!(stored_provider(&h, "second").as_deref(), Some("opencode"));
}

#[gpui::test]
fn a_provider_that_vanished_before_sending_is_refused(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    let session_id = h.session.entity_id();
    register_only(&mut h, &[("claude", v1::HarnessConnection::Connected)]);
    let draft = AddSourceDraft {
        source_id: "late".to_owned(),
        harness_key: "codex".to_owned(),
        kind: v1::AccountSourceKind::Custom,
        label: "Team".to_owned(),
        upstream_identity: "team@example.com".to_owned(),
        base_url: "https://proxy.example".to_owned(),
        secret_scheme: None,
        secret_ref_override: String::new(),
        home_path: String::new(),
    };
    h.session.update(&mut h.vcx, |s, cx| {
        submit_add_account_source(s, draft, 0, cx);
        trigger_local_account_login(s, "", "codex", None, None, cx);
    });
    h.drive();
    let refused =
        "Codex is no longer available on this machine. Pick another provider and try again.";
    assert_eq!(
        add_source_submission_state(session_id),
        AddSourceSubmissionState::Failed {
            message: refused.to_owned()
        }
    );
    assert!(matches!(
        local_login_state(session_id),
        LocalLoginUiState::Failed { message, .. } if message == refused
    ));
    assert_eq!(h.sent("add_account_source"), 0);
    assert_eq!(h.sent("launch_local_account_login"), 0);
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

    ui_state().lock().selected_harness = "codex".to_owned();
    register_only(&mut h, &[("cursor", v1::HarnessConnection::Available)]);
    assert!(!h.shows("pools-add-source"));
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
            .map(|target| (target.harness, target.provider))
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
    assert!(account_setup::check_provider(&registry(&[("claude", Disabled)]), "claude").is_err());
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
