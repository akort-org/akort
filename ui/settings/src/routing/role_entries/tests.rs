use std::collections::BTreeMap;
use std::sync::Arc;

use akort_client::shadow::atlas::{MODEL_CLAUDE_OPUS, POOL_CLAUDE};

use super::role_chain::{
    try_add_fallback_entry, try_move_fallback_down, try_move_fallback_up, try_remove_fallback_entry,
};
use super::role_draft::{hydrate_policy_draft_with_entries, route_to_chain_draft};
use super::role_save::build_fallback_policy_save;
use super::*;

#[tokio::test]
async fn fallback_chain_edits_require_final_page_and_entry_count_match() {
    let mut policies = BTreeMap::new();
    let primary = v1::RouteTarget {
        environment_id: ENV_LOCAL.to_owned(),
        harness_key: HARNESS_CLAUDE.to_owned(),
        model_key: MODEL_CLAUDE_OPUS.to_owned(),
        pool_key: POOL_CLAUDE.to_owned(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    };
    policies.insert(
        "policy-role-reviewer".to_owned(),
        v1::FallbackPolicy {
            r#ref: Some(v1::Ref {
                kind: "policy".to_owned(),
                id: "policy-role-reviewer".to_owned(),
                revision: 7,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            scope: Some(v1::fallback_policy::Scope::RoleKey("reviewer".to_owned())),
            primary: Some(primary.clone()),
            chain: Some(v1::FallbackChain {
                r#ref: Some(v1::Ref {
                    kind: "fallback_chain".to_owned(),
                    id: "chain-policy-role-reviewer".to_owned(),
                    revision: 7,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                entry_count: 3,
            }),
            trigger: Some(v1::FallbackTrigger {
                on_macro_quota: true,
                on_provider_outage_after_secs: Some(60),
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

    let make_entry = |ordinal: u64, model_key: &str| v1::FallbackEntry {
        r#ref: None,
        ordinal,
        route: Some(v1::RouteTarget {
            environment_id: ENV_LOCAL.to_owned(),
            harness_key: HARNESS_CLAUDE.to_owned(),
            model_key: model_key.to_owned(),
            pool_key: POOL_CLAUDE.to_owned(),
            effort_key: None,
            execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        }),
        trigger_override: None,
    };

    // Hitting the 20-page cap while has_more stays true leaves completed_final_page == false.
    let mut cap_page = 0u64;
    let (capped_rows, capped_complete) = collect_fallback_entry_pages(|_| {
        cap_page += 1;
        let row = make_entry(cap_page, &format!("model-{cap_page}"));
        let next_token = format!("page-{cap_page}");
        async move {
            Ok(v1::ListFallbackEntriesResponse {
                rows: vec![row],
                page: Some(v1::PageInfo {
                    has_more: true,
                    next_page_token: next_token,
                    total_count_hint: None,
                }),
                at: None,
            })
        }
    })
    .await
    .expect("capped pagination returns Ok");
    assert_eq!(capped_rows.len(), 20);
    assert!(!capped_complete);

    let capped_cache = CachedFallbackEntries {
        revision: 7,
        rows: capped_rows,
        completed_final_page: capped_complete,
    };
    let mut capped_draft =
        hydrate_policy_draft_with_entries(&snap, "reviewer", Some(&capped_cache));
    assert_eq!(capped_draft.entries_loaded_revision, None);
    assert!(!chain_edits_ready(&snap, "reviewer", &capped_draft));
    let another = route_to_chain_draft(&primary, None);
    assert!(!try_add_fallback_entry(
        &snap,
        "reviewer",
        &mut capped_draft,
        another.clone()
    ));
    assert!(!try_move_fallback_up(
        &snap,
        "reviewer",
        &mut capped_draft,
        1
    ));
    assert!(!try_move_fallback_down(
        &snap,
        "reviewer",
        &mut capped_draft,
        0
    ));
    assert!(!try_remove_fallback_entry(
        &snap,
        "reviewer",
        &mut capped_draft,
        0
    ));
    capped_draft.on_model_error = true;
    capped_draft.dirty = true;
    let (trig_pol, trig_entries) = build_fallback_policy_save(&snap, "reviewer", &capped_draft);
    assert!(trig_pol.trigger.as_ref().unwrap().on_model_error);
    assert!(trig_entries.is_empty());

    // has_more == true with empty next_page_token also stays incomplete.
    let (broken_rows, broken_complete) = collect_fallback_entry_pages(|_| async {
        Ok(v1::ListFallbackEntriesResponse {
            rows: vec![
                make_entry(1, "m1"),
                make_entry(2, "m2"),
                make_entry(3, "m3"),
            ],
            page: Some(v1::PageInfo {
                has_more: true,
                next_page_token: String::new(),
                total_count_hint: None,
            }),
            at: None,
        })
    })
    .await
    .expect("empty token pagination returns Ok");
    assert!(!broken_complete);
    let broken_cache = CachedFallbackEntries {
        revision: 7,
        rows: broken_rows,
        completed_final_page: broken_complete,
    };
    let broken_draft = hydrate_policy_draft_with_entries(&snap, "reviewer", Some(&broken_cache));
    assert_eq!(broken_draft.entries_loaded_revision, None);
    assert!(!chain_edits_ready(&snap, "reviewer", &broken_draft));

    // Final page reached (!has_more), but fewer entries than policy.entry_count stays blocked.
    let (short_rows, short_complete) = collect_fallback_entry_pages(|_| async {
        Ok(v1::ListFallbackEntriesResponse {
            rows: vec![make_entry(1, "m1"), make_entry(2, "m2")],
            page: Some(v1::PageInfo {
                has_more: false,
                next_page_token: String::new(),
                total_count_hint: None,
            }),
            at: None,
        })
    })
    .await
    .expect("short final page returns Ok");
    assert!(short_complete);
    assert_eq!(short_rows.len(), 2);
    let short_cache = CachedFallbackEntries {
        revision: 7,
        rows: short_rows,
        completed_final_page: short_complete,
    };
    let mut short_draft = hydrate_policy_draft_with_entries(&snap, "reviewer", Some(&short_cache));
    assert_eq!(short_draft.entries_loaded_revision, None);
    assert!(!chain_edits_ready(&snap, "reviewer", &short_draft));
    assert!(!try_add_fallback_entry(
        &snap,
        "reviewer",
        &mut short_draft,
        another
    ));
    let (_, short_save_entries) = build_fallback_policy_save(&snap, "reviewer", &short_draft);
    assert!(short_save_entries.is_empty());

    // Reaching !has_more with entries.len() >= policy.entry_count unlocks chain edits.
    let mut ok_page = 0u64;
    let (full_rows, full_complete) = collect_fallback_entry_pages(|_| {
        ok_page += 1;
        let page_num = ok_page;
        async move {
            if page_num == 1 {
                Ok(v1::ListFallbackEntriesResponse {
                    rows: vec![make_entry(1, "m1"), make_entry(2, "m2")],
                    page: Some(v1::PageInfo {
                        has_more: true,
                        next_page_token: "p2".to_owned(),
                        total_count_hint: None,
                    }),
                    at: None,
                })
            } else {
                Ok(v1::ListFallbackEntriesResponse {
                    rows: vec![make_entry(3, "m3")],
                    page: Some(v1::PageInfo {
                        has_more: false,
                        next_page_token: String::new(),
                        total_count_hint: None,
                    }),
                    at: None,
                })
            }
        }
    })
    .await
    .expect("multi-page fetch succeeds");
    assert!(full_complete);
    assert_eq!(full_rows.len(), 3);
    let full_cache = CachedFallbackEntries {
        revision: 7,
        rows: full_rows,
        completed_final_page: full_complete,
    };
    let full_draft = hydrate_policy_draft_with_entries(&snap, "reviewer", Some(&full_cache));
    assert_eq!(full_draft.entries_loaded_revision, Some(7));
    assert!(chain_edits_ready(&snap, "reviewer", &full_draft));
}
