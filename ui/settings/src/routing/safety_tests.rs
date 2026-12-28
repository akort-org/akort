//! Accounts, usage and registry: what the page shows is what an action is sent for.

use std::sync::Arc;

use akort_client::ProviderListing;
use gpui::TestAppContext;

use super::state::RoutingUiState;
use super::*;
use crate::settings::test_support::Harness;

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

fn described(key: &str, label: &str, hooks: v1::ProviderHooks) -> v1::ProviderDescriptor {
    v1::ProviderDescriptor {
        provider_key: key.to_owned(),
        harness_key: key.replace('_', "-"),
        label: label.to_owned(),
        account_label: label.to_owned(),
        hooks: Some(hooks),
        ..Default::default()
    }
}

const SIGNS_IN: v1::ProviderHooks = v1::ProviderHooks {
    auth_import: true,
    identity: true,
    browser_login: true,
    endpoint: false,
    isolated_home: true,
    endpoint_accepts_stored_key: false,
    login_paste_code: false,
};

const NO_HOOKS: v1::ProviderHooks = v1::ProviderHooks {
    auth_import: false,
    identity: false,
    browser_login: false,
    endpoint: false,
    isolated_home: false,
    endpoint_accepts_stored_key: false,
    login_paste_code: false,
};

const ENDPOINT: v1::ProviderHooks = v1::ProviderHooks {
    endpoint: true,
    ..NO_HOOKS
};

fn listing(providers: Vec<v1::ProviderDescriptor>) -> ProviderListing {
    ProviderListing::Ready {
        providers: providers.into(),
        dropped: 0,
    }
}

fn five_providers() -> Vec<v1::ProviderDescriptor> {
    vec![
        described("claude", "Claude", SIGNS_IN),
        described("codex", "Codex", SIGNS_IN),
        described("antigravity", "Antigravity", SIGNS_IN),
        described("opencode", "OpenCode", SIGNS_IN),
        described("local_v1", "Local /v1", ENDPOINT),
    ]
}

fn with_hookless_provider(mut snapshot: StoreSnapshot) -> StoreSnapshot {
    let mut providers = five_providers();
    providers.push(described("nohooks", "NoHooks", NO_HOOKS));
    snapshot.provider_listing = listing(providers);
    snapshot
}

/// Registers `rows` on a host that lists the five providers.
fn registry(rows: &[(&str, v1::HarnessConnection)]) -> StoreSnapshot {
    let mut snapshot = StoreSnapshot {
        provider_listing: listing(five_providers()),
        ..Default::default()
    };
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
fn an_account_form_is_offered_only_where_the_host_takes_accounts() {
    use v1::HarnessConnection::{Available, Connected, Disabled};
    let mixed = [
        ("cursor", Available),
        ("claude", Available),
        ("grok", Connected),
        ("local-v1", Available),
    ];
    let bound_in = |snapshot: &StoreSnapshot, key: &str| {
        let target = account_setup::AccountTarget::of(snapshot, key);
        assert_eq!(target.harness, key, "the target is never swapped");
        target.binding.map(|binding| binding.provider.to_string())
    };
    let bound = |key: &str| bound_in(&registry(&mixed), key);
    let with_hookless = with_hookless_provider(registry(&mixed));
    assert_eq!(bound("grok"), None);
    assert_eq!(bound("cursor"), None);
    assert_eq!(
        bound_in(&with_hookless, "nohooks"),
        None,
        "it has no way to take one"
    );
    assert_eq!(bound("opencode").as_deref(), Some("opencode"));
    assert_eq!(bound("claude").as_deref(), Some("claude"));
    assert_eq!(bound("local-v1").as_deref(), Some("local_v1"));
    let choices = |snapshot: &StoreSnapshot| {
        account_setup::setup_choices(snapshot)
            .into_iter()
            .map(|choice| choice.provider.to_string())
            .collect::<Vec<_>>()
    };
    let providers = |rows: &[(&str, v1::HarnessConnection)]| choices(&registry(rows));
    let all = ["claude", "codex", "antigravity", "opencode", "local_v1"];
    assert_eq!(providers(&[]), all);
    assert_eq!(providers(&mixed), all, "the registry adds and orders none");
    assert_eq!(choices(&with_hookless), all);
    assert_eq!(providers(&[("claude", Disabled)]), all[1..]);
    assert_eq!(providers(&[("local-v1", Disabled)]), all[..4]);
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
    let mut h = Harness::open(cx, true);
    h.session.update(&mut h.vcx, |s, cx| {
        usage_subject::pick_scope(s, UsageScope::Thread, cx);
        s.open_management(Some(ManagementView::Usage), cx);
    });
    h.vcx.run_until_parked();
    assert!(!h.shows("usage-agent-empty"));
    h.session.read_with(&h.vcx, |s, _| {
        let (id, title) = usage_subject::measured_agent(s).expect("coordinator is measured");
        assert_eq!(s.coordinator_agent_id(), Some(id.clone()));
        assert_eq!(s.snapshot.agents[&id].title, title);
        assert!(!s.snapshot.usage_samples.is_empty());
        for scope in [UsageScope::Thread, UsageScope::Provider] {
            assert_eq!(
                scoped_delegation_efficiency(&s.snapshot, scope, "").actual_total_tokens,
                0,
                "no agent never means the whole workspace"
            );
        }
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
fn matrix_names_providers_without_live_capabilities_until_the_host_answers(
    cx: &mut TestAppContext,
) {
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
    let supports = akort_ui_session::session::SettingsAnchor::Section("supports");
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
        Some(
            "The host did not answer with live capabilities. Showing what it lists for each provider, or that it is not reported."
        )
    );

    matrix_data::record_capabilities(answered.into_iter().map(|(k, r)| (k, Ok(r))).collect());
    show(&mut h, SettingsPage::CompareProviders);
    assert!(!h.shows("matrix-built-in"));
}
