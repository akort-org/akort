//! Machines says what each machine does and offers nothing unfinished; Usage is a report outside Settings.

#[allow(dead_code, reason = "shared with tests/environments.rs")]
mod environments_support;

use std::sync::Arc;

use akort_client::shadow::atlas::{ENV_BUILD, ENV_HOME, ENV_LAB, ENV_LOCAL, ENV_STUDIO};
use akort_client::{StoreSnapshot, v1};
use akort_gpui::session::{ManagementView, PanelTab, SettingsPage};
use environments_support::Desk;
use gpui::{TestAppContext, px, size};

/// Everything the old Machines and Connect pages showed that no host can finish.
const GONE: [&str; 24] = [
    "settings-coord-toggle",
    "settings-coord-unavailable",
    "settings-coord-signin",
    "settings-coord-signin-disabled",
    "settings-coord-signout",
    "settings-coord-retry",
    "settings-coord-advanced",
    "env-coord-unavailable",
    "env-coord-signin",
    "env-ts-connect-disabled",
    "env-ts-reconnect-disabled",
    "env-ts-revoke-disabled",
    "env-direct-ip-disclosure",
    "env-direct-check-tls",
    "env-direct-check-firewall",
    "env-direct-connect-disabled",
    "env-retry-offline-disabled",
    "env-revoke-machine-disabled",
    "env-handoff-unavailable",
    "account-popover-coord-toggle",
    "account-retry-sync",
    "account-sign-in",
    "account-sign-out",
    "account-open-remote-settings",
];

fn leak(id: String) -> &'static str {
    Box::leak(id.into_boxed_str())
}

fn row(env: &str) -> &'static str {
    leak(format!("env-row-{env}"))
}

fn open_machines(desk: &mut Desk) {
    desk.vcx.simulate_resize(size(px(1440.0), px(1800.0)));
    desk.update(|s, cx| s.open_settings(SettingsPage::Machines, cx));
}

fn open_machine(desk: &mut Desk, id: &str) {
    let page = SettingsPage::Machine(id.to_owned());
    desk.update(|s, cx| s.open_settings(page, cx));
}

fn edit(desk: &mut Desk, change: impl FnOnce(&mut StoreSnapshot)) {
    desk.update(|s, cx| {
        let mut snapshot = (*s.snapshot).clone();
        snapshot.revision += 1;
        change(&mut snapshot);
        s.snapshot = Arc::new(snapshot);
        cx.notify();
    });
}

fn open_usage(desk: &mut Desk) {
    desk.update(|s, cx| s.open_management(Some(ManagementView::Usage), cx));
}

/// Usage by account; the Thread scope reads savings into the store, which would replace an edited snapshot.
fn open_account_usage(desk: &mut Desk) {
    open_usage(desk);
    desk.click("usage-scope-Account");
}

fn management(desk: &Desk) -> Option<ManagementView> {
    desk.session
        .read_with(&desk.vcx, |s, _| s.active_management)
}

fn assert_nothing_dead(desk: &mut Desk, at: &str) {
    for id in GONE {
        assert!(!desk.shows(id), "{at}: {id}");
    }
}

#[gpui::test]
fn online_and_offline_machines_are_grouped_and_say_what_runs(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, true);
    open_machines(&mut desk);
    let offline = desk.bounds("env-group-offline").expect("offline group");
    let online = desk.bounds("env-group-online").expect("online group");
    assert!(online.bottom() < offline.top());
    for id in [ENV_LOCAL, ENV_STUDIO, ENV_LAB, ENV_HOME] {
        assert!(
            online.contains(&desk.bounds(row(id)).expect(id).center()),
            "{id}"
        );
    }
    let build = desk.bounds(row(ENV_BUILD)).expect("build host");
    assert!(offline.contains(&build.center()));
    let local = desk.bounds(row(ENV_LOCAL)).expect("this machine");
    let studio = desk.bounds(row(ENV_STUDIO)).expect("studio");
    assert!(local.top() < studio.top(), "this machine comes first");
    assert!(desk.shows(leak(format!("env-running-{ENV_LAB}:Nothing running"))));
    assert!(desk.shows("env-connect-note"));
}

