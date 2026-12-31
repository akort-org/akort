use std::sync::Arc;

use akort_daemon_authz::authz::BuiltInTool;
use akort_daemon_mission::harness::workspace::WorkspaceResolver;

use super::next_step::{RailView, rail};
use super::test_support::{TempDir, live_agent, open_seeded};
use super::*;
use crate::clock::ManualClock;
use crate::daemon::DaemonConfig;
use crate::fixture::{at, ids};

const NAME: &str = "akort.attach_design";
const STEP: &str = "step-with-design";
const PATH: &str = "design/screens/map.akd";
const FILES: [(&str, &str); 2] = [
    ("design/akdesign.toml", "name = \"demo\"\n"),
    (PATH, "artboard \"Map\" id=\"home\" w=100 h=100 {\n}\n"),
];

async fn attach(daemon: &AkortDaemon, actor: &Actor, args: Value) -> Result<Value, McpError> {
    dispatch_mcp_tool(daemon, actor, McpTool::AttachDesign, Access::Full, &args).await
}

/// A daemon whose live mission has a workspace with a design, and a step that the Location stream lead owns.
async fn open_with_design(dir: &TempDir) -> Arc<AkortDaemon> {
    let root = dir.path().join("repo");
    for (path, content) in FILES {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("folder");
        std::fs::write(file, content).expect("write");
    }
    // A symlinked temp dir such as `/var` on macOS would be refused as a root.
    #[cfg(unix)]
    let root = std::fs::canonicalize(root).expect("canonical workspace");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    let resolver =
        WorkspaceResolver::new([("atlas-app+atlas-api".to_owned(), root)]).expect("resolver");
    let daemon = crate::daemon::test_support::template::open(
        DaemonConfig::new(&state_dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed()
            .with_workspaces(Arc::new(resolver)),
    )
    .expect("open daemon with a workspace");
    daemon
        .host(|tx| {
            tx.put(v1::PlanNode {
                id: STEP.into(),
                revision: 1,
                kind: Some(v1::PlanNodeKind::Lane as i32),
                owner: ids::AGENT_LOCATION_STREAM.into(),
                requires_pr: Some(false),
                ..Default::default()
            });
            let meta = crate::state::NodeMeta {
                mission_id: ids::MISSION_LIVE.into(),
                repo_id: "atlas-app".into(),
                ..Default::default()
            };
            tx.internal().nodes.insert(STEP.into(), meta);
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed step");
    daemon
}

#[test]
fn only_coordinators_and_implementers_list_the_tool() {
    for role in CanonicalRole::ALL {
        let tools = list_tools_for_role(role);
        let listed = tools.iter().find(|tool| tool.name == NAME);
        let expected = matches!(
            role,
            CanonicalRole::Root
                | CanonicalRole::SubCoordinator
                | CanonicalRole::Lead
                | CanonicalRole::Implementer
                | CanonicalRole::HighReasoningImplementer
        );
        assert_eq!(listed.is_some(), expected, "{}", role.as_str());
        let Some(tool) = listed else { continue };
        assert_eq!(
            tool.input_schema,
            json!({
                "type": "object",
                "required": ["node_id", "path"],
                "properties": { "node_id": {}, "path": {} }
            })
        );
    }
}

#[test]
fn update_role_can_take_the_tool_away_or_leave_only_it() {
    let role = CanonicalRole::Implementer;
    let surface = |cap: BuiltInTool| RoleSurface {
        allowed_builtin_tools: Some(vec![cap.name().to_owned()]),
        custom_roles: Vec::new(),
    };
    let only = surface(BuiltInTool::AttachDesign);
    let tools = project_tools_for_role(role, &only);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, NAME);
    assert!(authorize_call(Some((role, &only)), McpTool::AttachDesign, None).is_ok());

    let without = surface(BuiltInTool::PlanRead);
    let tools = project_tools_for_role(role, &without);
    assert!(tools.iter().all(|tool| tool.name != NAME));
    let denied = authorize_call(Some((role, &without)), McpTool::AttachDesign, None)
        .expect_err("narrowed away");
    assert_eq!(denied.code(), "PERMISSION_DENIED");
}

#[tokio::test]
async fn a_bad_path_or_an_unknown_key_is_refused_with_the_rule() {
    let dir = TempDir::new("attach-refused");
    let daemon = open_seeded(&dir);
    let actor = Actor::owner();
    for (path, rule) in [
        ("", "path is required"),
        ("/design/map.akd", "repo-relative"),
        ("C:/design/map.akd", "drive prefix"),
        ("c:map.akd", "drive prefix"),
        ("design\\map.akd", "backslash"),
        ("../map.akd", "repo-relative"),
        ("design/../map.akd", "repo-relative"),
        ("https://example.com/map.fig", "repo-relative"),
        ("design/map.png", ".akd, .akdesign or .fig"),
        ("design/.akd", ".akd, .akdesign or .fig"),
    ] {
        let args = json!({ "node_id": STEP, "path": path });
        let err = attach(&daemon, &actor, args).await.expect_err(path);
        assert_eq!(err.code(), "INVALID_ARGUMENT", "{path}");
        assert!(err.to_string().contains(rule), "{path}: {err}");
    }
    for key in ["external_ref", "content_digest", "expected_revision"] {
        let args = json!({ "node_id": STEP, "path": PATH, key: "x" });
        let err = attach(&daemon, &actor, args).await.expect_err(key);
        assert_eq!(err.code(), "INVALID_ARGUMENT", "{key}");
        assert!(err.to_string().contains(key), "{err}");
    }
    let err = attach(&daemon, &actor, json!({ "path": PATH }))
        .await
        .expect_err("no step");
    assert!(err.to_string().contains("node_id"), "{err}");
    daemon.shutdown();
}

#[tokio::test]
async fn an_attached_design_returns_its_revision_and_waits_for_the_owner() {
    let dir = TempDir::new("attach-accepted");
    let daemon = open_with_design(&dir).await;
    let lead = live_agent(&daemon, ids::AGENT_LOCATION_STREAM, "lead").await;
    for revision in [1, 2] {
        let args = json!({ "node_id": STEP, "path": PATH });
        let attached = attach(&daemon, &lead, args).await.expect("attach");
        assert!(!payload_is_error(&attached), "{attached}");
        assert_eq!(attached["design_revision"], revision, "{attached}");
        assert_eq!(attached["status"], "waiting for the owner's decision");
        assert_eq!(attached["result"]["id"], format!("{STEP}@{revision}"));
    }

    let args = json!({ "node_id": STEP, "path": "design/screens/gone.akd" });
    let refused = attach(&daemon, &lead, args)
        .await
        .expect("a rejected receipt");
    assert!(payload_is_error(&refused), "{refused}");
    assert!(refused["issue"]["code"].is_string(), "{refused}");
    for key in ["design_revision", "status"] {
        assert_eq!(refused.get(key), None, "{refused}");
    }
    daemon.shutdown();
}

#[test]
fn an_agent_blocked_by_the_design_gate_is_told_to_attach_a_design() {
    let view = RailView {
        agent_id: "agent-x",
        role: CanonicalRole::Lead,
        allow: None,
        mission_id: ids::MISSION_LIVE,
    };
    let blocked = json!({
        "phase": "rejected",
        "issue": {
            "code": v1::IssueCode::GateBlocked.as_str_name(),
            "blockers": { "kind": "design_gate", "id": STEP },
        },
    });
    let state = DaemonState::default();
    let step = rail(&state, &view, Some(McpTool::Implement), Ok(&blocked));
    assert!(
        step.hint.contains(NAME) && step.hint.contains(STEP),
        "{step:?}"
    );
    assert_eq!(step.recommended_tool, None, "the path is unknown");
    assert_eq!(step.recommended_args, None);
}
