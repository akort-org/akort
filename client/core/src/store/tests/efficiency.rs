use std::sync::Arc;

use crate::store::{DelegationEfficiency, StoreSnapshot};
use crate::v1;

pub(super) fn sample(
    id: &str,
    agent: &str,
    input: u64,
    cached: u64,
    output: u64,
    cost_micros: u64,
) -> v1::UsageSample {
    v1::UsageSample {
        r#ref: Some(v1::Ref {
            kind: "usage".into(),
            id: id.into(),
            revision: 1,
            environment_id: "env-local".into(),
        }),
        event_id: format!("evt-{id}"),
        account_key: "acct".into(),
        agent_id: agent.into(),
        model_key: "model".into(),
        input_tokens: input,
        output_tokens: output,
        cached_tokens: cached,
        cost_micros: Some(cost_micros),
        occurred_at: None,
        cache_write_5m_tokens: 0,
        cache_write_1h_tokens: 0,
        reasoning_tokens: 0,
        context_window_tokens: None,
        long_context_tier_hit: false,
        compaction_occurred: false,
        role_key: String::new(),
        is_coordinator: false,
        root_model_cost_micros: None,
    }
}

#[test]
fn delegation_efficiency_empty_snapshot_returns_all_zeros() {
    let snap = StoreSnapshot::default();
    assert_eq!(
        snap.delegation_efficiency(),
        DelegationEfficiency::default()
    );
}

#[test]
fn delegation_efficiency_single_agent_has_zero_savings() {
    let mut snap = StoreSnapshot::default();
    Arc::make_mut(&mut snap.usage_samples).insert(
        "u1".into(),
        sample("u1", "agent-a", 20_000, 180_000, 30_000, 2_000_000),
    );
    let eff = snap.delegation_efficiency();
    assert_eq!(eff.active_agent_count, 1);
    assert_eq!(eff.actual_total_tokens, 230_000);
    assert_eq!(eff.estimated_single_thread_tokens, 230_000);
    assert_eq!(eff.estimated_single_thread_cost_micros, 2_000_000);
    assert_eq!(eff.input_token_savings_pct, 0);
}

