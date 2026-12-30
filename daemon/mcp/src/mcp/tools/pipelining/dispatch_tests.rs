//! Sends every recommended call exactly as it was given.

use akort_daemon_plan_engine::plan_engine::pipelining::store;

use super::super::test_support::{install_live_pin, live_agent};
use super::test_support::{Lane, N, P, git};
use super::*;
use crate::fixture::ids;

#[tokio::test]
async fn a_verification_without_a_selectable_commit_names_the_argument() {
    let lane = Lane::new("pipelining-omitted", false).await;
    let verify = json!({ "action": "verify", "node_id": N });
    let refused = lane.send(McpTool::LaneVerify, &verify).await;
    let refused = refused.expect_err("no head").to_string();
    assert!(refused.contains("head_sha="), "{refused}");
    assert!(!refused.contains("baseline_ref="), "{refused}");

    let second = lane.daemon.host(|tx| {
        let mut rows = tx.internal().pipelining.upstreams[N].clone();
        let row = rows.remove(P).expect("row");
        store::put_upstream(tx, N, "spec-q", row)
    });
    second.await.expect("host").expect("second upstream");
    let mut verify = json!({ "action": "verify", "node_id": N, "head_sha": lane.head });
    let refused = lane.send(McpTool::LaneVerify, &verify).await;
    let error = refused.expect_err("two launch commits, no baseline");
    assert_eq!(error.code(), "INVALID_ARGUMENT");
    let refused = error.to_string();
    assert!(refused.contains("baseline_ref="), "{refused}");
    assert!(!refused.contains("head_sha="), "{refused}");

    verify["baseline_ref"] =
        json!({ "kind": "refs", "id": git(&lane.tree, &["rev-parse", "HEAD~1"]) });
    let accepted = lane.send(McpTool::LaneVerify, &verify).await;
    let accepted = accepted.expect("receipt");
    assert_eq!(accepted["phase"], "accepted", "{accepted}");

    install_live_pin(&lane.daemon, ids::AGENT_CLIENT).await;
    let stranger = live_agent(&lane.daemon, ids::AGENT_CLIENT, "lead").await;
    let bare = json!({ "action": "verify", "node_id": N });
    let tool = McpTool::LaneVerify;
    let denied = dispatch_mcp_tool(&lane.daemon, &stranger, tool, Access::Full, &bare).await;
    let denied = denied.expect_err("not its lane");
    assert_eq!(denied.code(), "PERMISSION_DENIED");
}

#[tokio::test]
async fn only_a_binding_pr_supplies_the_default_head() {
    let lane = Lane::new("pipelining-pr-head", false).await;
    let link = async |required: bool, head: &str| {
        let head = head.to_owned();
        let linked = lane.daemon.host(move |tx| {
            tx.put(v1::PullRequest {
                r#ref: Some(tx.make_ref("prs", "spec-pr", 1)),
                lane_id: N.into(),
                head_sha: head,
                ..Default::default()
            });
            let mut node = tx.get::<v1::PlanNode>(N).expect("node").clone();
            node.requires_pr = Some(required);
            tx.put(node);
            Ok(())
        });
        linked.await.expect("host").expect("link");
    };
    let bare = json!({ "action": "verify", "node_id": N });
    let pr_head = "8".repeat(40);
    for (required, head) in [(false, pr_head.as_str()), (true, "")] {
        link(required, head).await;
        let refused = lane.send(McpTool::LaneVerify, &bare).await;
        let refused = refused.expect_err("no head to pick").to_string();
        assert!(refused.contains("head_sha="), "{required}: {refused}");
    }

    link(false, &pr_head).await;
    let at_tip = json!({ "action": "verify", "node_id": N, "head_sha": lane.head });
    let sent = lane.send(McpTool::LaneVerify, &at_tip).await;
    assert_eq!(sent.expect("receipt")["phase"], "accepted");
    let sent = lane.send(McpTool::LaneVerify, &bare).await;
    assert_eq!(sent.expect("receipt")["phase"], "accepted");
    assert_eq!(lane.queued().await.0, lane.head, "not the linked PR's head");

    link(true, &pr_head).await;
    let sent = lane.send(McpTool::LaneVerify, &bare).await;
    assert_eq!(sent.expect("receipt")["phase"], "accepted");
    assert_eq!(lane.queued().await.0, pr_head);
}
