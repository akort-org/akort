//! `ListNodePipelining` and `ReconcileUpstream` against the Atlas fixture.

use std::sync::Arc;

use akort_client::shadow::atlas::*;
use akort_client::{AkortClient, Command, v1};

use super::common::{issue_code, meta, phase, shadow, store, target};

fn on(node_id: &str) -> v1::Target {
    v1::Target {
        node_id: Some(node_id.into()),
        ..target()
    }
}

async fn list(client: &Arc<dyn AkortClient>, mission: &str) -> Vec<v1::NodePipelining> {
    let request = v1::ListNodePipeliningRequest {
        window: Some(v1::Window {
            target: Some(v1::Target {
                mission_id: Some(mission.into()),
                ..target()
            }),
            ..Default::default()
        }),
    };
    let listed = client.list_node_pipelining(request).await.expect("list");
    assert!(listed.page.is_some() && listed.at.is_some());
    listed.rows
}

async fn row(client: &Arc<dyn AkortClient>, node_id: &str) -> v1::NodePipelining {
    let mut rows = list(client, MISSION_LIVE).await.into_iter();
    rows.find(|row| row.node_id == node_id).expect("row")
}

async fn nodes(client: &Arc<dyn AkortClient>) -> Vec<v1::PlanNode> {
    let listed = client.list_nodes(v1::ListNodesRequest::default()).await;
    listed.expect("nodes").rows
}

async fn reconcile(client: &Arc<dyn AkortClient>, node_id: &str, revision: u64) -> v1::Receipt {
    let request = v1::ReconcileUpstreamRequest {
        meta: meta(on(node_id), revision),
    };
    client.reconcile_upstream(request).await.expect("receipt")
}

#[tokio::test]
async fn the_fixture_has_one_node_per_state() {
    let (client, _) = shadow();
    let rows = list(&client, MISSION_LIVE).await;
    let ids: Vec<&str> = rows.iter().map(|row| row.node_id.as_str()).collect();
    let expected = [NODE_LOCATION_STREAM, NODE_MAP_VIEW, NODE_POSITION_EVENT];
    assert_eq!(ids, expected);
    assert!(list(&client, "mission-unknown").await.is_empty());

    let [conflicted, reconciled, marked] = rows.as_slice() else {
        panic!("three rows");
    };
    assert_eq!(conflicted.state(), v1::ReconcileStateKind::NeedsReconcile);
    let upstream = &conflicted.upstreams[0];
    assert!(upstream.speculative);
    assert_eq!(upstream.prerequisite_id, NODE_POSITION_EVENT);
    assert_eq!(upstream.reason, "contract_bumped");
    assert_eq!((upstream.paths.len(), upstream.paths_total), (2, 2));
    assert_eq!(upstream.bumped_contracts.len(), 1);

    assert_eq!(reconciled.state(), v1::ReconcileStateKind::Reconciled);
    assert!(reconciled.upstreams[0].reconciled_sha.is_some());

    assert!(marked.code_ready && marked.upstreams.is_empty());
    assert_eq!(marked.code_ready_sha, upstream.base_sha);
    assert_eq!(marked.final_sha, upstream.final_sha);
}

#[tokio::test]
async fn reconciling_settles_the_conflicted_lane() {
    let (client, _) = shadow();
    let before = list(&client, MISSION_LIVE).await;
    let nodes_before = nodes(&client).await;
    let revision = |rows: &[v1::PlanNode]| {
        let node = rows.iter().find(|node| node.id == NODE_LOCATION_STREAM);
        node.expect("node").revision
    };
    let at = revision(&nodes_before);

    let stale = reconcile(&client, NODE_LOCATION_STREAM, at + 1).await;
    assert_eq!(issue_code(&stale), Some(v1::IssueCode::RevisionConflict));
    let done = reconcile(&client, NODE_POSITION_EVENT, 0).await;
    assert_eq!(issue_code(&done), Some(v1::IssueCode::GateBlocked));
    assert_eq!(list(&client, MISSION_LIVE).await, before);

    let accepted = reconcile(&client, NODE_LOCATION_STREAM, at).await;
    assert_eq!(phase(&accepted), v1::ReceiptPhase::Accepted);
    assert_eq!(accepted.result.expect("intent").kind, "plan_reconciles");

    let settled = row(&client, NODE_LOCATION_STREAM).await;
    assert_eq!(settled.state(), v1::ReconcileStateKind::Reconciled);
    assert!(!settled.reconcile_running);
    let upstream = &settled.upstreams[0];
    assert_eq!(upstream.state(), v1::ReconcileStateKind::Reconciled);
    assert!(upstream.reconciled_sha.is_some() && upstream.reason.is_empty());
    assert!(upstream.paths.is_empty() && upstream.bumped_contracts.is_empty());
    assert_eq!(revision(&nodes(&client).await), at + 1);
    for untouched in [NODE_MAP_VIEW, NODE_POSITION_EVENT] {
        let now = row(&client, untouched).await;
        assert!(before.contains(&now), "{untouched}");
    }
}

#[tokio::test]
async fn a_node_without_upstreams_has_nothing_to_queue() {
    let (client, _) = shadow();
    let before = nodes(&client).await;
    let receipt = reconcile(&client, NODE_MOBILE_BUNDLE, 0).await;
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
    assert_eq!(nodes(&client).await, before);
}

#[tokio::test]
async fn the_store_submits_the_command() {
    let (client, controls) = shadow();
    let command = Command::ReconcileUpstream(v1::ReconcileUpstreamRequest {
        meta: meta(on(NODE_LOCATION_STREAM), 0),
    });
    let receipt = store(&client).submit(command).await.expect("receipt");
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Accepted);
    assert_eq!(controls.dispatch_count("reconcile_upstream"), 1);
}