#[gpui::test]
fn an_agent_counts_on_the_machine_it_runs_on(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, true);
    edit(&mut desk, |snapshot| {
        let root = Some("lab-root".to_owned());
        let agent = |id: &str, parent: Option<String>, host: &str| v1::Agent {
            r#ref: Some(v1::Ref {
                id: id.to_owned(),
                ..Default::default()
            }),
            parent_id: parent,
            state: Some(v1::AgentState::Running as i32),
            execution_environment_id: host.to_owned(),
            ..Default::default()
        };
        let agents = Arc::make_mut(&mut snapshot.agents);
        agents.clear();
        agents.insert("lab-root".to_owned(), agent("lab-root", None, ENV_LOCAL));
        agents.insert("lab-child".to_owned(), agent("lab-child", root, ENV_LAB));
        let missions = Arc::make_mut(&mut snapshot.missions);
        missions.clear();
        missions.insert(
            "lab-thread".to_owned(),
            v1::Mission {
                title: "Lab thread".to_owned(),
                root_id: "lab-root".to_owned(),
                counts: Some(v1::AgentCounts {
                    running: 2,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
    });
    open_machines(&mut desk);
    for (id, label) in [
        (ENV_LOCAL, "1 thread running"),
        (ENV_LAB, "1 thread running"),
        (ENV_STUDIO, "Nothing running"),
    ] {
        assert!(
            desk.shows(leak(format!("env-running-{id}:{label}"))),
            "{id}"
        );
    }
    open_machine(&mut desk, ENV_LAB);
    assert!(desk.shows("env-threads") && !desk.shows("env-threads-empty"));
    open_machine(&mut desk, ENV_STUDIO);
    assert!(desk.shows("env-threads-empty") && !desk.shows("env-threads"));
}

#[gpui::test]
fn search_narrows_the_machines_and_says_when_none_match(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, true);
    open_machines(&mut desk);
    desk.click("env-search");
    desk.vcx.simulate_input("STUD");
    desk.settle();
    assert!(desk.shows(row(ENV_STUDIO)));
    assert!(!desk.shows(row(ENV_LAB)) && !desk.shows("env-group-offline"));
    desk.vcx.simulate_input("zz");
    desk.settle();
    assert!(desk.shows("env-no-match") && desk.shows("env-search"));
    assert!(!desk.shows("env-group-online"));
}

#[gpui::test]
fn one_machine_needs_no_search_and_none_is_said_plainly(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, true);
    edit(&mut desk, |snapshot| {
        Arc::make_mut(&mut snapshot.environments).retain(|id, _| id == ENV_LOCAL);
    });
    open_machines(&mut desk);
    assert!(desk.shows(row(ENV_LOCAL)) && !desk.shows("env-search"));
    edit(&mut desk, |snapshot| snapshot.environments = Arc::default());
    assert!(desk.shows("env-no-machines") && !desk.shows("env-no-match"));
}

#[gpui::test]
fn a_row_opens_its_machine_and_an_unknown_one_is_reported(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, true);
    open_machines(&mut desk);
    desk.click(row(ENV_STUDIO));
    let page = desk
        .session
        .read_with(&desk.vcx, |s, _| s.settings_page.clone());
    assert_eq!(page, SettingsPage::Machine(ENV_STUDIO.to_owned()));
    assert!(desk.shows("env-state:Online") && desk.shows("env-state:In use"));
    assert!(desk.shows("env-state:Standby") && desk.shows("env-route-3"));

    open_machine(&mut desk, ENV_BUILD);
    assert!(desk.shows("env-state:Offline") && desk.shows("env-state:Standby"));
    assert!(!desk.shows("env-state:In use"), "nothing is in use offline");

    open_machine(&mut desk, "env-gone");
    assert!(desk.shows("env-machine-missing") && !desk.shows("env-machine"));
}

#[gpui::test]
fn addresses_and_active_roots_need_developer_mode(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, true);
    for dev in [false, true] {
        desk.update(|s, _| s.dev_mode = dev);
        open_machine(&mut desk, ENV_STUDIO);
        for id in ["env-route-address-0", "env-active-roots"] {
            assert_eq!(desk.shows(id), dev, "{id}");
        }
    }
}

#[gpui::test]
fn nothing_unfinished_is_offered_on_any_backend(cx: &mut TestAppContext) {
    for shadow in [false, true] {
        let mut desk = Desk::open(cx, shadow);
        desk.host.answer(vec![v1::Device {
            label: "Field tablet".to_owned(),
            platform_key: "android".to_owned(),
            ..Default::default()
        }]);
        open_machines(&mut desk);
        assert!(desk.shows("env-device-:Android, never connected"));
        assert_nothing_dead(&mut desk, "machines");
        for id in [ENV_STUDIO, ENV_BUILD] {
            open_machine(&mut desk, id);
            assert_nothing_dead(&mut desk, id);
        }
        desk.update(|s, cx| s.toggle_account_popover(cx));
        assert!(desk.shows("account-popover-card"));
        assert_nothing_dead(&mut desk, "popover");
    }
}

