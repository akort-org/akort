//! Settings, one provider: every action reaches the account it was clicked on.

mod approvals_support;

use std::sync::Arc;

use akort_client::ScenarioInput;
use akort_client::shadow::atlas::{
    ACCOUNT_CODEX_STUDIO, ACCOUNT_CODEX_TEAM, ACCOUNT_NORTH, ACCOUNT_STUDIO_GPU, AGENT_MAP_VIEW,
    HARNESS_LOCAL_V1,
};
use akort_gpui::session::{SettingsAnchor, SettingsPage};
use akort_gpui::v1::{self, AccountLifecycleStatus as Status};
use akort_gpui::views::routing::{LocalLoginUiState, local_login_state};
use approvals_support::{Harness, open_harness, source_ref};
use gpui::{Bounds, Modifiers, MouseButton, Pixels, TestAppContext, point, px, size};
use parking_lot::Mutex;

/// The routing pages keep their open rows and tabs outside the session.
static PAGE_STATE: Mutex<()> = Mutex::new(());

const SOURCES: [&str; 2] = ["src-first", "src-second"];

fn leak(id: String) -> &'static str {
    Box::leak(id.into_boxed_str())
}

struct Page<'a> {
    h: Harness,
    cx: &'a mut TestAppContext,
}

impl<'a> Page<'a> {
    fn open(cx: &'a mut TestAppContext) -> Self {
        let h = open_harness(cx);
        let mut page = Self { h, cx };
        page.h.vcx.simulate_resize(size(px(1440.0), px(3000.0)));
        page.visit("codex", None);
        page
    }

    fn visit(&mut self, harness: &str, anchor: Option<SettingsAnchor>) {
        let target = SettingsPage::Provider(harness.to_owned());
        self.h
            .session
            .update(&mut self.h.vcx, |s, cx| match anchor {
                Some(anchor) => s.open_settings_at(target, anchor, cx),
                None => s.open_settings(target, cx),
            });
        self.h.vcx.run_until_parked();
    }

    fn has(&mut self, id: impl Into<String>) -> bool {
        self.h.vcx.debug_bounds(leak(id.into())).is_some()
    }

    fn bounds(&mut self, id: impl Into<String>) -> Bounds<Pixels> {
        let id = leak(id.into());
        self.h
            .vcx
            .debug_bounds(id)
            .unwrap_or_else(|| panic!("{id} is on screen"))
    }

    fn click(&mut self, id: impl Into<String>) {
        let center = self.bounds(id).center();
        self.h.vcx.simulate_click(center, Modifiers::none());
        self.h.vcx.run_until_parked();
    }

    fn settle(&mut self, what: &str, pred: impl Fn(&akort_client::StoreSnapshot) -> bool) {
        self.h.settle_session(self.cx, what, |s| pred(&s.snapshot));
    }

    fn inject(&mut self, event: ScenarioInput) {
        self.h
            .rt
            .block_on(self.h.controls.inject(event))
            .expect("scenario applies");
        self.h.drive_rt(self.cx);
    }

    fn sent(&self, method: &str) -> u64 {
        self.h.controls.dispatch_count(method)
    }

    fn status(&self, account: &str) -> Option<i32> {
        self.h.store.snapshot().accounts[account].status
    }

    fn agents_on(&self, account: &str) -> usize {
        self.h.store.snapshot().pins_on(account)
    }

    fn open_actions(&mut self, account: &str) {
        self.click(format!("acct-menu-{account}"));
    }

    fn overlay(&mut self, edit: impl FnOnce(&mut akort_client::StoreSnapshot)) {
        self.h.session.update(&mut self.h.vcx, |s, cx| {
            edit(Arc::make_mut(&mut s.snapshot));
            cx.notify();
        });
        self.h.vcx.run_until_parked();
    }

    fn add_sources(&mut self) {
        for (priority, id) in SOURCES.into_iter().enumerate() {
            let source = v1::AccountSource {
                harness_key: "codex".to_owned(),
                priority: priority as u32,
                ..local_source(id)
            };
            self.h
                .session
                .update(&mut self.h.vcx, |s, cx| s.add_account_source(source, cx));
        }
        self.settle("sources are listed", |s| {
            SOURCES.iter().all(|id| s.account_sources.contains_key(*id))
        });
    }