#[test]
fn delegation_efficiency_crosses_200k_surcharge_cliff_and_derives_plan_metrics() {
    let mut below = StoreSnapshot::default();
    for (id, agent) in [("u1", "a1"), ("u2", "a2"), ("u3", "a3"), ("u4", "a4")] {
        Arc::make_mut(&mut below.usage_samples).insert(
            id.into(),
            sample(id, agent, 10_000, 100_000, 10_000, 1_000_000),
        );
    }
    let eff_below = below.delegation_efficiency();
    assert_eq!(eff_below.active_agent_count, 4);
    assert!(eff_below.input_token_savings_pct > 50);
    assert!(eff_below.estimated_single_thread_cost_micros > eff_below.actual_cost_micros);

    // Scale each agent's tokens & cost by 4x so summed context crosses 200k (320k > 200k).
    let mut above = StoreSnapshot::default();
    for (id, agent) in [("u1", "a1"), ("u2", "a2"), ("u3", "a3"), ("u4", "a4")] {
        Arc::make_mut(&mut above.usage_samples).insert(
            id.into(),
            sample(id, agent, 40_000, 400_000, 40_000, 4_000_000),
        );
    }
    let eff_above = above.delegation_efficiency();
    assert_eq!(
        eff_above.input_token_savings_pct,
        eff_below.input_token_savings_pct
    );
    assert!(
        eff_above.estimated_single_thread_cost_micros
            > eff_below.estimated_single_thread_cost_micros * 4,
        "crossing the 200k cliff must add a long-context surcharge beyond linear scaling"
    );

    let nodes = Arc::make_mut(&mut above.plan_nodes);
    nodes.insert(
        "n-plan-1".into(),
        v1::PlanNode {
            id: "n-plan-1".into(),
            kind: Some(v1::PlanNodeKind::Lane as i32),
            review_count: 1,
            verdict: Some(v1::Verdict::Approve as i32),
            exclusive_resource: Some("ios-01".into()),
            ..Default::default()
        },
    );
    nodes.insert(
        "n-plan-2".into(),
        v1::PlanNode {
            id: "n-plan-2".into(),
            kind: Some(v1::PlanNodeKind::Lane as i32),
            review_count: 2,
            verdict: Some(v1::Verdict::Approve as i32),
            exclusive_resource: Some("ios-01".into()),
            ..Default::default()
        },
    );
    nodes.insert(
        "n-hotfix".into(),
        v1::PlanNode {
            id: "n-hotfix".into(),
            kind: Some(v1::PlanNodeKind::Hotfix as i32),
            review_count: 3,
            verdict: Some(v1::Verdict::RequestChanges as i32),
            ..Default::default()
        },
    );
    nodes.insert(
        "n-decision".into(),
        v1::PlanNode {
            id: "n-decision".into(),
            kind: Some(v1::PlanNodeKind::Decision as i32),
            ..Default::default()
        },
    );
    nodes.insert(
        "n-decision-resolved".into(),
        v1::PlanNode {
            id: "n-decision-resolved".into(),
            kind: Some(v1::PlanNodeKind::Decision as i32),
            verdict: Some(v1::Verdict::Approve as i32),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut above.findings).insert(
        "f-conflict".into(),
        v1::Finding {
            r#ref: Some(v1::Ref {
                kind: "finding".into(),
                id: "f-conflict".into(),
                revision: 1,
                environment_id: "env-local".into(),
            }),
            lane_id: "n-plan-2".into(),
            summary: "Stream file conflict".into(),
            state: Some(v1::FindingState::Open as i32),
            disposition: Some(v1::TriageDisposition::BoundLane as i32),
            ..Default::default()
        },
    );
    let eff_plan = above.delegation_efficiency();
    assert!(eff_plan.has_cost_data);
    assert_eq!(eff_plan.priced_sample_count, 4);
    assert_eq!(eff_plan.total_sample_count, 4);
    assert!(eff_plan.all_samples_priced);
    assert!(!eff_plan.usage_pages_complete);
    assert_eq!(eff_plan.planned_lane_count, 2);
    assert_eq!(eff_plan.planned_reviewed_count, 2);
    assert_eq!(eff_plan.planned_first_pass_count, 1);
    assert_eq!(eff_plan.planned_first_pass_pct, 50);
    assert_eq!(eff_plan.planned_avg_rounds_tenths, 15);
    assert_eq!(eff_plan.adhoc_lane_count, 1);
    assert_eq!(eff_plan.adhoc_reviewed_count, 1);
    assert_eq!(eff_plan.adhoc_first_pass_count, 0);
    assert_eq!(eff_plan.adhoc_first_pass_pct, 0);
    assert_eq!(eff_plan.adhoc_avg_rounds_tenths, 30);
    assert_eq!(eff_plan.resolved_spec_decisions, 1);
    assert_eq!(eff_plan.open_spec_decisions, 1);
    assert_eq!(eff_plan.precode_spec_catches, 2);
    assert_eq!(eff_plan.delta_review_saves, 0);
    assert_eq!(eff_plan.file_lock_collisions, 0);

    Arc::make_mut(&mut above.plan_nodes)
        .get_mut("n-plan-1")
        .unwrap()
        .reviewed_sha = Some("abc1234".into());
    Arc::make_mut(&mut above.lane_gates).insert(
        "n-plan-1".into(),
        v1::LaneGate {
            eligible: true,
            head_sha: "abc1234".into(),
            blocker_count: 0,
            ..Default::default()
        },
    );
    Arc::make_mut(&mut above.file_locks).insert(
        "lock-1".into(),
        v1::FileLock {
            repo_id: "atlas-app".into(),
            canonical_path: "src/shared.rs".into(),
            holder_lane_id: "n-plan-1".into(),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut above.file_locks).insert(
        "lock-2".into(),
        v1::FileLock {
            repo_id: "atlas-app".into(),
            canonical_path: "src/shared.rs".into(),
            holder_lane_id: "n-plan-2".into(),
            ..Default::default()
        },
    );
    let eff_verified = above.delegation_efficiency();
    assert_eq!(eff_verified.delta_review_saves, 1);
    assert_eq!(eff_verified.file_lock_collisions, 1);
}

