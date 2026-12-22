use std::collections::BTreeSet;
use std::sync::Arc;

use super::helpers::{account_source, attachment, guide, reference, tab_binding, update_status};
use crate::store::bounded::rid;
use crate::store::load::optional;
use crate::store::{MAX_IMPORT_ITEMS, MAX_REQUESTS_RESIDENCY, StoreSnapshot};
use crate::v1::event::Change;
use crate::{ClientError, v1};

#[test]
fn malformed_transcript_attachments_are_refused_counted_and_marked_stale() {
    let mut view = StoreSnapshot::default();
    let item = |attachments| v1::TranscriptItem {
        r#ref: reference("transcript_item", "t1", 1),
        thread_id: "th".into(),
        attachments,
        ..Default::default()
    };
    let too_many = (0..=crate::sync::MAX_ATTACHMENTS_PER_ITEM)
        .map(|i| attachment(&format!("a{i}")))
        .collect();
    let before = view.transcript.clone();
    assert!(
        view.try_apply_change(Change::TranscriptItem(item(too_many)))
            .is_err()
    );
    assert!(Arc::ptr_eq(&before, &view.transcript));
    assert_eq!(view.rejected_malformed_events, 1);
    assert!(view.stale.contains("transcript"));

    let stale = view.stale.clone();
    view.apply_change(Change::TranscriptItem(item(vec![
        attachment("x"),
        attachment("x"),
    ])));
    assert_eq!(view.rejected_malformed_events, 2);
    assert!(Arc::ptr_eq(&stale, &view.stale), "already stale");

    view.try_apply_change(Change::TranscriptItem(item(vec![attachment("ok")])))
        .unwrap();
    assert_eq!(view.thread_transcript("th").len(), 1);
}

#[test]
fn unrelated_changes_leave_lane_gates_stale_and_route_events_shared() {
    let mut view = StoreSnapshot::default();
    view.mark_stale("prs");
    let (gates, stale, events) = (
        view.lane_gates.clone(),
        view.stale.clone(),
        view.route_events.clone(),
    );
    view.apply_change(Change::PlanNode(v1::PlanNode {
        id: "n".into(),
        revision: 1,
        ..Default::default()
    }));
    view.apply_change(Change::Invalidated(v1::Ref {
        kind: "prs".into(),
        ..Default::default()
    }));
    view.apply_change(Change::RouteEvent(v1::RouteEvent {
        r#ref: reference("route_event", "e", 1),
        ..Default::default()
    }));
    assert!(Arc::ptr_eq(&gates, &view.lane_gates));
    assert!(Arc::ptr_eq(&stale, &view.stale));
    assert_eq!(view.route_events.len(), 1);
    assert!(!Arc::ptr_eq(&events, &view.route_events));
}