    fn settle_order(&mut self, expected: [&str; 2]) {
        self.settle(&format!("order {expected:?}"), |s| {
            s.account_sources_for_harness("codex")
                .iter()
                .filter_map(|source| source.r#ref.as_ref().map(|r| r.id.as_str()))
                .eq(expected)
        });
    }
}

fn local_source(id: &str) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: source_ref(id),
        kind: Some(v1::AccountSourceKind::Local as i32),
        harness_key: "codex".to_owned(),
        label: id.to_owned(),
        enabled: true,
        upstream_identity: format!("{id}@example.com"),
        refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
        home_path: Some(format!("/srv/akort-state/accounts/codex/{id}")),
        generation: 1,
        ..Default::default()
    }
}

#[gpui::test]
fn stopping_and_resuming_acts_on_the_clicked_account_only(cx: &mut TestAppContext) {
    let _serial = PAGE_STATE.lock();
    let mut page = Page::open(cx);
    let north = page.status(ACCOUNT_NORTH);
    page.open_actions(ACCOUNT_CODEX_TEAM);
    assert!(page.has(format!("drain-{ACCOUNT_CODEX_TEAM}")));
    assert!(!page.has(format!("drain-{ACCOUNT_NORTH}")), "one row opens");

    page.click(format!("drain-{ACCOUNT_CODEX_TEAM}"));
    page.settle("Team stops taking agents", |s| {
        s.accounts[ACCOUNT_CODEX_TEAM].status == Some(Status::AccountStatusDraining as i32)
    });
    assert_eq!(page.sent("set_account_status"), 1);
    assert_eq!(page.status(ACCOUNT_NORTH), north);

    page.open_actions(ACCOUNT_CODEX_TEAM);
    page.click(format!("drain-{ACCOUNT_CODEX_TEAM}"));
    page.settle("Team takes agents again", |s| {
        s.accounts[ACCOUNT_CODEX_TEAM].status == Some(Status::AccountStatusActive as i32)
    });
    assert_eq!(page.status(ACCOUNT_NORTH), north);
}

#[gpui::test]
fn moving_agents_off_needs_a_confirmation(cx: &mut TestAppContext) {
    let _serial = PAGE_STATE.lock();
    let mut page = Page::open(cx);
    let (north, team) = (
        page.agents_on(ACCOUNT_NORTH),
        page.agents_on(ACCOUNT_CODEX_TEAM),
    );
    assert!(north > 0 && team > 0);
    let pinned = page.h.store.snapshot().pins.clone();
    for pin in pinned.values() {
        if pin.account_key == ACCOUNT_CODEX_TEAM {
            page.inject(ScenarioInput::TurnBoundary {
                agent_id: pin.agent_id.clone(),
            });
        }
    }
    let ask = format!("force-migrate-{ACCOUNT_CODEX_TEAM}");

    page.open_actions(ACCOUNT_CODEX_TEAM);
    page.click(ask.clone());
    let confirm = page.bounds("force-confirm");
    let row = page.bounds(format!("acct-row-{ACCOUNT_CODEX_TEAM}"));
    assert!(row.contains(&confirm.center()), "asked in the row itself");
    page.click("force-cancel");
    assert!(!page.has("force-confirm"));
    page.click(ask.clone());
    page.visit("codex", None);
    assert!(!page.has("force-confirm"), "a new visit asks again");
    assert_eq!(page.sent("set_account_status"), 0);

    page.open_actions(ACCOUNT_CODEX_TEAM);
    page.click(ask);
    page.click("force-confirm");
    page.settle("Team is empty", |s| s.pins_on(ACCOUNT_CODEX_TEAM) == 0);
    assert_eq!(page.sent("set_account_status"), 1);
    assert!(
        page.agents_on(ACCOUNT_NORTH) >= north,
        "North keeps its own"
    );
    assert!(!page.has("force-confirm"));
}

