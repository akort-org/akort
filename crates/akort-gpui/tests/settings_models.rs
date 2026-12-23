//! Models: one table of roles, their models in order, their approval rules, and a save in two parts.

mod approvals_support;

use akort_client::shadow::atlas::{ENV_LOCAL, POOL_CLAUDE, POOL_CODEX_ATLAS};
use akort_gpui::session::{SettingsAnchor, SettingsPage};
use akort_gpui::v1;
use akort_gpui::views::routing::{MODELS_COLUMNS, ModelsRow, models_rows, role_chain_text};
use akort_gpui::views::settings::{RuleValues, RuleView, model_approval_rule};
use akort_gpui::views::shortcuts::register_keybindings;
use approvals_support::{Harness, open_harness};
use gpui::{Bounds, Modifiers, Pixels, TestAppContext, px, size};
use std::time::{Duration, Instant};

const ROLE: &str = "implementer";
const OPUS: &str = "claude-opus";
const SONNET: &str = "claude-sonnet";
const GPT5: &str = "gpt-5";
const WIDE: f32 = 880.0;

struct Page<'a> {
    h: Harness,
    cx: &'a mut TestAppContext,
}

fn route(model: &str) -> v1::RouteTarget {
    let (harness, pool) = if model == GPT5 {
        ("codex", POOL_CODEX_ATLAS)
    } else {
        ("claude", POOL_CLAUDE)
    };
    v1::RouteTarget {
        environment_id: ENV_LOCAL.to_owned(),
        harness_key: harness.to_owned(),
        model_key: model.to_owned(),
        pool_key: pool.to_owned(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    }
}

impl<'a> Page<'a> {
    fn open(cx: &'a mut TestAppContext) -> Self {
        cx.update(register_keybindings);
        let h = open_harness(cx);
        let mut page = Self { h, cx };
        page.resize(1680.0, 1600.0);
        page
    }

    fn resize(&mut self, w: f32, h: f32) {
        self.h.vcx.simulate_resize(size(px(w), px(h)));
        self.h.vcx.run_until_parked();
    }

    /// Stores the role's models as another window would and lets this one read them.
    fn store_role(&mut self, role: &str, routes: &[v1::RouteTarget]) {
        self.write_role(role, routes);
        self.h
            .rt
            .block_on(self.h.store.refresh_policies())
            .expect("rules are read");
        self.until("the stored rules", |page| {
            let stored = page.h.store.snapshot().policies.clone();
            page.h
                .session
                .read_with(&page.h.vcx, |s, _| s.snapshot.policies == stored)
        });
    }

    fn write_role(&self, role: &str, routes: &[v1::RouteTarget]) {
        let id = format!("policy-role-{role}");
        let revision = self
            .h
            .rt
            .block_on(self.h.store.refresh_policies())
            .map(|listed| listed.rows)
            .expect("rules are read")
            .iter()
            .filter_map(|policy| policy.r#ref.as_ref())
            .find(|policy| policy.id == id)
            .map_or(0, |policy| policy.revision);
        let entries = routes
            .iter()
            .zip(1u64..)
            .map(|(route, ordinal)| v1::FallbackEntry {
                ordinal,
                route: Some(route.clone()),
                ..Default::default()
            })
            .collect();
        let policy = v1::FallbackPolicy {
            r#ref: Some(v1::Ref {
                kind: "policy".to_owned(),
                id,
                revision,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            scope: Some(v1::fallback_policy::Scope::RoleKey(role.to_owned())),
            primary: routes.first().cloned(),
            trigger: Some(v1::FallbackTrigger {
                on_macro_quota: true,
                on_provider_outage_after_secs: Some(60),
                ..Default::default()
            }),
            ..Default::default()
        };
        let receipt = self
            .h
            .rt
            .block_on(self.h.store.set_fallback_policy(policy, entries))
            .expect("rules are sent");
        assert!(receipt.issue.is_none(), "{receipt:?}");
    }

    /// Stores an approval rule without this window noticing.
    fn write_rule(&self, model: &str, ask: bool, floor: Option<u32>) {
        let stored = self.rule(model);
        let policy = v1::ModelApprovalPolicy {
            require_owner_approval: ask,
            min_remaining_quota_pct: floor,
            ..stored
        };
        self.h
            .rt
            .block_on(self.h.store.set_model_approval_policy(policy))
            .expect("rule is stored");
    }

    fn rule(&self, model: &str) -> v1::ModelApprovalPolicy {
        self.h
            .rt
            .block_on(self.h.store.model_approval_policy(ROLE, model))
            .expect("rule is read")
    }

    /// The models the host stores for the role.
    fn stored_models(&self, role: &str) -> Vec<String> {
        let rt = &self.h.rt;
        let request = v1::ListFallbackEntriesRequest {
            chain_id: format!("chain-policy-role-{role}"),
            ..Default::default()
        };
        rt.block_on(self.h.store.client().list_fallback_entries(request))
            .expect("order is read")
            .rows
            .into_iter()
            .filter_map(|entry| entry.route.map(|route| route.model_key))
            .collect()
    }

    /// Drives the host until the page shows what `ready` asks for.
    fn until(&mut self, what: &str, ready: impl Fn(&mut Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            self.h.drive_rt(self.cx);
            if ready(self) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
        }
    }

    /// Until no row of an open page is loading.
    fn loaded(&mut self) {
        for _ in 0..8 {
            self.h.drive_rt(self.cx);
        }
        self.until("the rows to load", |page| {
            page.h.session.update(&mut page.h.vcx, |s, cx| {
                let rows = models_rows(s, WIDE, cx);
                rows.iter()
                    .all(|row| row.chain != "Loading" && row.asks != "Loading")
            })
        });
    }

    fn save(&mut self) {
        self.click("models-save-save");
        self.until("the save", |page| !page.has("models-save"));
        self.loaded();
    }

    fn show(&mut self) {
        self.h.session.update(&mut self.h.vcx, |s, cx| {
            s.open_settings(SettingsPage::Models, cx);
        });
        self.loaded();
    }

    fn link(&mut self, anchor: SettingsAnchor) {
        self.h.session.update(&mut self.h.vcx, |s, cx| {
            s.open_settings_at(SettingsPage::Models, anchor, cx);
        });
        self.loaded();
    }

    /// Models with the implementer open on `models`.
    fn open_role(&mut self, models: &[&str]) {
        let routes: Vec<_> = models.iter().map(|model| route(model)).collect();
        self.store_role(ROLE, &routes);
        self.show();
        self.click("models-role-implementer");
        self.loaded();
        assert!(self.has("models-open-implementer"));
    }

    fn has(&mut self, id: &'static str) -> bool {
        self.h.vcx.debug_bounds(id).is_some()
    }

    fn bounds(&mut self, id: &'static str) -> Bounds<Pixels> {
        self.h
            .vcx
            .debug_bounds(id)
            .unwrap_or_else(|| panic!("{id} is on screen"))
    }

    fn click(&mut self, id: &'static str) {
        let center = self.bounds(id).center();
        self.h.vcx.simulate_click(center, Modifiers::none());
        self.h.vcx.run_until_parked();
    }

    fn row(&mut self, role: &str) -> ModelsRow {
        self.h.session.update(&mut self.h.vcx, |s, cx| {
            models_rows(s, WIDE, cx)
                .into_iter()
                .find(|row| row.role_key == role)
                .unwrap_or_else(|| panic!("{role} has a row"))
        })
    }

    fn shown_rule(&self, model: &str) -> RuleView {
        self.h
            .session
            .read_with(&self.h.vcx, |s, cx| model_approval_rule(s, ROLE, model, cx))
    }

    fn sent(&self, method: &str) -> u64 {
        self.h.controls.dispatch_count(method)
    }
}

fn values(ask_first: bool, keep_free_pct: Option<u32>) -> Option<RuleValues> {
    Some(RuleValues {
        ask_first,
        keep_free_pct,
    })
}

#[gpui::test]
fn the_table_shows_one_ordered_run_per_role(cx: &mut TestAppContext) {
    assert_eq!(MODELS_COLUMNS, ["Role", "Route chain", "Asks you first"]);
    let mut page = Page::open(cx);
    page.store_role("coordinator", &[route(OPUS)]);
    page.store_role("lead", &[route(OPUS), route(GPT5)]);
    let mut again = route(SONNET);
    again.effort_key = Some("high".to_owned());
    page.store_role(
        "reviewer",
        &[route(GPT5), route(OPUS), route(SONNET), again],
    );
    page.show();
    let chain = |page: &mut Page, role: &str| page.row(role).chain;
    assert_eq!(chain(&mut page, "coordinator"), "Claude Opus");
    assert_eq!(chain(&mut page, "lead"), "Claude Opus → GPT-5");
    let reviewer = page.row("reviewer");
    assert_eq!(reviewer.chain, "GPT-5 → Claude Opus → +2");
    assert_eq!(
        reviewer.full_chain, "GPT-5 → Claude Opus → Claude Sonnet → Claude Sonnet",
        "the tooltip leaves nothing out"
    );
    assert_eq!(page.row("lead").asks, "No");
    for column in MODELS_COLUMNS {
        assert!(!column.contains("Then") && !column.contains("First choice"));
    }
    let names = ["Claude Opus".to_owned(), "GPT-5".to_owned()];
    assert_eq!(role_chain_text(&names, 60.0), "Claude Opus → +1");
}

#[gpui::test]
fn one_role_is_open_at_a_time(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.store_role("lead", &[route(OPUS)]);
    page.open_role(&[GPT5]);
    page.click("models-role-lead");
    assert!(page.has("models-open-lead") && !page.has("models-open-implementer"));
    page.click("models-role-lead");
    assert!(!page.has("models-open-lead"));
    assert!(page.has("models-thread"), "a thread is open");
}

#[gpui::test]
fn the_thread_card_is_hidden_without_a_thread(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.h
        .session
        .update(&mut page.h.vcx, |s, _| s.active_mission_id.clear());
    page.show();
    assert!(page.has("models-table") && !page.has("models-thread"));
}

#[gpui::test]
fn models_are_reordered_added_and_removed_in_one_save(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.open_role(&[GPT5, OPUS]);
    let writes = page.sent("set_fallback_policy");
    page.click("models-route-down-0");
    assert_eq!(page.row(ROLE).chain, "Claude Opus → GPT-5");
    page.click("models-route-up-1");
    assert_eq!(page.row(ROLE).chain, "GPT-5 → Claude Opus");
    page.click("models-route-remove-0");
    assert_eq!(page.row(ROLE).chain, "Claude Opus");
    assert!(!page.has("models-route-remove-0"), "one model has to stay");

    page.click("models-add");
    assert!(page.has("models-add-menu"));
    page.h.vcx.simulate_keystrokes("escape");
    page.h.vcx.run_until_parked();
    assert!(!page.has("models-add-menu") && page.has("models-table"));
    page.click("models-add");
    page.click("models-add-option-0");
    assert_eq!(page.row(ROLE).chain, "Claude Opus → Neon");
    assert_eq!(page.sent("set_fallback_policy"), writes, "nothing is sent");
    page.save();
    assert_eq!(page.sent("set_fallback_policy"), writes + 1);
    assert_eq!(page.stored_models(ROLE), [OPUS, "neon"]);
    assert!(!page.has("models-save-save"));
}

#[gpui::test]
fn two_routes_with_the_same_model_share_one_rule(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    let mut thorough = route(OPUS);
    thorough.effort_key = Some("high".to_owned());
    page.store_role(ROLE, &[route(OPUS), route(GPT5), thorough]);
    page.show();
    page.click("models-role-implementer");
    page.loaded();
    assert_eq!(page.row(ROLE).asks, "No");
    let writes = page.sent("set_model_approval_policy");
    page.click("models-ask-route-0");
    assert_eq!(page.row(ROLE).asks, "Claude Opus");
    page.click("models-ask-route-2");
    assert_eq!(
        page.row(ROLE).asks,
        "No",
        "the third row holds the same rule"
    );
    page.click("models-keep-free-route-2");
    page.click("models-keep-free-route-2-option-2");
    assert_eq!(page.shown_rule(OPUS).values(), values(false, Some(20)));
    assert_eq!(page.row(ROLE).asks, "When quota is low");
    page.save();
    assert_eq!(page.sent("set_model_approval_policy"), writes + 1);
    assert_eq!(page.rule(OPUS).min_remaining_quota_pct, Some(20));
    assert_eq!(page.shown_rule(GPT5).values(), values(false, None));
}

#[gpui::test]
fn always_ask_is_in_the_routes_own_menu(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.write_rule(GPT5, false, Some(35));
    page.open_role(&[GPT5]);
    page.click("models-menu-route-0");
    page.click("models-menu-route-0-option-0");
    assert_eq!(page.shown_rule(GPT5).values(), values(true, None));
    assert!(page.has("models-save-save"));
}

#[gpui::test]
fn a_refused_approval_rule_holds_back_the_order(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.open_role(&[GPT5, OPUS]);
    page.click("models-route-down-0");
    page.click("models-ask-route-0");
    page.click("models-ask-route-1");
    let writes = page.sent("set_fallback_policy");
    page.write_rule(OPUS, false, Some(50));
    page.h.vcx.run_until_parked();
    assert!(
        matches!(
            page.shown_rule(OPUS),
            RuleView::Known {
                outdated: false,
                ..
            }
        ),
        "this window has not heard of the change yet"
    );
    page.click("models-save-save");
    page.until("the rules to be answered", |page| {
        page.has("models-save-blocked")
    });
    page.loaded();
    assert!(page.has("approval-save-error") && page.has("role-save-error"));
    assert_eq!(page.sent("set_fallback_policy"), writes, "no order is sent");
    assert_eq!(page.stored_models(ROLE), [GPT5, OPUS]);
    assert_eq!(page.row(ROLE).chain, "Claude Opus → GPT-5", "it is kept");
    assert!(page.rule(GPT5).require_owner_approval, "this one was saved");
    assert_eq!(page.shown_rule(OPUS).values(), values(true, None));
    assert_eq!(page.rule(OPUS).min_remaining_quota_pct, Some(50));
    assert!(page.has("models-save-blocked") && page.has("settings-nav-unsaved"));
    page.click("models-save-discard");
    page.loaded();
    assert_eq!(page.shown_rule(OPUS).values(), values(false, Some(50)));
    assert_eq!(page.row(ROLE).chain, "GPT-5 → Claude Opus");
    assert!(!page.has("settings-nav-unsaved"));

    let rules = page.sent("set_model_approval_policy");
    page.click("models-route-down-0");
    page.click("models-ask-route-0");
    page.save();
    assert_eq!(page.sent("set_model_approval_policy"), rules + 1);
    assert_eq!(page.stored_models(ROLE), [OPUS, GPT5]);
}

#[gpui::test]
fn a_refused_order_leaves_the_saved_approval_rule_alone(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.open_role(&[GPT5, OPUS]);
    page.click("models-ask-route-1");
    page.click("trig-macro");
    let mut elsewhere = page.h.store.snapshot().policies["policy-role-implementer"].clone();
    elsewhere.failback = Some(v1::FailbackPolicy::FailbackManual as i32);
    let entries = [GPT5, OPUS]
        .into_iter()
        .zip(1u64..)
        .map(|(model, ordinal)| v1::FallbackEntry {
            ordinal,
            route: Some(route(model)),
            ..Default::default()
        })
        .collect();
    page.h
        .rt
        .block_on(page.h.store.set_fallback_policy(elsewhere, entries))
        .expect("another window saves first");
    page.click("models-save-save");
    page.until("both parts to be answered", |page| {
        page.has("models-save-blocked")
    });
    assert!(page.rule(OPUS).require_owner_approval, "the rule is stored");
    assert!(page.has("role-save-error") && !page.has("approval-save-error"));
    assert!(
        page.has("models-save-blocked"),
        "the order changed elsewhere"
    );
    let writes = page.sent("set_fallback_policy");
    page.click("models-save-save");
    page.loaded();
    assert_eq!(page.sent("set_fallback_policy"), writes, "no stale write");
    page.click("models-save-discard");
    page.loaded();
    assert!(!page.has("models-save-blocked") && !page.has("role-save-error"));
    assert_eq!(page.row(ROLE).chain, "GPT-5 → Claude Opus");
    assert_eq!(page.row(ROLE).asks, "Claude Opus");
}

#[gpui::test]
fn both_kinds_of_draft_survive_navigation(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.open_role(&[GPT5, OPUS]);
    page.click("models-ask-route-1");
    assert!(
        page.has("settings-nav-unsaved"),
        "an approval change counts"
    );
    page.click("settings-nav-keyboard");
    assert!(page.has("settings-nav-unsaved"));
    page.click("settings-nav-models");
    page.loaded();
    assert!(page.has("models-open-implementer"));
    assert_eq!(page.shown_rule(OPUS).values(), values(true, None));
    page.click("models-role-implementer");
    assert!(page.row(ROLE).unsaved, "the closed row says so");
    page.click("models-role-implementer");
    page.click("models-save-discard");
    assert!(!page.has("settings-nav-unsaved"));
    page.click("models-route-down-0");
    assert!(page.has("settings-nav-unsaved"));
}

#[gpui::test]
fn roles_without_rules_are_folded_and_can_be_set_up(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.store_role(ROLE, &[route(GPT5)]);
    page.show();
    assert!(page.has("models-role-implementer"));
    assert!(page.has("models-unset") && !page.has("models-role-tester"));
    page.click("models-unset");
    page.click("models-role-tester");
    page.loaded();
    assert_eq!(
        page.row("tester").chain,
        "No models set",
        "nothing is made up"
    );
    assert!(!page.has("trig-macro"));
    page.click("models-add");
    page.click("models-add-option-0");
    assert!(page.has("trig-macro"));
    page.save();
    assert!(page.row("tester").has_rules);
    assert_eq!(page.stored_models("tester").len(), 1);
    page.click("models-unset");
    assert!(page.has("models-role-tester") && !page.has("models-role-watcher"));
}

#[gpui::test]
fn a_link_opens_the_role_at_the_rule_it_names(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.store_role(ROLE, &[route(GPT5), route(OPUS)]);
    page.link(SettingsAnchor::Role("Implementer".to_owned()));
    let role = page.bounds("models-role-implementer");
    assert!(page.has("models-open-implementer"));
    assert_eq!(page.bounds("settings-anchor").top(), role.top());

    let at = |role: &str, model: &str| SettingsAnchor::RoleModel {
        role: role.to_owned(),
        model: model.to_owned(),
    };
    page.link(at(ROLE, OPUS));
    let second = page.bounds("models-route-1");
    assert_eq!(page.bounds("settings-anchor").top(), second.top());

    page.link(at("high_reasoning_implementer", "gpt-6.3-astra"));
    assert!(page.has("models-open-high_reasoning_implementer"));
    assert_eq!(
        page.bounds("settings-anchor").top(),
        page.bounds("models-other-0").top(),
        "a model outside the order has its own row"
    );
    assert!(page.has("models-ask-other-0"));
}

#[gpui::test]
fn nothing_is_claimed_about_a_rule_that_is_not_loaded(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.store_role(ROLE, &[route(GPT5)]);
    page.h.session.update(&mut page.h.vcx, |s, cx| {
        s.open_settings_at(
            SettingsPage::Models,
            SettingsAnchor::Role(ROLE.to_owned()),
            cx,
        );
    });
    page.h.vcx.run_until_parked();
    assert_eq!(page.row(ROLE).chain, "Loading");
    assert!(page.has("models-routes-loading"));
    assert_eq!(page.shown_rule(GPT5), RuleView::Loading);
    assert_ne!(page.row(ROLE).asks, "No");
    page.loaded();
    assert_eq!(page.row(ROLE).chain, "GPT-5");
    assert_eq!(page.row(ROLE).asks, "No");
    assert!(page.has("models-ask-route-0"));
}

#[gpui::test]
fn a_narrow_window_clips_nothing(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.open_role(&[GPT5, OPUS]);
    page.click("models-route-down-0");
    for (width, recover) in [(620.0, "models-recover-2"), (400.0, "models-recover")] {
        page.resize(width, 2400.0);
        for id in [
            "models-thread",
            "models-table",
            "models-role-implementer",
            "models-asks-implementer",
            "models-route-0",
            "models-ask-route-0",
            "models-keep-free-route-0",
            "models-menu-route-0",
            "models-add",
            "trig-macro",
            "trig-outage",
            recover,
            "models-save-save",
        ] {
            let bounds = page.bounds(id);
            assert!(
                bounds.left() >= px(24.0) && bounds.right() <= px(width - 24.0),
                "{id} at {width}: {bounds:?}"
            );
        }
    }
}

#[gpui::test]
fn the_roles_are_the_ones_the_host_has(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.show();
    let names = |page: &mut Page| -> Vec<String> {
        let rows = page
            .h
            .session
            .update(&mut page.h.vcx, |s, cx| models_rows(s, WIDE, cx));
        rows.into_iter().map(|row| row.name).collect()
    };
    let host = [
        "Coordinator",
        "Sub-coordinator",
        "Lead",
        "Researcher",
        "Speccer",
        "Implementer",
        "High-reasoning implementer",
        "Fan-out",
        "Fan-out worker",
        "Reviewer",
        "Spec reviewer",
        "Tester",
        "Watcher",
    ];
    assert_eq!(names(&mut page), host);

    page.store_role("docs", &[route(GPT5)]);
    page.store_role("Release_Manager", &[route(OPUS)]);
    page.show();
    let mut all = host.map(str::to_owned).to_vec();
    all.extend(["Release Manager".to_owned(), "Docs".to_owned()]);
    assert_eq!(names(&mut page), all, "stored rules never disappear");
    assert_eq!(page.row("docs").chain, "GPT-5");
}

#[gpui::test]
fn an_approval_rule_alone_brings_up_its_role(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    for role in ["worker", "tester"] {
        let rule = v1::ModelApprovalPolicy {
            role_key: role.to_owned(),
            model_key: OPUS.to_owned(),
            require_owner_approval: true,
            min_remaining_quota_pct: None,
            policy_revision: 1,
        };
        page.h
            .rt
            .block_on(page.h.store.set_model_approval_policy(rule))
            .expect("the rule is stored");
    }
    page.show();
    page.until("the stored rules", |page| {
        page.has("models-role-worker") && page.has("models-role-tester")
    });
    assert_eq!(page.row("worker").asks, "Claude Opus");
    assert!(page.row("tester").has_rules && !page.row("lead").has_rules);
    page.click("models-role-worker");
    page.loaded();
    assert!(page.has("models-ask-other-0"));
}

#[gpui::test]
fn a_rule_is_stored_under_the_key_its_agents_have(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    let key = page.h.session.read_with(&page.h.vcx, |s, _| {
        let id = s.coordinator_agent_id().expect("a thread is open");
        s.snapshot.agents[&id].role_key.clone()
    });
    page.link(SettingsAnchor::Role("Coordinator".to_owned()));
    page.click("models-add");
    page.click("models-add-option-0");
    page.loaded();
    page.click("models-ask-route-0");
    page.save();
    let policies = page.h.store.snapshot().policies.clone();
    let scope = Some(v1::fallback_policy::Scope::RoleKey(key.clone()));
    let policy = policies.values().find(|policy| policy.scope == scope);
    let model = &policy
        .and_then(|policy| policy.primary.as_ref())
        .expect("the coordinator's own rules")
        .model_key;
    let rule = page.h.store.model_approval_policy(&key, model);
    let rule = page.h.rt.block_on(rule).expect("rule is read");
    assert!(rule.require_owner_approval);
}

#[gpui::test]
fn triggers_the_host_ignores_are_hidden_and_kept(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.open_role(&[GPT5, OPUS]);
    let stored = |page: &Page| {
        let policies = page.h.store.snapshot().policies.clone();
        policies["policy-role-implementer"].clone()
    };
    for (errors, offline) in [(true, false), (false, true), (true, true)] {
        let mut policy = stored(&page);
        let trigger = policy.trigger.get_or_insert_default();
        (trigger.on_model_error, trigger.on_offline_use_local) = (errors, offline);
        let quota = trigger.on_macro_quota;
        let entries = [GPT5, OPUS]
            .into_iter()
            .zip(1u64..)
            .map(|(model, ordinal)| v1::FallbackEntry {
                ordinal,
                route: Some(route(model)),
                ..Default::default()
            })
            .collect();
        let rt = page.h.rt.clone();
        rt.block_on(page.h.store.set_fallback_policy(policy, entries))
            .expect("rules are stored");
        rt.block_on(page.h.store.refresh_policies())
            .expect("rules are read");
        page.show();
        for hidden in ["trig-model-err", "trig-offline"] {
            assert!(!page.has(hidden), "{hidden} does nothing");
        }
        assert!(page.has("trig-macro") && page.has("trig-outage"));
        page.click("trig-macro");
        page.click("models-route-down-0");
        page.save();
        let trigger = stored(&page).trigger.expect("triggers are stored");
        assert_eq!(trigger.on_macro_quota, !quota);
        assert_eq!(trigger.on_model_error, errors);
        assert_eq!(trigger.on_offline_use_local, offline);
    }
}
