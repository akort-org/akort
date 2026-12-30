//! `lane_inspect` carries `pipelining` only for lanes with pipelining state.

use akort_daemon_plan_engine::plan_engine::pipelining::{CodeReady, store};

use super::*;

#[tokio::test]
async fn lane_inspect_adds_pipelining_only_for_a_marked_lane() {
    let (daemon, dir) = open_daemon("lane-inspect-pipelining");
    let owner = Actor::owner();
    let args = json!({ "action": "lane_inspect", "node_id": ids::NODE_LOCATION_STREAM });
    let inspect = || dispatch_mcp_tool(&daemon, &owner, McpTool::PlanManage, Access::Full, &args);
    let before = inspect().await.expect("inspect");
    assert!(before.get("pipelining").is_none(), "{before}");

    let sha = "c1".repeat(20);
    let mark = CodeReady {
        code_ready: true,
        sha: sha.clone(),
        branch: Some("lane/location".into()),
        final_sha: None,
    };
    daemon
        .host(move |tx| store::put_mark(tx, ids::NODE_LOCATION_STREAM, mark))
        .await
        .expect("host")
        .expect("mark");
    let mut after = inspect().await.expect("inspect");
    assert_eq!(after["pipelining"]["code_ready"]["sha"], sha, "{after}");
    after
        .as_object_mut()
        .expect("payload object")
        .remove("pipelining");
    assert_eq!(after, before, "every other field keeps its value");
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
