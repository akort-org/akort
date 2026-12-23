//! Accounts, usage and registry: what the page shows is what an action is sent for.

use std::sync::Arc;

use gpui::TestAppContext;

use super::state::RoutingUiState;
use super::*;
use crate::views::settings::test_support::Harness;

mod accounts;
mod captures;
mod roles;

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

fn show(h: &mut Harness, page: SettingsPage) {
    h.session
        .update(&mut h.vcx, |s, cx| s.open_settings(page, cx));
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
        show(&mut h, SettingsPage::Provider("codex".to_owned()));
        assert!(h.shows("provider-tab-agents"));
        assert!(!h.shows("pools-handoff-preference"));
        show(&mut h, SettingsPage::Models);
        for gone in ["roles-pool-rules", "roles-guideline-scope"] {
            assert!(!h.shows(gone), "{gone} has nothing behind it");
        }
    }
}

#[gpui::test]
fn agent_usage_names_its_agent_or_says_none_is_selected(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    ui_state().lock().usage_scope = UsageScope::Thread;
    let mut h = Harness::open(cx, true);
    h.session.update(&mut h.vcx, |s, cx| {
        s.open_management(Some(ManagementView::Usage), cx);
    });
    h.vcx.run_until_parked();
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

#[gpui::test]
fn built_in_capabilities_are_named_as_such_until_the_host_answers(cx: &mut TestAppContext) {
    let _ui = fresh_ui();
    let mut h = Harness::open(cx, true);
    show(&mut h, SettingsPage::CompareProviders);
    h.drive();
    assert!(!h.shows("matrix-built-in"));
    let answered = ui_state().lock().capabilities_cache.clone();
    let codex_fails = || {
        answered
            .iter()
            .map(|(key, rows)| match key.as_str() {
                "codex" => (key.clone(), Err("link down".to_owned())),
                _ => (key.clone(), Ok(rows.clone())),
            })
            .collect()
    };

    matrix_data::record_capabilities(codex_fails());
    show(&mut h, SettingsPage::CompareProviders);
    assert!(h.shows("matrix-built-in"));
    let supports = crate::session::SettingsAnchor::Section("supports");
    for (key, built_in) in [("codex", true), ("claude", false)] {
        let page = SettingsPage::Provider(key.to_owned());
        h.session.update(&mut h.vcx, |s, cx| {
            s.open_settings_at(page, supports.clone(), cx);
        });
        h.vcx.run_until_parked();
        assert!(h.shows("provider-supports-tools"), "{key}");
        assert_eq!(h.shows("provider-supports-built-in"), built_in, "{key}");
    }

    let rows = h.session.read_with(&h.vcx, |s, _| {
        build_matrix_rows(&s.snapshot, &ui_state().lock().capabilities_cache)
    });
    let unread = |keys: &[&str]| keys.iter().map(|k| (*k).to_owned()).collect();
    assert_eq!(built_in_notice(&rows, &unread(&[])), None);
    assert!(built_in_notice(&rows, &unread(&["codex"])).is_some_and(|t| t.contains("for Codex.")));
    let all: HashSet<String> = rows.iter().map(|row| row.harness_key.clone()).collect();
    assert_eq!(
        built_in_notice(&rows, &all).as_deref(),
        Some("Could not read live capabilities. Showing Akort's built-in list.")
    );

    matrix_data::record_capabilities(answered.into_iter().map(|(k, r)| (k, Ok(r))).collect());
    show(&mut h, SettingsPage::CompareProviders);
    assert!(!h.shows("matrix-built-in"));
}
