use akort_proto::v1;
use serde_json::{Value, json};

use super::access::open_daemon;
use crate::daemon::Actor;
use crate::fixture::ids;
use crate::mcp::catalog::{Access, McpTool};
use crate::mcp::tools::handlers::dispatch_mcp_tool;

fn adopt_args() -> Value {
    json!({ "action": "adopt", "agent_id": "agent-x", "node_id": "node-x", "plan_id": "plan-x" })
}

#[tokio::test]
async fn plan_adopt_is_root_only_validated_and_routes_to_the_adopt_seam() {
    let (daemon, dir) = open_daemon("adopt");
    let owner = Actor::owner();
    let call = |access, args: Value| {
        let (daemon, owner) = (&daemon, &owner);
        async move { dispatch_mcp_tool(daemon, owner, McpTool::PlanManage, access, &args).await }
    };
    let routed = call(Access::Full, adopt_args())
        .await
        .expect_err("unknown agent");
    assert_eq!(routed.code(), "NOT_FOUND");
    for access in [Access::Subtree, Access::ReadOnly] {
        let denied = call(access, adopt_args()).await.expect_err("full only");
        assert_eq!(denied.code(), "PERMISSION_DENIED", "{access:?}");
    }
    for missing in ["agent_id", "node_id", "plan_id"] {
        let mut args = adopt_args();
        args.as_object_mut().expect("object").remove(missing);
        let invalid = call(Access::Full, args).await.expect_err("required");
        assert_eq!(invalid.code(), "INVALID_ARGUMENT", "{missing}");
    }
    let mut stray = adopt_args();
    stray["patch_ref"] = json!({ "id": "p" });
    let invalid = call(Access::Full, stray).await.expect_err("stray key");
    assert_eq!(invalid.code(), "INVALID_ARGUMENT");
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

fn transcript_args(extra: Value) -> Value {
    let mut args = json!({ "action": "read_transcript", "agent_id": ids::AGENT_EVENTS });
    for (key, value) in extra.as_object().expect("object") {
        args[key] = value.clone();
    }
    args
}

#[tokio::test]
async fn read_transcript_validates_bounds_before_authorizing_the_read() {
    use akort_daemon_authz::authz::cross_read::MIN_TRANSCRIPT_READ_TOKENS;
    use akort_proto::{MAX_TRANSCRIPT_READ_ITEMS, MAX_TRANSCRIPT_READ_TOKENS};
    let (daemon, dir) = open_daemon("read-transcript");
    let lead = Actor::agent(
        "tok-lead",
        ids::AGENT_COORDINATOR,
        "lead",
        ids::MISSION_LIVE,
        1,
        0,
    );
    let call = |actor: &Actor, args: Value| {
        let daemon = &daemon;
        let actor = actor.clone();
        async move { dispatch_mcp_tool(daemon, &actor, McpTool::SubtreeRead, Access::Full, &args).await }
    };
    let invalid_cases = [
        json!({ "max_tokens": MAX_TRANSCRIPT_READ_TOKENS + 1 }),
        json!({ "max_tokens": 0 }),
        json!({ "max_tokens": 1 }),
        json!({ "max_tokens": MIN_TRANSCRIPT_READ_TOKENS - 1 }),
        json!({ "max_items": MAX_TRANSCRIPT_READ_ITEMS + 1 }),
        json!({ "max_items": 0 }),
        json!({ "tail": MAX_TRANSCRIPT_READ_ITEMS + 1 }),
        json!({ "tail": 0 }),
        json!({ "tail": 3, "after_ordinal": 7 }),
        json!({ "thread_id": "thread-x" }),
        json!({ "stray_key": 1 }),
        json!({ "max_tokens": -1 }),
        json!({ "after_ordinal": -1 }),
        json!({ "max_items": "5" }),
    ];
    for extra in invalid_cases {
        for actor in [Actor::owner(), lead.clone()] {
            let err = call(&actor, transcript_args(extra.clone()))
                .await
                .expect_err("invalid bounds must fail before authorization");
            assert_eq!(err.code(), "INVALID_ARGUMENT", "{actor:?} {extra}");
        }
    }
    let invalid_targets = [
        json!({ "action": "read_transcript" }),
        json!({ "action": "read_transcript", "agent_id": "" }),
        json!({ "action": "read_transcript", "thread_id": "" }),
        json!({ "action": "read_transcript", "agent_id": 123 }),
        json!({ "action": "read_transcript", "thread_id": 123 }),
    ];
    for bad_target in invalid_targets {
        for actor in [Actor::owner(), lead.clone()] {
            let err = call(&actor, bad_target.clone())
                .await
                .expect_err("invalid target must fail before authorization");
            assert_eq!(err.code(), "INVALID_ARGUMENT", "{actor:?} {bad_target}");
        }
    }
    let valid_cases = [
        json!({}),
        json!({ "max_tokens": MIN_TRANSCRIPT_READ_TOKENS }),
        json!({ "max_tokens": MAX_TRANSCRIPT_READ_TOKENS, "max_items": MAX_TRANSCRIPT_READ_ITEMS }),
        json!({ "max_items": 1 }),
        json!({ "tail": MAX_TRANSCRIPT_READ_ITEMS }),
        json!({ "after_ordinal": 0 }),
        json!({ "after_ordinal": u64::MAX }),
    ];
    let mut expected_denial: Option<String> = None;
    for extra in valid_cases {
        let page = call(&Actor::owner(), transcript_args(extra.clone()))
            .await
            .unwrap_or_else(|err| panic!("owner read {extra}: {}", err.code()));
        if extra.get("after_ordinal") == Some(&json!(u64::MAX)) {
            assert_eq!(
                page["items"],
                json!([]),
                "past-end cursor returns empty page"
            );
            assert_eq!(page["next_after_ordinal"], Value::Null);
        }
        if extra.get("max_items") == Some(&json!(1)) {
            assert!(
                page["items"].as_array().expect("items").len() <= 1,
                "max_items=1 cap exceeded: {page}"
            );
        }
        let err = call(&lead, transcript_args(extra.clone()))
            .await
            .expect_err("an inactive lead is denied after bounds pass");
        assert_eq!(err.code(), "PERMISSION_DENIED", "{extra}");
        let message = err.to_string();
        match &expected_denial {
            Some(prev) => assert_eq!(&message, prev, "denial wording must stay uniform"),
            None => expected_denial = Some(message),
        }
    }
    let expected_denial = expected_denial.expect("recorded denial");
    for denied_call in [
        json!({ "action": "read_transcript", "thread_id": "thread-x" }),
        json!({ "action": "read_transcript", "agent_id": "agent-does-not-exist" }),
    ] {
        for actor in [Actor::owner(), lead.clone()] {
            let err = call(&actor, denied_call.clone())
                .await
                .expect_err("unknown or unauthorized target denied");
            assert_eq!(err.code(), "PERMISSION_DENIED", "{actor:?} {denied_call}");
            assert_eq!(err.to_string(), expected_denial, "{actor:?} {denied_call}");
        }
    }
    let existing_thread_err = call(
        &lead,
        json!({ "action": "read_transcript", "thread_id": ids::THREAD_MAP_VIEW }),
    )
    .await
    .expect_err("inactive lead denied on existing thread");
    assert_eq!(existing_thread_err.code(), "PERMISSION_DENIED");
    assert_eq!(existing_thread_err.to_string(), expected_denial);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

fn red_before_green() -> Value {
    let sha = "a".repeat(40);
    json!({
        "test_command": "cargo test -p akort-daemon --lib x",
        "test_ids": ["x::y"],
        "red_at_sha": sha,
        "red_exit_code": 101,
        "red_output_digest": "sha256:red",
        "red_excerpt": "panicked",
        "green_at_sha": sha,
        "green_exit_code": 0,
        "green_output_digest": "sha256:green",
        "green_excerpt": "ok"
    })
}

#[tokio::test]
async fn lane_complete_validates_red_before_green_and_reaches_the_daemon_with_its_witness() {
    let (daemon, dir) = open_daemon("rbg");
    let owner = Actor::owner();
    let call = |args: Value| {
        let (daemon, owner) = (&daemon, &owner);
        async move { dispatch_mcp_tool(daemon, owner, McpTool::LaneComplete, Access::Full, &args).await }
    };
    let done = |rbg: Value| json!({ "action": "mark_done", "node_id": ids::NODE_MAP_VIEW, "red_before_green": rbg });
    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            "atlas-app",
            v1::PlanNode {
                id: "rbg-lane".into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                requires_pr: Some(false),
                owner: ids::AGENT_EVENTS.into(),
                ..Default::default()
            },
        )
        .await
        .expect("add lane");
    let stale = call(json!({
        "action": "mark_done",
        "node_id": "rbg-lane",
        "expected_revision": 0,
        "red_before_green": red_before_green()
    }))
    .await
    .expect("valid evidence reaches the daemon");
    assert_eq!(stale["phase"], "rejected", "{stale}");
    assert_eq!(stale["issue"]["code"], "ISSUE_CODE_REVISION_CONFLICT");
    let other_head = call(done(red_before_green()))
        .await
        .expect("a receipt, not a tool error");
    assert_eq!(
        other_head["issue"]["code"], "ISSUE_CODE_INVALID_ARGUMENT",
        "evidence for a head other than the linked PR head is refused: {other_head}"
    );
    let mut green_failed = red_before_green();
    green_failed["green_exit_code"] = json!(1);
    let mut red_passed = red_before_green();
    red_passed["red_exit_code"] = json!(0);
    let mut bad_sha = red_before_green();
    bad_sha["red_at_sha"] = json!("HEAD");
    let mut oversized = red_before_green();
    oversized["red_excerpt"] = json!("x".repeat(akort_proto::MAX_TEST_EXCERPT_BYTES + 1));
    let mut unknown = red_before_green();
    unknown["extra"] = json!(1);
    let mut missing = red_before_green();
    missing
        .as_object_mut()
        .expect("object")
        .remove("test_command");
    for bad in [
        green_failed,
        red_passed,
        bad_sha,
        oversized,
        unknown,
        missing,
        json!("x"),
    ] {
        let err = call(done(bad.clone())).await.expect_err("validator");
        assert_eq!(err.code(), "INVALID_ARGUMENT", "{bad}");
    }
    let land = call(json!({
        "action": "land_lane",
        "node_id": ids::NODE_MAP_VIEW,
        "head_sha": "a".repeat(40),
        "red_before_green": red_before_green()
    }))
    .await
    .expect_err("only mark_done carries evidence");
    assert_eq!(land.code(), "INVALID_ARGUMENT");
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn agent_spawn_tools_reject_model_provider_and_effort_arguments() {
    let (daemon, dir) = open_daemon("spawn-no-model");
    let lead = Actor::agent(
        "tok-lead",
        ids::AGENT_COORDINATOR,
        "lead",
        ids::MISSION_LIVE,
        1,
        0,
    );
    for tool in McpTool::ALL
        .into_iter()
        .filter(|t| t.spawn_action().is_some())
    {
        for key in ["model", "provider", "effort", "model_key", "effort_key"] {
            let err = dispatch_mcp_tool(
                &daemon,
                &lead,
                tool,
                Access::Full,
                &json!({ key: "x", "task": "t" }),
            )
            .await
            .expect_err("override key is refused");
            assert_eq!(err.code(), "INVALID_ARGUMENT", "{} {key}", tool.name());
            assert!(
                err.to_string().contains(key),
                "{} {key}: {err}",
                tool.name()
            );
        }
    }
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn finding_triage_fix_now_defaults_assignee_to_self_and_denies_foreign_assignee() {
    let (daemon, dir) = open_daemon("triage-default-assignee");
    let lead =
        super::super::test_support::live_agent(&daemon, ids::AGENT_LOCATION_STREAM, "lead").await;
    daemon
        .host(|tx| {
            tx.put(v1::Finding {
                r#ref: Some(tx.make_ref("findings", "finding-self-1", 1)),
                lane_id: ids::NODE_LOCATION_STREAM.into(),
                severity: Some(v1::Severity::P1 as i32),
                state: Some(v1::FindingState::Open as i32),
                summary: "missing retry cap".into(),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed finding");

    for bad_assignee in [ids::AGENT_CLIENT, "agent-does-not-exist", ""] {
        let denied = dispatch_mcp_tool(
            &daemon,
            &lead,
            McpTool::FindingManage,
            Access::Full,
            &json!({
                "action": "triage",
                "finding_id": "finding-self-1",
                "expected_revision": 1,
                "disposition": "fix_now",
                "assignee": bad_assignee,
            }),
        )
        .await
        .expect_err("explicit invalid/foreign assignee must be denied");
        assert_eq!(denied.code(), "PERMISSION_DENIED", "{bad_assignee:?}");
    }

    let triaged = dispatch_mcp_tool(
        &daemon,
        &lead,
        McpTool::FindingManage,
        Access::Full,
        &json!({
            "action": "triage",
            "finding_id": "finding-self-1",
            "expected_revision": 1,
            "disposition": "fix_now",
        }),
    )
    .await
    .expect("omitted assignee defaults to calling agent");
    assert_eq!(triaged["phase"], "completed", "{triaged}");
    let stored = daemon
        .read(|state| state.get::<v1::Finding>("finding-self-1").cloned())
        .expect("finding exists");
    assert_eq!(
        stored.reason.as_deref(),
        Some(format!("assigned:{}", ids::AGENT_LOCATION_STREAM).as_str())
    );
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn lane_verify_defaults_baseline_and_head_without_bypassing_validation_or_authz() {
    let (daemon, dir) = open_daemon("lane-verify-defaults");
    let lead =
        super::super::test_support::live_agent(&daemon, ids::AGENT_LOCATION_STREAM, "lead").await;
    crate::mcp::tools::test_support::install_live_pin(&daemon, ids::AGENT_CLIENT).await;
    let reviewer =
        super::super::test_support::live_agent(&daemon, ids::AGENT_CLIENT, "reviewer").await;
    let adopted_sha = "a".repeat(40);
    let sha_for_seed = adopted_sha.clone();
    daemon
        .host(move |tx| {
            tx.put(v1::PlanNode {
                id: "lane-verify-default".into(),
                revision: 1,
                kind: Some(v1::PlanNodeKind::Lane as i32),
                owner: ids::AGENT_LOCATION_STREAM.into(),
                requires_pr: Some(false),
                ..Default::default()
            });
            tx.internal().nodes.insert(
                "lane-verify-default".into(),
                crate::state::NodeMeta {
                    mission_id: ids::MISSION_LIVE.into(),
                    repo_id: "atlas-app".into(),
                    ..Default::default()
                },
            );
            tx.internal().node_design_adoption.insert(
                "lane-verify-default".into(),
                crate::state::NodeDesignAdoption {
                    adopted_at_sha: Some(sha_for_seed),
                    adopted_by: Some(ids::AGENT_LOCATION_STREAM.into()),
                    ..Default::default()
                },
            );
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed lane");

    let accepted = dispatch_mcp_tool(
        &daemon,
        &lead,
        McpTool::LaneVerify,
        Access::Full,
        &json!({ "action": "verify", "node_id": "lane-verify-default" }),
    )
    .await
    .expect("omitted baseline_ref/head_sha should default from adopted_at_sha");
    assert_eq!(accepted["phase"], "accepted", "{accepted}");
    let att = daemon
        .read(|state| {
            state
                .internal
                .nodes
                .get("lane-verify-default")
                .and_then(|meta| meta.attestation.clone())
        })
        .expect("attestation recorded");
    assert_eq!(att.baseline_id, adopted_sha);
    assert_eq!(att.head_sha, adopted_sha);

    let invalid = dispatch_mcp_tool(
        &daemon,
        &lead,
        McpTool::LaneVerify,
        Access::Full,
        &json!({
            "action": "verify",
            "node_id": "lane-verify-default",
            "baseline_ref": { "kind": "refs", "id": "not-a-sha" },
            "head_sha": "also-bad"
        }),
    )
    .await
    .expect("invalid explicit sha returns rejected receipt");
    assert_eq!(invalid["phase"], "rejected", "{invalid}");
    assert_eq!(invalid["issue"]["code"], "ISSUE_CODE_INVALID_ARGUMENT");

    for target_node in ["lane-verify-default", "lane-does-not-exist"] {
        let denied = dispatch_mcp_tool(
            &daemon,
            &reviewer,
            McpTool::LaneVerify,
            Access::Full,
            &json!({ "action": "verify", "node_id": target_node }),
        )
        .await
        .expect_err("reviewer must be denied with omitted args");
        assert_eq!(denied.code(), "PERMISSION_DENIED", "{target_node}");
    }
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
