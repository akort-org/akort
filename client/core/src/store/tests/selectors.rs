use std::collections::BTreeMap;
use std::sync::Arc;

use super::helpers::{account_source, browser_request, model_request, reference};
use crate::store::bounded::rid;
use crate::store::{ConnectionState, NeedsYouKind, StoreSnapshot};
use crate::v1;
use crate::v1::event::Change;

#[test]
fn plan_adoption_accessors_hide_adoptions_whose_node_owner_moved_on() {
    let adoption = |node: &str, agent: &str| v1::PlanAdoption {
        node_id: node.into(),
        agent_id: agent.into(),
        ..Default::default()
    };
    let node = |id: &str, owner: &str| v1::PlanNode {
        id: id.into(),
        owner: owner.into(),
        ..Default::default()
    };
    let mut view = StoreSnapshot::default();
    for row in [
        adoption("n-kept", "agent-a"),
        adoption("n-unowned", "agent-a"),
        adoption("n-unsynced", "agent-a"),
        adoption("n-moved", "agent-a"),
    ] {
        view.apply_plan_adoption(row).unwrap();
    }
    view.plan_nodes = Arc::new(
        [
            ("n-kept".into(), node("n-kept", "agent-a")),
            ("n-unowned".into(), node("n-unowned", "")),
            ("n-moved".into(), node("n-moved", "agent-b")),
        ]
        .into_iter()
        .collect(),
    );

    let live = ["n-kept", "n-unowned", "n-unsynced"];
    let nodes = |rows: Vec<&v1::PlanAdoption>| -> Vec<String> {
        rows.into_iter().map(|a| a.node_id.clone()).collect()
    };
    assert_eq!(nodes(view.live_plan_adoptions()), live);
    assert_eq!(nodes(view.adoptions_for_agent("agent-a")), live);
    assert!(view.adoptions_for_agent("agent-b").is_empty());
    assert!(view.plan_adoption("n-kept").is_some());
    assert_eq!(view.plan_adoption("n-moved"), None);

    view.apply_plan_adoption(adoption("n-moved", "agent-b"))
        .unwrap();
    assert_eq!(
        view.plan_adoption("n-moved").map(|a| a.agent_id.as_str()),
        Some("agent-b"),
        "the new owner's adoption is live again"
    );
    assert_eq!(nodes(view.adoptions_for_agent("agent-b")), ["n-moved"]);
}

#[test]
fn host_badges_and_stale_counts_derive_from_peer_environments() {
    let agent = |env: &str| v1::Agent {
        execution_environment_id: env.into(),
        ..Default::default()
    };
    let env = |name: &str, stale: bool| v1::Environment {
        name: name.into(),
        stale_since: stale.then(prost_types::Timestamp::default),
        ..Default::default()
    };
    let snap = StoreSnapshot {
        environment_id: "env-local".into(),
        agents: Arc::new(BTreeMap::from([
            ("local".to_owned(), agent("env-local")),
            ("studio-1".to_owned(), agent("env-studio")),
            ("studio-2".to_owned(), agent("env-studio")),
            ("vps".to_owned(), agent("env-vps")),
            ("unknown".to_owned(), agent("env-ghost")),
        ])),
        environments: Arc::new(BTreeMap::from([
            ("env-local".to_owned(), env("Laptop", false)),
            ("env-studio".to_owned(), env("Studio", true)),
            ("env-vps".to_owned(), env("", false)),
        ])),
        ..Default::default()
    };
    assert_eq!(snap.host_badge("local"), None);
    assert_eq!(snap.host_badge("studio-1"), Some("Studio"));
    assert_eq!(snap.host_badge("vps"), Some("env-vps"));
    assert_eq!(snap.host_badge("unknown"), Some("env-ghost"));
    assert_eq!(snap.host_badge("missing"), None);
}

