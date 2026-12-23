use std::collections::BTreeMap;
use std::sync::Arc;

use super::*;

#[test]
fn scoped_delegation_efficiency_routes_all_four_usage_scopes() {
    let mut missions = BTreeMap::new();
    missions.insert(
        "m1".to_owned(),
        v1::Mission {
            r#ref: Some(v1::Ref {
                kind: "mission".to_owned(),
                id: "m1".to_owned(),
                revision: 1,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            root_id: "a-coord".to_owned(),
            ..Default::default()
        },
    );
    missions.insert(
        "m2".to_owned(),
        v1::Mission {
            r#ref: Some(v1::Ref {
                kind: "mission".to_owned(),
                id: "m2".to_owned(),
                revision: 1,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            root_id: "a-other".to_owned(),
            ..Default::default()
        },
    );
    let mut agents = BTreeMap::new();
    for (id, parent) in [("a-coord", ""), ("a-impl", "a-coord"), ("a-other", "")] {
        agents.insert(
            id.to_owned(),
            v1::Agent {
                r#ref: Some(v1::Ref {
                    kind: "agent".to_owned(),
                    id: id.to_owned(),
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                parent_id: (!parent.is_empty()).then(|| parent.to_owned()),
                ..Default::default()
            },
        );
    }
    let mut accounts = BTreeMap::new();
    accounts.insert(
        "acct-claude".to_owned(),
        v1::Account {
            r#ref: Some(v1::Ref {
                kind: "account".to_owned(),
                id: "acct-claude".to_owned(),
                revision: 1,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            harness_key: HARNESS_CLAUDE.to_owned(),
            label: "Team".to_owned(),
            ..Default::default()
        },
    );
    accounts.insert(
        "acct-codex".to_owned(),
        v1::Account {
            r#ref: Some(v1::Ref {
                kind: "account".to_owned(),
                id: "acct-codex".to_owned(),
                revision: 1,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            harness_key: HARNESS_CODEX.to_owned(),
            label: "North".to_owned(),
            ..Default::default()
        },
    );
    let mut usage_samples = BTreeMap::new();
    usage_samples.insert(
        "u1".to_owned(),
        v1::UsageSample {
            event_id: "u1".to_owned(),
            agent_id: "a-coord".to_owned(),
            account_key: "acct-claude".to_owned(),
            input_tokens: 1_000,
            output_tokens: 200,
            cost_micros: Some(500_000),
            ..Default::default()
        },
    );
    usage_samples.insert(
        "u2".to_owned(),
        v1::UsageSample {
            event_id: "u2".to_owned(),
            agent_id: "a-impl".to_owned(),
            account_key: "acct-codex".to_owned(),
            input_tokens: 2_000,
            output_tokens: 300,
            cost_micros: None,
            ..Default::default()
        },
    );
    usage_samples.insert(
        "u3".to_owned(),
        v1::UsageSample {
            event_id: "u3".to_owned(),
            agent_id: "a-other".to_owned(),
            account_key: "acct-claude".to_owned(),
            input_tokens: 4_000,
            output_tokens: 500,
            cost_micros: Some(900_000),
            ..Default::default()
        },
    );
    let snap = StoreSnapshot {
        missions: Arc::new(missions),
        agents: Arc::new(agents),
        accounts: Arc::new(accounts),
        usage_samples: Arc::new(usage_samples),
        usage_pages_complete: true,
        ..StoreSnapshot::default()
    };

    let thread_eff = scoped_delegation_efficiency(&snap, UsageScope::Thread, "a-impl");
    assert_eq!(thread_eff.actual_total_tokens, 2_300);
    assert!(!thread_eff.has_cost_data);
    assert_eq!(
        format_optional_cost_micros(thread_eff.has_cost_data, thread_eff.actual_cost_micros),
        "—"
    );
    assert_eq!(thread_eff.adhoc_reviewed_count, 0);
    assert_eq!(
        format_first_pass_approval(
            "Ad-hoc",
            thread_eff.adhoc_first_pass_count,
            thread_eff.adhoc_reviewed_count,
            thread_eff.adhoc_first_pass_pct,
            thread_eff.adhoc_avg_rounds_tenths,
        ),
        "Ad-hoc: No reviews yet"
    );

    assert_eq!(
        scoped_delegation_efficiency(&snap, UsageScope::Tree, "m1"),
        DelegationEfficiency::default(),
        "Tree renders ROI cards and never scans usage for efficiency"
    );

    let tree_eff = snap.delegation_efficiency_scoped(Some("m1"), None, None, None);
    assert_eq!(tree_eff.actual_total_tokens, 3_500);
    assert!(tree_eff.has_cost_data);
    assert!(!tree_eff.all_samples_priced);
    assert_eq!(tree_eff.priced_sample_count, 1);
    assert_eq!(tree_eff.total_sample_count, 2);
    assert_eq!(
        format_spend_metric(&tree_eff, "This thread"),
        ("—".to_owned(), "Partial pricing (1/2 samples)".to_owned())
    );
    assert_eq!(
        format_savings_metric(&tree_eff),
        ("—".to_owned(), "Partial pricing (1/2 samples)".to_owned())
    );
    assert_eq!(
        format_efficiency_recorded_cost(&tree_eff),
        "Partial pricing (1/2 samples)"
    );
    assert_eq!(format_efficiency_estimated_cost(&tree_eff), "—");

    let account_eff = scoped_delegation_efficiency(&snap, UsageScope::Account, "acct-claude");
    assert_eq!(account_eff.actual_total_tokens, 5_700);
    assert_eq!(account_eff.actual_cost_micros, 1_400_000);
    assert!(account_eff.all_samples_priced);
    assert_eq!(
        format_spend_metric(&account_eff, "This account"),
        ("$1.40".to_owned(), "This account".to_owned())
    );

    for scope in [
        UsageScope::Thread,
        UsageScope::Account,
        UsageScope::Provider,
    ] {
        assert_eq!(
            scoped_delegation_efficiency(&snap, scope, ""),
            DelegationEfficiency::default(),
            "an empty key never means the whole workspace"
        );
    }

    let provider_eff = scoped_delegation_efficiency(&snap, UsageScope::Provider, HARNESS_CODEX);
    assert_eq!(provider_eff.actual_total_tokens, 2_300);
    assert!(!provider_eff.has_cost_data);
}