#[gpui::test]
fn usage_stands_outside_settings_and_escape_returns_to_the_thread(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, true);
    desk.update(|s, cx| s.open_settings(SettingsPage::Accounts, cx));
    desk.click("accounts-usage");
    assert_eq!(management(&desk), Some(ManagementView::Usage));
    assert!(desk.shows("usage-scroll") && desk.shows("rail-new-mission"));
    assert!(!desk.shows("settings-rail") && !desk.shows("settings-scroll"));
    desk.vcx.simulate_keystrokes("escape");
    desk.settle();
    assert_eq!(management(&desk), None);
    desk.session.read_with(&desk.vcx, |s, _| {
        assert!(!s.settings_open);
        assert_eq!(s.active_tab, PanelTab::Tree);
    });
}

#[gpui::test]
fn every_scope_names_what_it_measures(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, true);
    open_usage(&mut desk);
    let (thread, agent) = desk.session.read_with(&desk.vcx, |s, _| {
        let root = s.coordinator_agent_id().expect("a coordinator");
        let thread = s.active_mission().expect("a thread").title.clone();
        (thread, s.snapshot.agents[&root].title.clone())
    });
    assert!(desk.shows(leak(format!("usage-subject:{thread}"))));
    assert!(!desk.shows("usage-account") && !desk.shows("usage-provider"));
    desk.click("usage-scope-Agent");
    assert!(desk.shows(leak(format!("usage-subject:{agent}"))));
    desk.click("usage-scope-Account");
    assert!(desk.shows("usage-account") && !desk.shows("usage-provider"));
    desk.click("usage-scope-Provider");
    assert!(desk.shows("usage-provider") && !desk.shows("usage-account"));
    for scope in ["Thread", "Agent", "Account", "Provider"] {
        desk.click(leak(format!("usage-scope-{scope}")));
        let tokens = desk.bounds("usage-breakdown").expect(scope);
        let last = desk.bounds("usage-calculation").expect(scope);
        assert!(
            tokens.bottom() < last.top(),
            "{scope}: the method comes last"
        );
    }
}

/// Two accounts of one provider, `a-one` used last, and one of another that was never used.
fn measured_accounts(snapshot: &mut StoreSnapshot) {
    let accounts = Arc::make_mut(&mut snapshot.accounts);
    let usage = Arc::make_mut(&mut snapshot.usage_samples);
    let stamp = usage.values().find_map(|sample| sample.occurred_at);
    let stamp = stamp.expect("the demo usage is dated");
    accounts.clear();
    usage.clear();
    for (key, harness, tokens) in [
        ("a-one", "claude", 1_000),
        ("a-two", "claude", 2_000),
        ("b-idle", "codex", 0),
    ] {
        accounts.insert(
            key.to_owned(),
            v1::Account {
                harness_key: harness.to_owned(),
                label: key.to_owned(),
                ..Default::default()
            },
        );
        if tokens > 0 {
            usage.insert(
                key.to_owned(),
                v1::UsageSample {
                    account_key: key.to_owned(),
                    agent_id: format!("agent-{key}"),
                    input_tokens: tokens,
                    occurred_at: Some({
                        let mut at = stamp;
                        at.seconds -= tokens as i64;
                        at
                    }),
                    ..Default::default()
                },
            );
        }
    }
    snapshot.pins = Arc::default();
    snapshot.usage_pages_complete = true;
}

#[gpui::test]
fn the_pickers_choose_an_account_and_a_provider(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, true);
    open_account_usage(&mut desk);
    edit(&mut desk, measured_accounts);
    assert!(
        desk.shows("usage-tile:Tokens:1.0K total"),
        "the account used last"
    );
    desk.click("usage-account");
    desk.click("usage-account-option-1");
    assert!(desk.shows("usage-tile:Tokens:2.0K total"));
    assert!(!desk.shows("usage-account-menu"));

    // The account without usage is unknown, never zero.
    desk.click("usage-account");
    desk.click("usage-account-option-2");
    for tile in ["Tokens", "Prompt cache", "Spend"] {
        assert!(desk.shows(leak(format!("usage-tile:{tile}:—"))), "{tile}");
    }

    // The provider that was used last comes first, and one without usage is unknown too.
    desk.click("usage-scope-Provider");
    assert!(desk.shows("usage-tile:Tokens:3.0K total"));
    desk.click("usage-provider");
    desk.click("usage-provider-option-0");
    assert!(desk.shows("usage-tile:Tokens:—"));

    // The choice survives leaving the page.
    desk.vcx.simulate_keystrokes("escape");
    desk.settle();
    open_usage(&mut desk);
    assert!(desk.shows("usage-tile:Tokens:—") && desk.shows("usage-provider"));
}