#[gpui::test]
fn disconnecting_and_reconnecting_act_on_the_clicked_account(cx: &mut TestAppContext) {
    let _serial = PAGE_STATE.lock();
    let mut page = Page::open(cx);
    let others = [ACCOUNT_NORTH, ACCOUNT_CODEX_TEAM].map(|id| page.status(id));
    page.open_actions(ACCOUNT_CODEX_STUDIO);
    assert!(
        !page.has(format!("force-migrate-{ACCOUNT_CODEX_STUDIO}")),
        "no agents to move"
    );
    page.click(format!("disconnect-{ACCOUNT_CODEX_STUDIO}"));
    page.settle("Studio disconnects", |s| {
        s.accounts[ACCOUNT_CODEX_STUDIO].status == Some(Status::AccountStatusDisconnected as i32)
    });

    page.open_actions(ACCOUNT_CODEX_STUDIO);
    assert!(!page.has(format!("drain-{ACCOUNT_CODEX_STUDIO}")));
    page.click(format!("reconnect-{ACCOUNT_CODEX_STUDIO}"));
    page.settle("Studio reconnects", |s| {
        s.accounts[ACCOUNT_CODEX_STUDIO].status != Some(Status::AccountStatusDisconnected as i32)
    });
    assert_eq!(page.sent("connect_account"), 1);
    assert_eq!(
        [ACCOUNT_NORTH, ACCOUNT_CODEX_TEAM].map(|id| page.status(id)),
        others
    );
}

#[gpui::test]
fn a_folder_is_shown_only_for_the_account_it_was_reported_for(cx: &mut TestAppContext) {
    let _serial = PAGE_STATE.lock();
    let mut page = Page::open(cx);
    assert!(!page.has(format!("acct-path-{ACCOUNT_CODEX_TEAM}")));
    page.overlay(|s| {
        Arc::make_mut(&mut s.account_sources).insert(
            ACCOUNT_CODEX_TEAM.to_owned(),
            local_source(ACCOUNT_CODEX_TEAM),
        );
    });
    assert!(page.has(format!("acct-path-{ACCOUNT_CODEX_TEAM}")));
    assert!(!page.has(format!("acct-path-{ACCOUNT_NORTH}")));
}

#[gpui::test]
fn agents_and_handoffs_share_one_list(cx: &mut TestAppContext) {
    let _serial = PAGE_STATE.lock();
    let mut page = Page::open(cx);
    page.click("provider-tab-agents");
    let rows = |page: &mut Page| -> usize {
        let snapshot = page.h.store.snapshot();
        let ids: Vec<String> = snapshot.pins.keys().cloned().collect();
        ids.into_iter()
            .filter(|id| page.has(format!("pinned-row-{id}")))
            .count()
    };
    let all = [ACCOUNT_NORTH, ACCOUNT_CODEX_TEAM, ACCOUNT_CODEX_STUDIO]
        .map(|id| page.agents_on(id))
        .iter()
        .sum::<usize>();
    assert_eq!(rows(&mut page), 3);
    page.click("pools-toggle-all-pins");
    assert_eq!(rows(&mut page), all);

    page.click("provider-tab-handoffs");
    assert_eq!(rows(&mut page), 0);
    page.click("provider-tab-agents");
    page.click(format!("pinned-row-{AGENT_MAP_VIEW}"));
    page.h.session.read_with(&page.h.vcx, |s, _| {
        assert!(!s.settings_open);
        let open = s.inline_agent.as_ref().map(|a| a.agent_id.as_str());
        assert_eq!(open, Some(AGENT_MAP_VIEW));
    });
}

#[gpui::test]
fn switching_back_moves_that_agent_and_stays_on_the_page(cx: &mut TestAppContext) {
    let _serial = PAGE_STATE.lock();
    let mut page = Page::open(cx);
    page.click("provider-tab-agents");
    page.inject(ScenarioInput::QuotaReset {
        account_key: ACCOUNT_CODEX_STUDIO.to_owned(),
    });
    let before = page.h.store.snapshot().pins[AGENT_MAP_VIEW].generation;
    page.click(format!("pin-switch-back-{AGENT_MAP_VIEW}"));
    page.settle("the agent is back", |s| {
        s.pins[AGENT_MAP_VIEW].generation > before
    });
    assert_eq!(page.sent("failback"), 1);
    assert!(page.has("provider-tab-agents"));
}