#[test]
fn usage_formatting_helpers_are_clean() {
    assert_eq!(format_tokens(0), "0");
    assert_eq!(format_tokens(850), "850");
    assert_eq!(format_tokens(62_400), "62.4K");
    assert_eq!(format_tokens(112_000), "112K");
    assert_eq!(format_tokens(1_240_000), "1.24M");
    assert_eq!(format_cost_micros(8_420_000), "$8.42");
    assert_eq!(format_cost_micros(24_900_000), "$24.90");
    assert_eq!(format_optional_cost_micros(false, 0), "—");
    assert_eq!(format_optional_cost_micros(true, 8_420_000), "$8.42");
    assert_eq!(format_tenths(12), "1.2");
    // Exact numerator is used directly instead of reconstructing from rounded %.
    assert_eq!(
        format_first_pass_approval("Planned", 1, 3, 33, 17),
        "Planned: 1/3 (33%) · 1.7 avg rounds"
    );
    assert_eq!(
        format_first_pass_approval("Planned", 1, 300, 0, 20),
        "Planned: 1/300 (0%) · 2.0 avg rounds"
    );
    assert_eq!(
        format_first_pass_approval("Planned", 2, 7, 29, 13),
        "Planned: 2/7 (29%) · 1.3 avg rounds"
    );
    assert_eq!(
        format_first_pass_approval("Planned", 0, 0, 0, 0),
        "Planned: No reviews yet"
    );
    assert_eq!(
        format_first_pass_approval("Ad-hoc", 0, 0, 0, 0),
        "Ad-hoc: No reviews yet"
    );
    assert_eq!(format_spec_decisions_summary(0, 1), "0 resolved · 1 open");
    assert_eq!(format_spec_decisions_summary(2, 0), "2 resolved · 0 open");
    assert_eq!(
        format_verified_lanes_and_locks(2, 0),
        "2 passing lane gates · 0 file-lock collisions"
    );
    assert_eq!(
        format_verified_lanes_and_locks(1, 1),
        "1 passing lane gate · 1 file-lock collision"
    );
    assert_eq!(usage_scope_label(UsageScope::Thread), "This agent");
    assert_eq!(usage_scope_label(UsageScope::Tree), "This thread");
    assert_eq!(usage_scope_label(UsageScope::Account), "This account");
    assert_eq!(usage_scope_label(UsageScope::Provider), "This provider");
}

#[test]
fn non_tree_scopes_keep_existing_four_metrics() {
    let eff = DelegationEfficiency {
        actual_total_tokens: 1_000,
        actual_cached_tokens: 250,
        active_agent_count: 2,
        ..Default::default()
    };
    let cards = scoped_usage_metrics(&eff, "This agent");
    assert_eq!(
        cards.each_ref().map(|c| c.label),
        [
            "Tokens",
            "Prompt cache",
            "Spend",
            "Saved by delegating (estimate)"
        ]
    );
    assert_eq!(cards[0].value, "1.0K total");
    assert_eq!(cards[0].sub, ["2 agents"]);
    assert_eq!(cards[1].value, "25% cached");
    assert_eq!(cards[2].value, "—");
    assert_eq!(cards[2].sub, ["No priced usage yet"]);
}

#[test]
fn a_scope_without_usage_shows_unknown_and_never_zero() {
    let loading = scoped_usage_metrics(&DelegationEfficiency::default(), "This account");
    assert_eq!(loading.each_ref().map(|c| c.value.as_str()), ["—"; 4]);
    assert_eq!(loading[0].sub, ["Still loading usage"]);
    let done = DelegationEfficiency {
        usage_pages_complete: true,
        ..Default::default()
    };
    let done = scoped_usage_metrics(&done, "This account");
    assert_eq!(done.each_ref().map(|c| c.value.as_str()), ["—"; 4]);
    assert_eq!(done[0].sub, ["No usage recorded yet"]);
    assert_eq!(done[2].sub, ["No priced usage yet"]);
}
