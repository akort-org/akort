use akort_proto::v1;
use serde_json::json;

use super::access::open_daemon;
use crate::daemon::Actor;
use crate::fixture::ids;
use crate::mcp::catalog::{Access, McpTool};
use crate::mcp::tools::handlers::dispatch_mcp_tool;

#[tokio::test]
async fn plan_manage_dispatches_reads_and_lane_inspect() {
    let (daemon, dir) = open_daemon("plan");
    let owner = Actor::owner();
    let nodes = dispatch_mcp_tool(
        &daemon,
        &owner,
        McpTool::PlanManage,
        Access::Full,
        &json!({ "action": "list_nodes", "mission_id": ids::MISSION_LIVE, "client_request_id": akort_proto::new_request_id() }),
    )
    .await
    .expect("list_nodes");
    assert_eq!(nodes["view"], "nodes");
    assert!(!nodes["nodes"].as_array().expect("nodes").is_empty());

    let gate = dispatch_mcp_tool(
        &daemon,
        &owner,
        McpTool::PlanManage,
        Access::ReadOnly,
        &json!({ "action": "get_lane_gate", "node_id": ids::NODE_MAP_VIEW }),
    )
    .await
    .expect("get_lane_gate");
    assert_eq!(gate["view"], "lane_gate");

    let inspect = dispatch_mcp_tool(
        &daemon,
        &owner,
        McpTool::PlanManage,
        Access::ReadOnly,
        &json!({ "action": "lane_inspect", "node_id": ids::NODE_MAP_VIEW }),
    )
    .await
    .expect("lane_inspect");
    assert_eq!(inspect["node_id"], ids::NODE_MAP_VIEW);
    assert!(inspect["diffstat"].is_null());
    for key in ["verification", "review", "gate", "findings", "pr"] {
        assert!(inspect.get(key).is_some(), "missing {key}");
    }
    assert!(
        serde_json::to_string(&inspect).expect("json").len() < 1_200,
        "lane_inspect stays compact"
    );

    let missing = dispatch_mcp_tool(
        &daemon,
        &owner,
        McpTool::PlanManage,
        Access::Full,
        &json!({ "action": "lane_inspect", "node_id": "no-such-lane" }),
    )
    .await
    .expect_err("missing lane");
    assert_eq!(missing.code(), "NOT_FOUND");
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn plan_manage_validate_denies_scoped_caller_with_hidden_lane() {
    use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
    let (daemon, dir) = open_daemon("plan-validate-hidden");
    let hidden_lane = "f354-hidden-cross-mission-lane";
    daemon
        .plan_add_node(
            ids::MISSION_SEARCH,
            "atlas-app",
            v1::PlanNode {
                id: hidden_lane.into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                requires_pr: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("add hidden lane in another mission");

    let authority = McpTokenAuthority::new().expect("authority");
    let mint_actor = |agent_id: &'static str, role_key: &'static str, mission_id: &'static str| {
        let (daemon, authority) = (daemon.clone(), authority.clone());
        async move {
            crate::mcp::tools::test_support::install_live_pin(&daemon, agent_id).await;
            let pin = daemon
                .read(|state| state.get::<v1::Pin>(agent_id).map(|pin| pin.generation))
                .expect("live pin");
            let minted = authority
                .mint_agent_token(
                    &daemon,
                    MintTokenSpec {
                        agent_id: agent_id.into(),
                        role_key: role_key.into(),
                        mission_id: mission_id.into(),
                        owner_epoch: 1,
                        pin_generation: pin,
                    },
                )
                .await
                .expect("mint");
            authority
                .verify_agent_token(&daemon, minted.bearer())
                .await
                .expect("verify")
        }
    };
    let scoped = mint_actor(ids::AGENT_OFFLINE_SUITE, "worker", ids::MISSION_LIVE).await;
    let owner_args = json!({ "action": "validate", "mission_id": ids::MISSION_LIVE });

    // Phase 1: the hidden cross-mission node has no edge into MISSION_LIVE yet, so same-mission
    // callers see only their own visible DAG while cross-mission validation stays denied.
    let isolated = dispatch_mcp_tool(
        &daemon,
        &scoped,
        McpTool::PlanManage,
        Access::ReadOnly,
        &owner_args,
    )
    .await
    .expect("hidden node in another mission does not leak into this mission's graph");
    assert_eq!(isolated["advisory"], true, "{isolated}");
    assert!(
        !isolated.to_string().contains(hidden_lane),
        "hidden lane must not surface: {isolated}"
    );
    let cross_mission = dispatch_mcp_tool(
        &daemon,
        &scoped,
        McpTool::PlanManage,
        Access::ReadOnly,
        &json!({ "action": "validate", "mission_id": ids::MISSION_SEARCH }),
    )
    .await
    .expect_err("validate denies another mission");
    assert_eq!(cross_mission.code(), "PERMISSION_DENIED", "{cross_mission}");

    // Phase 2: the cross-mission edge makes the edge itself invisible to the scoped caller.
    daemon
        .plan_add_edge(ids::NODE_MAP_VIEW, hidden_lane)
        .await
        .expect("edge reaching the hidden lane");
    let denied = dispatch_mcp_tool(
        &daemon,
        &scoped,
        McpTool::PlanManage,
        Access::ReadOnly,
        &owner_args,
    )
    .await
    .expect_err("scoped caller cannot see the hidden cross-mission edge");
    assert_eq!(denied.code(), "PERMISSION_DENIED", "{denied}");

    let owner_payload = dispatch_mcp_tool(
        &daemon,
        &Actor::owner(),
        McpTool::PlanManage,
        Access::ReadOnly,
        &owner_args,
    )
    .await
    .expect("owner validates the mission");
    assert_eq!(owner_payload["advisory"], true, "{owner_payload}");
    assert!(owner_payload["metrics"]["node_count"].is_u64());
    assert!(owner_payload["diagnostics"].is_array());

    let root = mint_actor("agent-ai-root", "coordinator", ids::MISSION_IMPORT).await;
    let import_payload = dispatch_mcp_tool(
        &daemon,
        &root,
        McpTool::PlanManage,
        Access::ReadOnly,
        &json!({ "action": "validate", "mission_id": ids::MISSION_IMPORT }),
    )
    .await
    .expect("full-mission root validates its mission");
    assert_eq!(import_payload["advisory"], true, "{import_payload}");
    assert!(import_payload["metrics"]["node_count"].is_u64());
    assert!(import_payload["diagnostics"].is_array());
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
