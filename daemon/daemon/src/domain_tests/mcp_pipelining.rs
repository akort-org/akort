//! Sends every recommended call exactly as it was given.

use std::time::Duration;

use serde_json::json;

use crate::mcp::catalog::McpTool;
use crate::mcp::tools::test_support::pipelining::{Lane, N, git, reconcile_within};
use crate::plan_engine::pipelining::spawn_reconcile_worker;

#[tokio::test]
async fn the_verification_recommended_after_a_move_is_queued_at_the_moved_tip() {
    for adopted in [false, true] {
        let lane = Lane::new("pipelining-moved", adopted).await;
        let worker = spawn_reconcile_worker(lane.daemon.clone());
        let answer = lane.reconcile().await;
        assert_eq!(answer["reconcile"], "reconciled", "{answer}");
        let tip = git(&lane.tree, &["rev-parse", "HEAD"]);
        assert_ne!(tip, lane.head, "the lane was moved");

        let recommended = &answer["next_step"];
        assert_eq!(recommended["recommended_tool"], McpTool::LaneVerify.name());
        let args = &recommended["recommended_args"];
        assert_eq!(args["head_sha"], tip, "adopted: {adopted}");
        let step = lane.rail();
        assert_eq!(
            step.recommended_tool.as_deref(),
            Some(McpTool::LaneVerify.name()),
            "{step:?}"
        );
        assert_eq!(step.recommended_args.as_ref(), Some(args), "{step:?}");

        let sent = lane.send(McpTool::LaneVerify, args).await;
        let receipt = sent.expect("receipt");
        assert_eq!(receipt["phase"], "accepted", "{receipt}");
        let (head, baseline) = lane.queued().await;
        assert_eq!(head, tip);
        assert_eq!(answer["pipelining"]["verify_baseline"]["sha"], baseline);
        lane.daemon.shutdown();
        worker.await.expect("worker");
    }
}

#[tokio::test]
async fn the_retry_of_an_unfinished_wait_returns_the_original_receipt() {
    let lane = Lane::new("pipelining-retry", false).await;
    let args = json!({
        "action": "reconcile_upstream",
        "node_id": N,
        "expected_revision": 1,
    });
    let request_id = akort_proto::new_request_id();
    let sent = args.as_object().expect("object");
    let limit = Duration::from_millis(50);
    let first = reconcile_within(&lane.daemon, &lane.lead, sent, &request_id, limit).await;
    let (first, _) = first.expect("answer");
    assert_eq!(first["reconcile"], "running", "{first}");
    let mut expected = args.clone();
    expected["client_request_id"] = json!(request_id);
    let retry = &first["next_step"]["recommended_args"];
    assert_eq!(retry, &expected);

    let worker = spawn_reconcile_worker(lane.daemon.clone());
    let second = lane.send(McpTool::LaneComplete, retry).await;
    let second = second.expect("the retry is a replay");
    assert_eq!(second["result"], first["result"]);
    assert_eq!(second["committed_cursor"], first["committed_cursor"]);
    assert_eq!(second["reconcile"], "reconciled", "{second}");
    lane.daemon.shutdown();
    worker.await.expect("worker");
}