#[gpui::test]
fn the_sign_in_order_keeps_every_action(cx: &mut TestAppContext) {
    let _serial = PAGE_STATE.lock();
    let mut page = Page::open(cx);
    assert!(!page.has("unified-sources-refresh"));
    page.click("provider-sign-in-order");
    assert!(page.has("unified-sources-refresh"));
    page.add_sources();
    let [first, second] = SOURCES;

    page.click(format!("source-move-down-{first}"));
    page.settle_order([second, first]);
    page.click(format!("source-move-up-{first}"));
    page.settle_order([first, second]);

    let from = page.bounds(format!("source-drag-{first}")).center();
    let to = page.bounds(format!("unified-drop-{second}")).center();
    let vcx = &mut page.h.vcx;
    vcx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
    vcx.simulate_mouse_move(
        from + point(px(0.0), px(12.0)),
        MouseButton::Left,
        Modifiers::none(),
    );
    vcx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
    vcx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
    vcx.run_until_parked();
    page.settle_order([second, first]);
    assert_eq!(page.sent("reorder_account_sources"), 3);

    page.click(format!("source-toggle-{first}"));
    page.settle("only the first is turned off", |s| {
        !s.account_sources[first].enabled && s.account_sources[second].enabled
    });

    let session_id = page.h.session.entity_id();
    page.click(format!("source-cli-login-{second}"));
    assert!(matches!(
        local_login_state(session_id),
        LocalLoginUiState::Launching { target_label, .. } if target_label == second
    ));

    page.click(format!("source-toggle-{first}"));
    page.settle("it is turned on again", |s| {
        s.account_sources[first].enabled
    });
    page.click(format!("source-remove-{first}"));
    // The shadow host keeps a removed sign-in as a turned-off row.
    page.settle("only the first is removed", |s| {
        !s.account_sources[first].enabled && s.account_sources[second].enabled
    });
    assert_eq!(page.sent("remove_account_source"), 1);
}

#[gpui::test]
fn a_sign_in_stops_and_resumes_the_account_it_belongs_to(cx: &mut TestAppContext) {
    let _serial = PAGE_STATE.lock();
    let mut page = Page::open(cx);
    page.click("provider-sign-in-order");
    page.overlay(|s| {
        Arc::make_mut(&mut s.account_sources).insert(
            ACCOUNT_CODEX_TEAM.to_owned(),
            local_source(ACCOUNT_CODEX_TEAM),
        );
    });
    let north = page.status(ACCOUNT_NORTH);
    page.click(format!("source-drain-{ACCOUNT_CODEX_TEAM}"));
    page.settle("Team stops taking agents", |s| {
        s.accounts[ACCOUNT_CODEX_TEAM].status == Some(Status::AccountStatusDraining as i32)
    });
    assert_eq!(page.status(ACCOUNT_NORTH), north);
}

#[gpui::test]
fn a_local_sign_in_stops_and_resumes_its_account(cx: &mut TestAppContext) {
    let _serial = PAGE_STATE.lock();
    let mut page = Page::open(cx);
    page.visit(HARNESS_LOCAL_V1, Some(SettingsAnchor::SignInOrder));
    for next in [Status::AccountStatusDraining, Status::AccountStatusActive] {
        // The host spells the provider "local_v1" on sign-ins and "local-v1" on accounts.
        page.overlay(|s| {
            Arc::make_mut(&mut s.account_sources).insert(
                ACCOUNT_STUDIO_GPU.to_owned(),
                v1::AccountSource {
                    harness_key: "local_v1".to_owned(),
                    kind: Some(v1::AccountSourceKind::Custom as i32),
                    home_path: None,
                    base_url: Some("http://127.0.0.1:8000/v1".to_owned()),
                    ..local_source(ACCOUNT_STUDIO_GPU)
                },
            );
        });
        page.click(format!("source-drain-{ACCOUNT_STUDIO_GPU}"));
        page.settle("the local account changes", |s| {
            s.accounts[ACCOUNT_STUDIO_GPU].status == Some(next as i32)
        });
    }
    assert_eq!(page.sent("set_account_status"), 2);
}