#[gpui::test]
fn the_account_of_the_open_thread_is_measured_first(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, true);
    open_account_usage(&mut desk);
    edit(&mut desk, measured_accounts);
    let root = desk
        .session
        .read_with(&desk.vcx, |s, _| s.coordinator_agent_id())
        .expect("a coordinator");
    edit(&mut desk, |snapshot| {
        let pin = v1::Pin {
            account_key: "a-two".to_owned(),
            ..Default::default()
        };
        Arc::make_mut(&mut snapshot.pins).insert(root, pin);
    });
    assert!(desk.shows("usage-tile:Tokens:2.0K total"));
}

#[gpui::test]
fn escape_closes_the_picker_before_the_page(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, true);
    open_usage(&mut desk);
    desk.click("usage-scope-Account");
    desk.click("usage-account");
    assert!(desk.shows("usage-account-menu"));
    desk.vcx.simulate_keystrokes("escape");
    desk.settle();
    assert!(!desk.shows("usage-account-menu"));
    assert_eq!(management(&desk), Some(ManagementView::Usage));

    // A menu left open never swallows the Escape of a later page.
    let menu_open = |desk: &Desk| {
        desk.session
            .read_with(&desk.vcx, |s, _| s.settings_menu.is_some())
    };
    for next in [None, Some(ManagementView::Docs)] {
        open_usage(&mut desk);
        desk.click("usage-account");
        assert!(menu_open(&desk));
        desk.update(|s, cx| s.open_management(next, cx));
        assert!(!menu_open(&desk));
    }
    desk.vcx.simulate_keystrokes("escape");
    desk.settle();
    assert_eq!(management(&desk), None);
}

#[gpui::test]
fn nothing_to_measure_is_said_and_never_shown_as_zero(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, true);
    open_account_usage(&mut desk);
    desk.update(|s, cx| {
        let snapshot = StoreSnapshot {
            environment_id: s.snapshot.environment_id.clone(),
            usage_pages_complete: true,
            ..StoreSnapshot::default()
        };
        s.snapshot = Arc::new(snapshot);
        s.active_mission_id = String::new();
        cx.notify();
    });
    for (scope, empty) in [
        ("Thread", "usage-thread-empty"),
        ("Agent", "usage-agent-empty"),
        ("Account", "usage-account-empty"),
        ("Provider", "usage-provider-empty"),
    ] {
        desk.click(leak(format!("usage-scope-{scope}")));
        assert!(desk.shows(empty), "{scope}");
        assert!(!desk.shows("usage-breakdown"), "{scope}");
    }
}

#[gpui::test]
fn a_narrow_window_clips_neither_page(cx: &mut TestAppContext) {
    let mut desk = Desk::open(cx, true);
    let long = "Claude work account for the whole infrastructure team in Istanbul";
    open_account_usage(&mut desk);
    edit(&mut desk, |snapshot| {
        for account in Arc::make_mut(&mut snapshot.accounts).values_mut() {
            account.label = long.to_owned();
        }
        let machines = Arc::make_mut(&mut snapshot.environments);
        machines.get_mut(ENV_STUDIO).expect("studio").name = long.repeat(2);
    });
    desk.vcx.simulate_resize(size(px(620.0), px(1600.0)));
    let inside = |desk: &mut Desk, id: &'static str| {
        let bounds = desk.bounds(id).unwrap_or_else(|| panic!("{id}"));
        assert!(
            bounds.left() >= px(0.0) && bounds.right() <= px(620.0),
            "{id}: {bounds:?}"
        );
    };
    let picker = desk.bounds("usage-account").expect("the picker");
    assert!(picker.size.width > px(300.0), "it shows the long name");
    inside(&mut desk, "usage-account");
    desk.update(|s, cx| s.open_settings(SettingsPage::Machines, cx));
    for id in ["env-search", row(ENV_STUDIO), "env-connect-note"] {
        inside(&mut desk, id);
    }
    open_machine(&mut desk, ENV_STUDIO);
    for id in ["env-state:Online", "env-route-0", "env-state:In use"] {
        inside(&mut desk, id);
    }
    open_usage(&mut desk);
    for scope in ["Thread", "Agent", "Account", "Provider"] {
        let tab = leak(format!("usage-scope-{scope}"));
        inside(&mut desk, tab);
        desk.click(tab);
        inside(&mut desk, "usage-breakdown");
        inside(&mut desk, "usage-calculation");
    }
}
