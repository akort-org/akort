use std::collections::BTreeMap;
use std::sync::Arc;

use akort_client::shadow::atlas::{ENV_STUDIO, MODEL_QWEN, POOL_STUDIO_GPU};

use super::role_chain::{
    try_add_fallback_entry, try_move_fallback_down, try_move_fallback_up, try_remove_fallback_entry,
};
use super::role_draft::hydrate_policy_draft_with_entries;
use super::*;

#[test]
fn fallback_policy_save_preserves_custom_chains_and_only_stages_entries_when_chain_dirty() {
    let custom_primary = v1::RouteTarget {
        environment_id: ENV_LOCAL.to_owned(),
        harness_key: "opencode".to_owned(),
        model_key: "custom-model".to_owned(),
        pool_key: "pool-custom".to_owned(),
        effort_key: Some("high".to_owned()),
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    };
    let mut policies = BTreeMap::new();
    policies.insert(
        "policy-role-reviewer".to_owned(),
        v1::FallbackPolicy {
            r#ref: Some(v1::Ref {
                kind: "policy".to_owned(),
                id: "policy-role-reviewer".to_owned(),
                revision: 4,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            scope: Some(v1::fallback_policy::Scope::RoleKey("reviewer".to_owned())),
            primary: Some(custom_primary.clone()),
            chain: Some(v1::FallbackChain {
                r#ref: Some(v1::Ref {
                    kind: "fallback_chain".to_owned(),
                    id: "chain-policy-role-reviewer".to_owned(),
                    revision: 4,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                entry_count: 2,
            }),
            trigger: Some(v1::FallbackTrigger {
                on_macro_quota: true,
                on_provider_outage_after_secs: Some(90),
                on_model_error: false,
                on_offline_use_local: true,
            }),
            failback: Some(v1::FailbackPolicy::FailbackNextTurn as i32),
        },
    );
    let snap = StoreSnapshot {
        environment_id: ENV_LOCAL.to_owned(),
        policies: Arc::new(policies),
        ..StoreSnapshot::default()
    };

    let stored_entries = vec![
        v1::FallbackEntry {
            r#ref: None,
            ordinal: 2,
            route: Some(v1::RouteTarget {
                environment_id: ENV_STUDIO.to_owned(),
                harness_key: HARNESS_LOCAL_V1.to_owned(),
                model_key: MODEL_QWEN.to_owned(),
                pool_key: POOL_STUDIO_GPU.to_owned(),
                effort_key: Some("medium".to_owned()),
                execution_mode: Some(v1::RouteExecutionMode::RemoteInferenceLocalExecution as i32),
            }),
            trigger_override: Some(v1::FallbackTrigger {
                on_macro_quota: false,
                on_provider_outage_after_secs: Some(120),
                on_model_error: true,
                on_offline_use_local: true,
            }),
        },
        v1::FallbackEntry {
            r#ref: None,
            ordinal: 1,
            route: Some(custom_primary.clone()),
            trigger_override: None,
        },
    ];

    // Unhydrated draft blocks chain edits until ListFallbackEntries finishes at policy revision.
    let mut unhydrated = hydrate_policy_draft_with_entries(&snap, "reviewer", None);
    assert_eq!(unhydrated.entries_loaded_revision, None);
    assert!(!chain_edits_ready(&snap, "reviewer", &unhydrated));
    let another = unhydrated.chain[0].clone();
    assert!(!try_add_fallback_entry(
        &snap,
        "reviewer",
        &mut unhydrated,
        another
    ));
    assert!(!try_move_fallback_up(&snap, "reviewer", &mut unhydrated, 0));
    assert!(!try_move_fallback_down(
        &snap,
        "reviewer",
        &mut unhydrated,
        0
    ));
    assert!(!try_remove_fallback_entry(
        &snap,
        "reviewer",
        &mut unhydrated,
        0
    ));
    assert!(!unhydrated.chain_dirty);

    // Trigger-only save while unhydrated still works and omits replacement entries.
    unhydrated.on_model_error = true;
    unhydrated.dirty = true;
    let (trig_policy, trig_entries) = build_fallback_policy_save(&snap, "reviewer", &unhydrated);
    assert!(trig_policy.trigger.as_ref().unwrap().on_model_error);
    assert!(trig_entries.is_empty());

    let cached_complete = CachedFallbackEntries {
        revision: 4,
        rows: stored_entries.clone(),
        completed_final_page: true,
    };
    let mut draft = hydrate_policy_draft_with_entries(&snap, "reviewer", Some(&cached_complete));
    assert!(chain_edits_ready(&snap, "reviewer", &draft));
    assert_eq!(draft.base, Some(("policy-role-reviewer".to_owned(), 4)));
    assert_eq!(draft.entries_loaded_revision, Some(4));
    assert_eq!(draft.outage_after_secs, Some(90));
    assert_eq!(draft.failback_policy, v1::FailbackPolicy::FailbackNextTurn);
    assert_eq!(draft.chain.len(), 2);
    assert_eq!(draft.chain[0].harness_key, "opencode");
    assert_eq!(draft.chain[1].harness_key, HARNESS_LOCAL_V1);
    assert_eq!(
        draft.chain[1]
            .trigger_override
            .as_ref()
            .and_then(|t| t.on_provider_outage_after_secs),
        Some(120)
    );

    // Trigger-only save (!chain_dirty) clamps outage to >=45s and omits replacement entries.
    draft.outage_after_secs = Some(30);
    draft.dirty = true;
    let (policy, entries) = build_fallback_policy_save(&snap, "reviewer", &draft);
    assert_eq!(policy.r#ref.as_ref().unwrap().id, "policy-role-reviewer");
    assert_eq!(policy.r#ref.as_ref().unwrap().revision, 4);
    assert_eq!(policy.primary, Some(custom_primary.clone()));
    assert_eq!(
        policy.scope,
        Some(v1::fallback_policy::Scope::RoleKey("reviewer".to_owned()))
    );
    assert_eq!(
        policy
            .trigger
            .as_ref()
            .unwrap()
            .on_provider_outage_after_secs,
        Some(MIN_OUTAGE_FAILOVER_SECS)
    );
    assert!(
        entries.is_empty(),
        "trigger-only save must omit replacement entries so custom chains are preserved"
    );

    // Chain edit (chain_dirty = true) preserves custom routes, order, effort_key and trigger_override.
    draft.chain.swap(0, 1);
    draft.chain_dirty = true;
    let (reordered_policy, reordered_entries) =
        build_fallback_policy_save(&snap, "reviewer", &draft);
    assert_eq!(reordered_entries.len(), 2);
    assert_eq!(reordered_entries[0].ordinal, 1);
    assert_eq!(reordered_entries[1].ordinal, 2);
    assert_eq!(
        reordered_entries[0].route.as_ref().unwrap().harness_key,
        HARNESS_LOCAL_V1
    );
    assert_eq!(
        reordered_entries[0]
            .route
            .as_ref()
            .unwrap()
            .effort_key
            .as_deref(),
        Some("medium")
    );
    assert_eq!(
        reordered_entries[0]
            .trigger_override
            .as_ref()
            .and_then(|t| t.on_provider_outage_after_secs),
        Some(120)
    );
    assert_eq!(
        reordered_policy.primary.as_ref().unwrap().harness_key,
        HARNESS_LOCAL_V1
    );

    // Unseeded role gets its own role-scoped id.
    let (new_policy, new_entries) =
        build_fallback_policy_save(&snap, "architect", &PolicyDraft::default());
    assert_eq!(
        new_policy.r#ref.as_ref().unwrap().id,
        "policy-role-architect"
    );
    assert_eq!(new_policy.r#ref.as_ref().unwrap().revision, 0);
    assert_eq!(
        new_policy.scope,
        Some(v1::fallback_policy::Scope::RoleKey("architect".to_owned()))
    );
    assert!(new_entries.is_empty());
}

#[test]
fn the_order_shown_starts_with_the_model_the_host_tries_first() {
    let route = |model: &str| v1::RouteTarget {
        environment_id: ENV_LOCAL.to_owned(),
        harness_key: "codex".to_owned(),
        model_key: model.to_owned(),
        pool_key: "pool".to_owned(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    };
    let entries = |models: &[&str]| -> Vec<v1::FallbackEntry> {
        models
            .iter()
            .zip(1u64..)
            .map(|(model, ordinal)| v1::FallbackEntry {
                ordinal,
                route: Some(route(model)),
                ..Default::default()
            })
            .collect()
    };
    let shown = |primary: &str, stored: &[&str]| -> Vec<String> {
        ordered_chain(Some(&route(primary)), &entries(stored))
            .into_iter()
            .map(|item| item.model_key)
            .collect()
    };
    assert_eq!(shown("a", &["a", "b"]), ["a", "b"]);
    assert_eq!(shown("a", &["b", "c"]), ["a", "b", "c"]);
    assert_eq!(shown("b", &["a", "b"]), ["b", "a"]);
    assert_eq!(shown("a", &[]), ["a"]);
}

#[test]
fn rules_without_triggers_are_shown_off_as_the_host_reads_them() {
    let policy = v1::FallbackPolicy {
        scope: Some(v1::fallback_policy::Scope::RoleKey("tester".to_owned())),
        ..Default::default()
    };
    let snapshot = StoreSnapshot {
        policies: Arc::new(BTreeMap::from([("policy-role-tester".to_owned(), policy)])),
        ..StoreSnapshot::default()
    };
    let draft = hydrate_policy_draft_with_entries(&snapshot, "tester", None);
    assert!(!draft.on_macro_quota && draft.outage_after_secs.is_none());
    assert!(!draft.on_model_error && !draft.on_offline_use_local);
    let unset = PolicyDraft::default();
    assert!(
        !unset.on_model_error && !unset.on_offline_use_local,
        "a choice nobody was shown is not stored as on"
    );
}