#[test]
fn delegation_efficiency_scoped_filters_and_honest_zero_reviews_and_missing_cost() {
    let mut snap = StoreSnapshot {
        usage_pages_complete: true,
        ..Default::default()
    };
    Arc::make_mut(&mut snap.accounts).insert(
        "acct-codex".into(),
        v1::Account {
            harness_key: "codex".into(),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snap.accounts).insert(
        "acct-claude".into(),
        v1::Account {
            harness_key: "claude".into(),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snap.missions).insert(
        "m1".into(),
        v1::Mission {
            r#ref: Some(v1::Ref {
                kind: "mission".into(),
                id: "m1".into(),
                revision: 1,
                environment_id: "env-local".into(),
            }),
            root_id: "a1".into(),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snap.agents).insert(
        "a1".into(),
        v1::Agent {
            r#ref: Some(v1::Ref {
                kind: "agent".into(),
                id: "a1".into(),
                revision: 1,
                environment_id: "env-local".into(),
            }),
            ..Default::default()
        },
    );
    let mut no_cost = sample("u1", "a1", 10_000, 5_000, 20_000, 0);
    no_cost.account_key = "acct-codex".into();
    no_cost.cost_micros = None;
    let mut with_cost = sample("u2", "a2", 20_000, 10_000, 40_000, 900_000);
    with_cost.account_key = "acct-claude".into();
    Arc::make_mut(&mut snap.usage_samples).insert("u1".into(), no_cost);
    Arc::make_mut(&mut snap.usage_samples).insert("u2".into(), with_cost);
    Arc::make_mut(&mut snap.plan_nodes).insert(
        "n-unreviewed".into(),
        v1::PlanNode {
            id: "n-unreviewed".into(),
            kind: Some(v1::PlanNodeKind::Hotfix as i32),
            owner: "a1".into(),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snap.plan_nodes).insert(
        "n-adhoc-first-pass".into(),
        v1::PlanNode {
            id: "n-adhoc-first-pass".into(),
            kind: Some(v1::PlanNodeKind::Hotfix as i32),
            owner: "a2".into(),
            review_count: 1,
            verdict: Some(v1::Verdict::Approve as i32),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snap.plan_nodes).insert(
        "n-open-decision".into(),
        v1::PlanNode {
            id: "n-open-decision".into(),
            kind: Some(v1::PlanNodeKind::Decision as i32),
            owner: "a1".into(),
            ..Default::default()
        },
    );

    let codex = snap.delegation_efficiency_scoped(Some("m1"), None, None, Some("codex"));
    assert!(!codex.has_cost_data);
    assert_eq!(codex.priced_sample_count, 0);
    assert_eq!(codex.total_sample_count, 1);
    assert!(!codex.all_samples_priced);
    assert!(codex.usage_pages_complete);
    assert_eq!(codex.actual_total_tokens, 35_000);
    assert_eq!(codex.actual_cost_micros, 0);
    assert_eq!(codex.estimated_single_thread_cost_micros, 0);
    assert_eq!(codex.adhoc_lane_count, 0);
    assert_eq!(codex.adhoc_reviewed_count, 0);
    assert_eq!(codex.adhoc_first_pass_count, 0);
    assert_eq!(codex.adhoc_first_pass_pct, 0);

    let by_account = snap.delegation_efficiency_scoped(None, None, Some("acct-claude"), None);
    assert!(by_account.has_cost_data);
    assert_eq!(by_account.priced_sample_count, 1);
    assert_eq!(by_account.total_sample_count, 1);
    assert!(by_account.all_samples_priced);
    assert_eq!(by_account.actual_cost_micros, 900_000);
    assert_eq!(by_account.estimated_single_thread_cost_micros, 900_000);
    assert_eq!(by_account.active_agent_count, 1);

    let all = snap.delegation_efficiency();
    assert!(all.has_cost_data);
    assert_eq!(all.priced_sample_count, 1);
    assert_eq!(all.total_sample_count, 2);
    assert!(!all.all_samples_priced);
    assert_eq!(all.estimated_single_thread_cost_micros, 0);
    assert_eq!(all.adhoc_lane_count, 2);
    assert_eq!(all.adhoc_reviewed_count, 1);
    assert_eq!(all.adhoc_first_pass_count, 1);
    assert_eq!(all.adhoc_first_pass_pct, 100);
    assert_eq!(all.resolved_spec_decisions, 0);
    assert_eq!(all.open_spec_decisions, 1);
    assert_eq!(all.precode_spec_catches, 0);
}