#[test]
fn this_computer_is_online_only_while_the_connection_is_live() {
    let lost = ConnectionState::Reconnecting { attempt: 1 };
    let mut cases = vec![
        (lost, "env-here", "env-linked", false, true),
        (ConnectionState::Live, "env-here", "env-linked", true, false),
        (
            ConnectionState::Live,
            "env-here",
            "env-unknown",
            false,
            false,
        ),
        // Connected to a computer that is not listed yet, then to the other one.
        (ConnectionState::Live, "env-new", "env-new", false, true),
        (
            ConnectionState::Live,
            "env-linked",
            "env-linked",
            true,
            true,
        ),
        (ConnectionState::Live, "env-linked", "env-here", true, false),
    ];
    for (state, online) in [
        (ConnectionState::Idle, false),
        (ConnectionState::Connecting, false),
        (ConnectionState::Live, true),
        (lost, false),
        (ConnectionState::Closed, false),
    ] {
        cases.extend([false, true].map(|mark| (state, "env-here", "env-here", mark, online)));
    }
    let variants = cases.len();
    for (connection, connected_to, asked, mark, online) in cases {
        let env = v1::Environment {
            stale_since: mark.then(prost_types::Timestamp::default),
            ..Default::default()
        };
        let known = ["env-here", "env-linked"].map(|id| (id.to_owned(), env.clone()));
        let snap = StoreSnapshot {
            environment_id: connected_to.into(),
            connection,
            environments: Arc::new(known.into()),
            ..Default::default()
        };
        let case = format!("{asked} from {connected_to}, {connection:?}, mark {mark}");
        assert_eq!(snap.is_online(asked), online, "{case}");
    }
    assert_eq!(variants, 16);
    println!("variants: {variants}");
}