#[test]
fn deletes_reach_every_wave4_collection() {
    let mut view = StoreSnapshot::default();
    view.apply_account_source(account_source("a", 1, 0))
        .unwrap();
    view.apply_model_approval_policy(v1::ModelApprovalPolicy {
        role_key: "role".into(),
        model_key: "model".into(),
        policy_revision: 1,
        ..Default::default()
    })
    .unwrap();
    view.apply_plan_adoption(v1::PlanAdoption {
        node_id: "n".into(),
        agent_id: "agent".into(),
        ..Default::default()
    })
    .unwrap();
    view.apply_design_gate(v1::DesignGate {
        target: Some(v1::Target {
            entity_id: Some("n".into()),
            ..Default::default()
        }),
        artifact: Some(v1::DesignArtifact {
            r#ref: reference("design_artifact", "n@1", 1),
            node_id: "n".into(),
            source: Some(v1::design_artifact::Source::Path(
                "ui/a.akort.design.json".into(),
            )),
            content_digest: "b".repeat(64),
            revision: 1,
            ..Default::default()
        }),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(view.design_artifacts_for_node("n").len(), 1);
    view.apply_import_manifest(v1::ImportManifest {
        r#ref: reference("import_manifest", "im", 1),
        ..Default::default()
    })
    .unwrap();
    view.apply_import_item(v1::ImportItem {
        r#ref: reference("import_item", "ii", 1),
        manifest_id: "im".into(),
        source_path: "a.jsonl".into(),
        ..Default::default()
    })
    .unwrap();
    view.apply_update_status(update_status()).unwrap();

    let del = |kind: &str, id: &str| {
        Change::Deleted(v1::Ref {
            kind: kind.into(),
            id: id.into(),
            ..Default::default()
        })
    };
    view.apply_change(del("account_source", "a"));
    view.apply_change(del("model_approval_policy", "role:model"));
    view.apply_change(del("plan_node", "n"));
    view.apply_change(del("design_artifact", "n@1"));
    view.apply_import_item(v1::ImportItem {
        r#ref: reference("import_item", "other", 1),
        manifest_id: "im2".into(),
        source_path: "b.jsonl".into(),
        ..Default::default()
    })
    .unwrap();
    view.apply_change(del("imports", "im"));
    assert_eq!(
        view.import_items.keys().collect::<Vec<_>>(),
        ["other"],
        "manifest delete cascades to its own items only"
    );
    assert!(!view.indexes.import_items_by_manifest.contains_key("im"));
    view.apply_change(del("import_item", "other"));
    assert!(view.indexes.import_items_by_manifest.is_empty());
    view.apply_change(del("update_status", ""));
    assert!(view.account_sources.is_empty());
    assert!(view.model_approval_policies.is_empty());
    assert!(view.plan_adoptions.is_empty());
    assert!(view.design_gates.is_empty());
    assert!(view.design_artifacts.is_empty());
    assert!(view.import_manifests.is_empty());
    assert!(view.import_items.is_empty());
    assert!(view.update_status.is_none());
    assert!(view.stale.is_empty(), "known kinds never mark stale");
}

#[test]
fn replace_keeps_shared_arcs_when_unchanged_and_drops_server_deletions() {
    let mut view = StoreSnapshot::default();
    view.replace_account_sources(vec![account_source("a", 1, 0), account_source("b", 1, 1)])
        .unwrap();
    let before = view.account_sources.clone();
    view.replace_account_sources(vec![account_source("b", 1, 1), account_source("a", 1, 0)])
        .unwrap();
    assert!(Arc::ptr_eq(&before, &view.account_sources));
    let mut bad = account_source("c", 1, 0);
    bad.generation = 0;
    bad.r#ref = reference("account_source", "c", 0);
    assert!(
        view.replace_account_sources(vec![account_source("a", 1, 0), bad])
            .is_err()
    );
    assert!(
        Arc::ptr_eq(&before, &view.account_sources),
        "validated up front"
    );
    view.replace_account_sources(vec![account_source("a", 1, 0)])
        .unwrap();
    assert_eq!(view.account_sources.len(), 1);

    let invalidate = |id: &str| {
        Change::Invalidated(v1::Ref {
            kind: "guides".into(),
            id: id.into(),
            ..Default::default()
        })
    };
    view.apply_change(invalidate("guide-pr-3"));
    view.apply_change(invalidate("other"));
    assert!(view.is_pr_guide_stale("pr") && view.is_pr_guide_stale("other"));
    assert!(
        !view.stale.contains("guides"),
        "per-PR invalidation is not global"
    );
    view.replace_pr_guide("pr", vec![guide("g2", "pr", 2), guide("g1", "pr", 1)])
        .unwrap();
    view.apply_pr_guide_entry(guide("o", "other", 0)).unwrap();
    let ids: Vec<&str> = view.pr_guide("pr").iter().map(|e| rid(&e.r#ref)).collect();
    assert_eq!(ids, ["g1", "g2"]);
    assert!(!view.is_pr_guide_stale("pr"));
    assert!(view.is_pr_guide_stale("other"), "other PRs stay stale");
    view.apply_change(invalidate(""));
    assert!(
        view.is_pr_guide_stale("pr"),
        "an id-less invalidation is global"
    );
    view.replace_pr_guide("pr", vec![guide("g1", "pr", 1), guide("g2", "pr", 2)])
        .unwrap();
    assert!(
        view.stale.contains("guides"),
        "one PR refresh never clears global staleness"
    );
    view.replace_pr_guide("pr", vec![guide("g1", "pr", 1)])
        .unwrap();
    assert_eq!(view.pr_guide("pr").len(), 1);
    assert_eq!(view.pr_guide("other").len(), 1);
    assert!(
        view.replace_pr_guide("pr", vec![guide("x", "other", 0)])
            .is_err()
    );
}

#[test]
fn hydration_counts_malformed_rows_and_keeps_the_rest() {
    let mut view = StoreSnapshot::default();
    view.apply_tab_binding(tab_binding("gone", "m")).unwrap();
    let mut bad = tab_binding("bad", "m");
    bad.attachment = None;
    view.hydrate(
        |v| &mut v.tab_bindings,
        vec![tab_binding("kept", "m"), bad],
        true,
    );
    assert_eq!(view.rejected_malformed_events, 1);
    let ids: Vec<&String> = view.tab_bindings.keys().collect();
    assert_eq!(ids, ["kept"]);
    assert_eq!(view.tab_bindings_for_mission("m").len(), 1);
}

#[test]
fn optional_wave4_reads_skip_incompatible_and_owner_only_reads() {
    for error in [
        ClientError::IncompatibleProtocol("x".into()),
        ClientError::Unauthorized("owner only".into()),
    ] {
        assert_eq!(optional::<()>(Err(error)), Ok(None));
    }
    for error in [
        ClientError::Transport("x".into()),
        ClientError::InvalidArgument("x".into()),
        ClientError::InvalidPageCut("x".into()),
        ClientError::Conflict("x".into()),
    ] {
        assert_eq!(optional::<()>(Err(error.clone())), Err(error));
    }
}

#[test]
fn replace_never_regresses_a_newer_cached_row() {
    let mut view = StoreSnapshot::default();
    view.apply_account_source(account_source("a", 3, 0))
        .unwrap();
    view.replace_account_sources(vec![account_source("a", 2, 7), account_source("b", 1, 0)])
        .unwrap();
    assert_eq!(view.account_sources["a"].generation, 3);
    assert_eq!(view.account_sources.len(), 2);
    view.replace_pr_guide("pr", vec![guide("g", "pr", 0)])
        .unwrap();
    let mut newer = guide("g", "pr", 0);
    newer.r#ref = reference("guide_entry", "g", 5);
    newer.title = "newer".into();
    view.apply_pr_guide_entry(newer).unwrap();
    view.replace_pr_guide("pr", vec![guide("g", "pr", 0)])
        .unwrap();
    assert_eq!(view.pr_guides["g"].title, "newer");
}

#[test]
fn stale_or_identical_deltas_keep_arcs_and_lane_gates() {
    let mut view = StoreSnapshot::default();
    let node = v1::PlanNode {
        id: "n".into(),
        revision: 2,
        ..Default::default()
    };
    view.apply_change(Change::PlanNode(node.clone()));
    Arc::make_mut(&mut view.lane_gates).insert("n".into(), Default::default());
    let (nodes, gates) = (view.plan_nodes.clone(), view.lane_gates.clone());
    view.apply_change(Change::PlanNode(node.clone()));
    view.apply_change(Change::PlanNode(v1::PlanNode {
        revision: 1,
        title: Some("old".into()),
        ..node.clone()
    }));
    assert!(Arc::ptr_eq(&nodes, &view.plan_nodes));
    assert!(Arc::ptr_eq(&gates, &view.lane_gates));

    let finding = v1::Finding {
        r#ref: reference("finding", "f", 1),
        lane_id: "n".into(),
        ..Default::default()
    };
    view.apply_change(Change::Finding(finding.clone()));
    Arc::make_mut(&mut view.lane_gates).insert("n".into(), Default::default());
    let gates = view.lane_gates.clone();
    view.apply_change(Change::Finding(finding));
    let pr = v1::PullRequest {
        r#ref: reference("pull_request", "p", 1),
        lane_id: "n".into(),
        ..Default::default()
    };
    view.apply_change(Change::PullRequest(pr.clone()));
    Arc::make_mut(&mut view.lane_gates).insert("n".into(), Default::default());
    let gates_after_pr = view.lane_gates.clone();
    view.apply_change(Change::PullRequest(pr));
    assert!(Arc::ptr_eq(&gates_after_pr, &view.lane_gates));
    assert!(view.lane_gates.contains_key("n"));
    drop(gates);

    let item = v1::TranscriptItem {
        r#ref: reference("transcript_item", "t", 1),
        thread_id: "th".into(),
        ..Default::default()
    };
    view.apply_change(Change::TranscriptItem(item.clone()));
    let transcript = view.transcript.clone();
    view.apply_change(Change::TranscriptItem(item));
    assert!(Arc::ptr_eq(&transcript, &view.transcript));
}

#[test]
fn f718_request_eviction_and_manifest_cascade_use_their_indexes() {
    let mut view = StoreSnapshot::default();
    let request = |id: &str, resolved: bool| v1::OwnerRequest {
        r#ref: reference("owner_request", id, 1),
        resolution: resolved.then(Default::default),
        ..Default::default()
    };
    for i in 0..MAX_REQUESTS_RESIDENCY {
        view.apply_change(Change::OwnerRequest(request(
            &format!("r{i:05}"),
            i % 100 == 50,
        )));
    }
    assert_eq!(view.indexes.resolved_request_ids.len(), 10);
    view.apply_change(Change::OwnerRequest(request("z0", true)));
    assert_eq!(view.requests.len(), MAX_REQUESTS_RESIDENCY);
    assert!(
        !view.requests.contains_key("r00050"),
        "lowest resolved goes first"
    );
    assert!(view.requests.contains_key("z0") && view.requests.contains_key("r00000"));
    assert!(view.indexes.resolved_request_ids.contains("z0"));
    assert!(!view.indexes.resolved_request_ids.contains("r00050"));
    view.apply_change(Change::OwnerRequest(v1::OwnerRequest {
        r#ref: reference("owner_request", "r00150", 2),
        ..Default::default()
    }));
    assert!(
        !view.indexes.resolved_request_ids.contains("r00150"),
        "reopened"
    );
    view.apply_change(Change::Deleted(v1::Ref {
        kind: "owner_request".into(),
        id: "r00250".into(),
        ..Default::default()
    }));
    assert!(!view.indexes.resolved_request_ids.contains("r00250"));
    assert!(
        view.indexes
            .resolved_request_ids
            .iter()
            .all(|id| view.requests[id].resolution.is_some())
    );

    let item = |id: &str, manifest: &str| v1::ImportItem {
        r#ref: reference("import_item", id, 1),
        manifest_id: manifest.into(),
        source_path: format!("{id}.jsonl"),
        ..Default::default()
    };
    let mut view = StoreSnapshot::default();
    for i in 0..MAX_IMPORT_ITEMS {
        view.apply_import_item(item(&format!("i{i:05}"), if i < 3 { "a" } else { "b" }))
            .unwrap();
    }
    view.apply_import_item(item("zz", "c")).unwrap();
    assert_eq!(view.import_items.len(), MAX_IMPORT_ITEMS);
    assert_eq!(
        view.indexes.import_items_by_manifest["a"].len(),
        2,
        "eviction unindexes"
    );
    view.apply_import_item(v1::ImportItem {
        r#ref: reference("import_item", "zz", 2),
        ..item("zz", "a")
    })
    .unwrap();
    assert!(
        !view.indexes.import_items_by_manifest.contains_key("c"),
        "moves reindex"
    );
    assert_eq!(view.import_items_for_manifest("a").len(), 3);
    view.replace_import_items_for_manifest("a", vec![item("i00001", "a")])
        .unwrap();
    assert_eq!(view.import_items_for_manifest("a").len(), 1);
    assert!(!view.import_items.contains_key("zz"));
    view.apply_change(Change::Deleted(v1::Ref {
        kind: "imports".into(),
        id: "a".into(),
        ..Default::default()
    }));
    assert!(!view.import_items.contains_key("i00001"));
    assert_eq!(view.import_items.len(), MAX_IMPORT_ITEMS - 3);
    let indexed: usize = view
        .indexes
        .import_items_by_manifest
        .values()
        .map(BTreeSet::len)
        .sum();
    assert_eq!(indexed, view.import_items.len(), "zero orphans");
}