#[gpui::test]
fn local_handoffs_are_listed(cx: &mut TestAppContext) {
    let _serial = PAGE_STATE.lock();
    let mut page = Page::open(cx);
    let route = |harness: &str| {
        Some(v1::RouteTarget {
            harness_key: harness.to_owned(),
            ..Default::default()
        })
    };
    let blank = v1::RouteEvent::default();
    let events = [
        v1::RouteEvent {
            from_route: route(HARNESS_LOCAL_V1),
            ..blank.clone()
        },
        v1::RouteEvent {
            to_route: route(HARNESS_LOCAL_V1),
            ..blank.clone()
        },
        v1::RouteEvent {
            from_account_key: ACCOUNT_STUDIO_GPU.to_owned(),
            ..blank.clone()
        },
        v1::RouteEvent {
            to_account_key: ACCOUNT_STUDIO_GPU.to_owned(),
            ..blank
        },
    ];
    page.overlay(|s| {
        s.route_events = Arc::new(
            (0..)
                .zip(events)
                .map(|(n, event)| {
                    let id = format!("local-{n}");
                    let r#ref = source_ref(&id);
                    (id, v1::RouteEvent { r#ref, ..event })
                })
                .collect(),
        );
    });
    let handoffs = SettingsAnchor::Section("handoffs");
    page.visit(HARNESS_LOCAL_V1, Some(handoffs.clone()));
    for (row, event) in (0..4).rev().enumerate() {
        assert!(page.has(format!("pools-handoff-local-{event}-{row}")));
    }
    page.visit("codex", Some(handoffs));
    assert!(!page.has("pools-handoff-local-3-0"), "not Codex handoffs");
}

#[gpui::test]
fn capabilities_open_in_place(cx: &mut TestAppContext) {
    let _serial = PAGE_STATE.lock();
    let mut page = Page::open(cx);
    assert!(!page.has("provider-supports-low_memory"));
    page.click("provider-supports");
    for key in ["tools", "mcp", "images", "low_memory"] {
        assert!(page.has(format!("provider-supports-{key}")), "{key}");
    }
    page.click("provider-supports");
    assert!(!page.has("provider-supports-tools"));
}

#[gpui::test]
fn links_open_and_mark_what_they_point_at(cx: &mut TestAppContext) {
    let _serial = PAGE_STATE.lock();
    let mut page = Page::open(cx);
    let marked = |page: &mut Page, id: String| {
        let anchor = page.bounds("settings-anchor");
        assert!(anchor.contains(&page.bounds(id.clone()).center()), "{id}");
    };
    assert!(!page.has("settings-anchor"));

    let team = SettingsAnchor::Account(ACCOUNT_CODEX_TEAM.to_owned());
    page.visit("codex", Some(team));
    marked(&mut page, format!("drain-{ACCOUNT_CODEX_TEAM}"));
    page.open_actions(ACCOUNT_CODEX_TEAM);
    assert!(
        !page.has(format!("drain-{ACCOUNT_CODEX_TEAM}")),
        "it can be closed"
    );

    page.visit("codex", Some(SettingsAnchor::Section("handoffs")));
    assert!(page.has("settings-anchor"));
    assert!(!page.has(format!("pinned-row-{AGENT_MAP_VIEW}")));
    page.visit("codex", Some(SettingsAnchor::Section("agents")));
    marked(&mut page, format!("pinned-row-{AGENT_MAP_VIEW}"));
    page.visit("codex", Some(SettingsAnchor::Section("supports")));
    marked(&mut page, "provider-supports-tools".to_owned());
    page.visit("codex", Some(SettingsAnchor::SignInOrder));
    marked(&mut page, "unified-sources-refresh".to_owned());

    page.add_sources();
    let lone = SettingsAnchor::Account(SOURCES[1].to_owned());
    page.visit("codex", Some(lone));
    marked(
        &mut page,
        format!("acct-state-{}:Not checked yet", SOURCES[1]),
    );
    assert!(
        !page.has(format!("acct-menu-{}", SOURCES[1])),
        "nothing can be sent for it yet"
    );
}

#[gpui::test]
fn an_account_looks_the_same_here_and_in_the_accounts_table(cx: &mut TestAppContext) {
    let _serial = PAGE_STATE.lock();
    let mut page = Page::open(cx);
    page.overlay(|s| {
        let team = Arc::make_mut(&mut s.accounts)
            .get_mut(ACCOUNT_CODEX_TEAM)
            .expect("Team is seeded");
        team.health = Some(v1::AccountHealth::Unhealthy as i32);
        Arc::make_mut(&mut s.account_sources)
            .insert(SOURCES[0].to_owned(), local_source(SOURCES[0]));
    });
    let accounts = [
        (SOURCES[0], "Not checked yet", "Not reported", "—"),
        (ACCOUNT_NORTH, "Active", "38% used", "in 3h 13m"),
        (
            ACCOUNT_CODEX_STUDIO,
            "Out of quota",
            "100% used",
            "in 2h 25m",
        ),
        (
            ACCOUNT_CODEX_TEAM,
            "Not responding",
            "62% used",
            "in 2h 43m",
        ),
    ];
    let mut last = px(0.0);
    for (id, state, quota, resets) in accounts {
        assert!(page.has(format!("acct-state-{id}:{state}")), "{id}");
        let shown = match resets {
            "—" => "Quota not reported, no reset".to_owned(),
            resets => format!("{quota}, Resets {resets}"),
        };
        assert!(
            page.has(format!("acct-quota-{id}:{shown}")),
            "{id}: {shown}"
        );
        let top = page.bounds(format!("acct-row-{id}")).top();
        assert!(top > last, "{id} keeps its place");
        last = top;
    }
    page.h.session.update(&mut page.h.vcx, |s, cx| {
        s.open_settings(SettingsPage::Accounts, cx);
    });
    page.h.vcx.run_until_parked();
    last = px(0.0);
    for (id, state, quota, resets) in accounts {
        for cell in [
            format!("accounts-state-{id}:{state}"),
            format!("accounts-quota-{id}:{quota}"),
            format!("accounts-resets-{id}:{resets}"),
        ] {
            assert!(page.has(cell.clone()), "{cell}");
        }
        let top = page.bounds(format!("accounts-row-{id}")).top();
        assert!(top > last, "{id} keeps its place in the table");
        last = top;
    }
}

#[gpui::test]
fn a_narrow_page_stacks_without_clipping(cx: &mut TestAppContext) {
    let _serial = PAGE_STATE.lock();
    let mut page = Page::open(cx);
    page.add_sources();
    page.click("provider-tab-agents");
    page.click("provider-sign-in-order");
    page.click("provider-supports");
    page.h.vcx.simulate_resize(size(px(620.0), px(3000.0)));
    page.h.vcx.run_until_parked();
    page.open_actions(ACCOUNT_CODEX_TEAM);
    let row = page.bounds(format!("acct-row-{ACCOUNT_CODEX_TEAM}"));
    assert!(row.right() <= px(620.0) && row.left() >= px(0.0));
    let mut ids = vec!["pools-add-source".to_owned()];
    ids.extend(
        ["acct-menu", "drain", "force-migrate", "disconnect"]
            .map(|id| format!("{id}-{ACCOUNT_CODEX_TEAM}")),
    );
    ids.extend(SOURCES.map(|id| format!("source-remove-{id}")));
    ids.extend(SOURCES.map(|id| format!("source-toggle-{id}")));
    ids.extend([
        format!("pin-switch-back-{AGENT_MAP_VIEW}"),
        "provider-supports-low_memory".to_owned(),
    ]);
    for id in ids {
        let bounds = page.bounds(id.clone());
        assert!(
            bounds.left() >= row.left() && bounds.right() <= row.right() + px(1.0),
            "{id}: {bounds:?} outside {row:?}"
        );
    }
    page.click(format!("force-migrate-{ACCOUNT_CODEX_TEAM}"));
    assert!(page.bounds("force-confirm").right() <= row.right());
}

#[gpui::test]
fn an_unknown_provider_says_so(cx: &mut TestAppContext) {
    let _serial = PAGE_STATE.lock();
    let mut page = Page::open(cx);
    page.visit("no-such-provider", None);
    assert!(page.has("provider-unknown"));
    assert!(!page.has("pools-add-source") && !page.has("provider-tab-agents"));
    page.click("provider-unknown-back");
    let shown = page
        .h
        .session
        .read_with(&page.h.vcx, |s, _| s.settings_page.clone());
    assert_eq!(shown, SettingsPage::Accounts);
    page.visit("opencode", None);
    assert!(!page.has("provider-unknown"));
}