#[test]
fn account_source_status_joins_account_cooldown_and_quota_windows() {
    let mut view = StoreSnapshot::default();
    view.apply_account_source(account_source("b", 1, 1))
        .unwrap();
    view.apply_account_source(account_source("a", 1, 1))
        .unwrap();
    view.apply_account_source(account_source("c", 1, 0))
        .unwrap();
    let order: Vec<&str> = view
        .account_sources_for_harness("claude")
        .iter()
        .map(|s| rid(&s.r#ref))
        .collect();
    assert_eq!(order, ["c", "a", "b"]);
    view.apply_account_source_order("claude", &["a".into(), "b".into(), "c".into()]);
    let order: Vec<&str> = view
        .account_sources_for_harness("claude")
        .iter()
        .map(|s| rid(&s.r#ref))
        .collect();
    assert_eq!(order, ["a", "b", "c"]);
    let before = view.account_sources.clone();
    view.apply_account_source_order("claude", &["a".into(), "b".into()]);
    assert!(Arc::ptr_eq(&before, &view.account_sources));

    view.apply_change(Change::Account(v1::Account {
        r#ref: reference("account", "claude:upstream-a", 1),
        harness_key: "claude".into(),
        pending_status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    }));
    for (id, window) in [("q1", "five_hour"), ("q2", "Weekly"), ("q3", "daily")] {
        view.apply_change(Change::QuotaWindow(v1::QuotaWindow {
            r#ref: reference("quota", id, 1),
            account_key: "claude:upstream-a".into(),
            window_key: window.into(),
            ..Default::default()
        }));
    }
    let status = view.account_source_status("a").unwrap();
    assert!(status.account.is_some());
    assert_eq!(status.in_cooldown, Some(true));
    assert_eq!(status.window_5h.map(|q| rid(&q.r#ref)), Some("q1"));
    assert_eq!(status.window_7d.map(|q| rid(&q.r#ref)), Some("q2"));
    assert_eq!(status.quotas.len(), 3);
    assert_eq!(view.account_source_status("b").unwrap().in_cooldown, None);

    view.apply_change(Change::Account(v1::Account {
        r#ref: reference("account", "upstream-b", 1),
        harness_key: "claude".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    }));
    view.apply_change(Change::Account(v1::Account {
        r#ref: reference("account", "c", 1),
        harness_key: "codex".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    }));
    let b = view.account_source_status("b").unwrap();
    assert!(
        b.account.is_none(),
        "unqualified upstream identity never joins"
    );
    let c = view.account_source_status("c").unwrap();
    assert!(c.account.is_none(), "another harness's account never joins");
    assert_eq!(c.in_cooldown, None);
    view.apply_change(Change::Account(v1::Account {
        r#ref: reference("account", "c", 2),
        harness_key: "claude".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        ..Default::default()
    }));
    assert_eq!(
        view.account_source_status("c").unwrap().in_cooldown,
        Some(false)
    );
}

#[test]
fn account_source_status_joins_the_local_provider_under_both_spellings() {
    let mut view = StoreSnapshot::default();
    view.apply_account_source(v1::AccountSource {
        harness_key: "local_v1".into(),
        ..account_source("gpu", 1, 0)
    })
    .unwrap();
    for (revision, harness, joins) in [(1, "codex", false), (2, "local-v1", true)] {
        view.apply_change(Change::Account(v1::Account {
            r#ref: reference("account", "gpu", revision),
            harness_key: harness.into(),
            status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
            ..Default::default()
        }));
        let status = view.account_source_status("gpu").unwrap();
        assert_eq!(status.account.is_some(), joins, "{harness}");
        assert_eq!(status.in_cooldown, joins.then_some(true), "{harness}");
    }
}

#[test]
fn needs_you_selectors_split_model_and_browser_approvals() {
    let mut view = StoreSnapshot::default();
    view.try_apply_change(Change::OwnerRequest(model_request("m")))
        .unwrap();
    view.try_apply_change(Change::OwnerRequest(browser_request("b")))
        .unwrap();
    assert_eq!(view.open_model_approvals().len(), 1);
    assert_eq!(view.open_browser_origin_approvals().len(), 1);
    assert_eq!(
        StoreSnapshot::needs_you_kind(view.requests.get("b").unwrap()),
        NeedsYouKind::BrowserOrigin
    );
}

#[test]
fn needs_you_selectors_return_only_open_action_prompts() {
    let prompt_req = |id: &str, resolved: bool| v1::OwnerRequest {
        r#ref: reference("owner_request", id, 1),
        resolution: resolved.then(Default::default),
        body: Some(v1::owner_request::Body::ActionPrompt(
            v1::ActionPromptBody {
                dedup_key: format!("browser.origin:{id}"),
                category: "browser.origin".into(),
                severity: Some(v1::PromptSeverity::ActionRequired as i32),
                surface: Some(v1::PromptSurface::NeedsYou as i32),
                title: "Browser setup".into(),
                body: "Open settings or dismiss.".into(),
                details: vec![],
                actions: vec![v1::PromptAction {
                    action_id: "dismiss".into(),
                    label: "Dismiss".into(),
                    style: Some(v1::PromptActionStyle::Secondary as i32),
                    behavior: Some(v1::prompt_action::Behavior::Resolve(true)),
                    keeps_open: false,
                }],
            },
        )),
        ..Default::default()
    };

    let mut view = StoreSnapshot::default();
    view.try_apply_change(Change::OwnerRequest(model_request("m")))
        .unwrap();
    view.try_apply_change(Change::OwnerRequest(browser_request("b")))
        .unwrap();
    view.try_apply_change(Change::OwnerRequest(prompt_req("ap-open", false)))
        .unwrap();
    view.try_apply_change(Change::OwnerRequest(prompt_req("ap-done", true)))
        .unwrap();

    let open = view.open_action_prompts();
    assert_eq!(open.len(), 1);
    assert_eq!(rid(&open[0].0.r#ref), "ap-open");
    assert_eq!(open[0].1.dedup_key, "browser.origin:ap-open");
    assert_eq!(
        StoreSnapshot::needs_you_kind(open[0].0),
        NeedsYouKind::ActionPrompt
    );
}
