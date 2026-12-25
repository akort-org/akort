use std::collections::BTreeMap;

use super::super::handoff::*;
use super::super::*;

#[test]
fn handoff_divider_formats_headline_carried_stats_and_cache_impact() {
    let mut models = BTreeMap::new();
    models.insert(
        "codex/gpt-5".to_owned(),
        v1::Model {
            harness_key: "codex".to_owned(),
            model_key: "gpt-5".to_owned(),
            label: "Codex · GPT-5".to_owned(),
            ..Default::default()
        },
    );
    models.insert(
        "claude/claude-opus".to_owned(),
        v1::Model {
            harness_key: "claude".to_owned(),
            model_key: "claude-opus".to_owned(),
            label: "Claude Opus".to_owned(),
            ..Default::default()
        },
    );
    let mut accounts = BTreeMap::new();
    accounts.insert(
        "codex-studio".to_owned(),
        v1::Account {
            harness_key: "codex".to_owned(),
            label: "Studio".to_owned(),
            ..Default::default()
        },
    );
    accounts.insert(
        "codex-north".to_owned(),
        v1::Account {
            harness_key: "codex".to_owned(),
            label: "North".to_owned(),
            ..Default::default()
        },
    );
    let snapshot = StoreSnapshot {
        models: Arc::new(models),
        accounts: Arc::new(accounts),
        provider_listing: super::listing(&[("claude", "Claude"), ("codex", "Codex")]),
        ..StoreSnapshot::default()
    };
    let notice = v1::HandoffNotice {
        from_route: Some(v1::RouteTarget {
            harness_key: "codex".to_owned(),
            model_key: "gpt-5".to_owned(),
            ..Default::default()
        }),
        to_route: Some(v1::RouteTarget {
            harness_key: "codex".to_owned(),
            model_key: "gpt-5".to_owned(),
            ..Default::default()
        }),
        reason: Some(v1::HandoffReason::Quota as i32),
        summary_stats: Some(v1::HandoffSummaryStats {
            turns_compacted: 12,
            tokens_before: 18_400,
            tokens_after: 6_100,
            files_touched: 3,
        }),
        cache_impact: Some(v1::CacheImpact::Cold as i32),
        from_account_key: "codex-studio".to_owned(),
        to_account_key: "codex-north".to_owned(),
        context_policy: Some(v1::ContextPolicy::Compact as i32),
        pin_generation: 2,
        artifact_ref: None,
    };

    assert_eq!(
        format_handoff_headline(&snapshot, &notice, "10:42"),
        "Context handoff · Codex · GPT-5 (Studio) → Codex · GPT-5 (North) · Auto · quota · 10:42"
    );
    assert_eq!(
        format_handoff_concise_headline(&snapshot, &notice),
        "Context handoff · Studio → North"
    );
    assert_eq!(
        format_handoff_route_detail(&snapshot, &notice, "10:42"),
        "Codex · GPT-5 (Studio) → Codex · GPT-5 (North) · Auto · quota · 10:42"
    );
    assert_eq!(
        format_handoff_carried_line(&notice),
        "Smart summary · 12 turns compacted · 18.4k tok → 6.1k tok"
    );
    assert_eq!(
        handoff_cache_impact_label(notice.cache_impact),
        "Prompt cache rebuilt on new provider"
    );
    assert_eq!(
        handoff_cache_impact_label(Some(v1::CacheImpact::Warm as i32)),
        "Warm cache preserved"
    );
    assert_eq!(
        handoff_cache_impact_label(Some(v1::CacheImpact::Partial as i32)),
        "Partial cache rebuild"
    );

    let keep_with_stale_compacted = v1::HandoffNotice {
        context_policy: Some(v1::ContextPolicy::Keep as i32),
        summary_stats: Some(v1::HandoffSummaryStats {
            turns_compacted: 2,
            tokens_before: 1_840,
            tokens_after: 1_840,
            files_touched: 1,
        }),
        ..notice.clone()
    };
    assert_eq!(
        format_handoff_carried_line(&keep_with_stale_compacted),
        "Full context · 1.8k tok retained"
    );

    let keep_zero = v1::HandoffNotice {
        context_policy: Some(v1::ContextPolicy::Keep as i32),
        summary_stats: Some(v1::HandoffSummaryStats::default()),
        ..notice.clone()
    };
    assert_eq!(
        format_handoff_carried_line(&keep_zero),
        "Full context requested"
    );
    let keep_none = v1::HandoffNotice {
        context_policy: Some(v1::ContextPolicy::Keep as i32),
        summary_stats: None,
        ..notice.clone()
    };
    assert_eq!(
        format_handoff_carried_line(&keep_none),
        "Full context requested"
    );

    let compact_without_counts = v1::HandoffNotice {
        context_policy: Some(v1::ContextPolicy::Compact as i32),
        summary_stats: Some(v1::HandoffSummaryStats::default()),
        ..notice.clone()
    };
    assert_eq!(
        format_handoff_carried_line(&compact_without_counts),
        "Smart summary requested"
    );
    let compact_none_stats = v1::HandoffNotice {
        context_policy: Some(v1::ContextPolicy::Compact as i32),
        summary_stats: None,
        ..notice.clone()
    };
    assert_eq!(
        format_handoff_carried_line(&compact_none_stats),
        "Smart summary requested"
    );

    let fresh = v1::HandoffNotice {
        context_policy: Some(v1::ContextPolicy::Fresh as i32),
        ..notice.clone()
    };
    assert_eq!(
        format_handoff_carried_line(&fresh),
        "Fresh start · clean context"
    );
    let fresh_none_stats = v1::HandoffNotice {
        context_policy: Some(v1::ContextPolicy::Fresh as i32),
        summary_stats: None,
        ..notice.clone()
    };
    assert_eq!(
        format_handoff_carried_line(&fresh_none_stats),
        "Fresh start requested"
    );

    let staged = akort_ui_session::session::StagedHandoff {
        target_route: v1::RouteTarget::default(),
        account_key: String::new(),
        display_label: "Claude Opus · Max".to_owned(),
        context_mode: akort_ui_session::session::HandoffContextMode::SmartSummary,
        timing: akort_ui_session::session::HandoffTiming::AfterCurrentTurn,
    };
    assert_eq!(
        input::staged::format_staged_handoff_pill_summary(&staged, false),
        "Next message → Claude Opus · Max · Smart summary"
    );
    assert_eq!(
        input::staged::format_staged_handoff_pill_summary(&staged, true),
        "Queued for next turn → Claude Opus · Max · Smart summary"
    );

    let cross_model = v1::HandoffNotice {
        from_route: Some(v1::RouteTarget {
            harness_key: "claude".to_owned(),
            model_key: "claude-opus".to_owned(),
            ..Default::default()
        }),
        to_route: Some(v1::RouteTarget {
            harness_key: "codex".to_owned(),
            model_key: "gpt-5".to_owned(),
            ..Default::default()
        }),
        ..notice
    };
    assert_eq!(
        format_handoff_concise_headline(&snapshot, &cross_model),
        "Context handoff · Opus → GPT-5"
    );

    let undescribed = StoreSnapshot::default();
    assert_eq!(
        format_handoff_concise_headline(&undescribed, &cross_model),
        "Context handoff · claude-opus → gpt-5"
    );
    let by_harness = |key: &str| {
        Some(v1::RouteTarget {
            harness_key: key.to_owned(),
            ..Default::default()
        })
    };
    let harness_only = v1::HandoffNotice {
        from_route: by_harness("claude"),
        to_route: by_harness("made-up"),
        ..cross_model
    };
    assert_eq!(
        format_handoff_concise_headline(&snapshot, &harness_only),
        "Context handoff · Claude → made-up"
    );
}
