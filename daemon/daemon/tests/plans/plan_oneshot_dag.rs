// SPDX-License-Identifier: AGPL-3.0-only
//! Wave 3A: Integration tests for atomic one-shot DAG submission (`plan_manage(action="commit_dag")`).

use std::sync::Arc;

use crate::common;
use akort_daemon_authz::authz::CanonicalRole;
use akort_daemon_authz::mcp_error::McpError;
use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::state::{AgentMeta, MissionMeta};
use akort_daemon_mcp::mcp::{
    McpTokenAuthority, MintTokenSpec, dispatch_builtin_tool, estimate_schema_tokens,
    list_tools_for_role,
};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_proto::v1;
use common::{TestDir, clock, open_plain, rid, shutdown};
use serde_json::{Value, json};

const ENV: &str = "local";
const MISSION: &str = "mission-oneshot";
const REPO: &str = "repo-alpha";

fn open_clean(dir: &TestDir, clk: Arc<ManualClock>) -> Arc<AkortDaemon> {
    open_plain(dir, ENV, clk)
}

async fn seed_mission(daemon: &AkortDaemon, mission_id: &str) {
    let mid = mission_id.to_owned();
    daemon
        .host(move |tx| {
            tx.internal().missions.insert(
                mid.clone(),
                MissionMeta {
                    owner_epoch: 1,
                    owner_environment_id: ENV.to_owned(),
                    plan_revision: 0,
                    ..Default::default()
                },
            );
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", &mid, 1)),
                project_id: "proj-oneshot".to_owned(),
                root_id: "root-oneshot".to_owned(),
                title: "Oneshot DAG Mission".to_owned(),
                owner_epoch: 1,
                archived: false,
                pause_phase: Some(v1::PausePhase::Live as i32),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed mission");
}

async fn setup_mission(name: &str) -> (TestDir, Arc<ManualClock>, Arc<AkortDaemon>) {
    let dir = TestDir::new(name);
    let clk = clock();
    let daemon = open_clean(&dir, clk.clone());
    seed_mission(&daemon, MISSION).await;
    (dir, clk, daemon)
}

async fn mint_worker(daemon: &AkortDaemon, agent_id: &str, role_key: &str) -> Actor {
    let aid = agent_id.to_owned();
    let role = role_key.to_owned();
    let mid = MISSION.to_owned();
    daemon
        .host(move |tx| {
            tx.internal().agents.insert(
                aid.clone(),
                AgentMeta {
                    mission_id: mid.clone(),
                    turn_id: format!("turn-{aid}-1"),
                    turn_settled: true,
                    ..Default::default()
                },
            );
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &aid, 1)),
                thread_id: format!("thread-{aid}"),
                title: format!("Worker {role}"),
                role_key: role,
                state: Some(v1::AgentState::Waiting as i32),
                execution_environment_id: ENV.to_owned(),
                ..Default::default()
            });
            tx.put(v1::Pin {
                r#ref: Some(tx.make_ref("pins", &aid, 1)),
                agent_id: aid,
                generation: 1,
                account_key: "acct-test".to_owned(),
                route: Some(v1::RouteTarget {
                    environment_id: ENV.to_owned(),
                    harness_key: "claude".to_owned(),
                    model_key: "claude-opus".to_owned(),
                    pool_key: "pool-test".to_owned(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed worker");
    let minted = McpTokenAuthority::new()
        .expect("token authority")
        .mint_agent_token(
            daemon,
            MintTokenSpec {
                agent_id: agent_id.into(),
                role_key: role_key.into(),
                mission_id: MISSION.into(),
                owner_epoch: 1,
                pin_generation: 1,
            },
        )
        .await
        .expect("mint worker token");
    Actor::agent(minted.token_id, agent_id, role_key, MISSION, 1, 1)
}

fn mission_counts(daemon: &AkortDaemon, mission_id: &str) -> (usize, usize, usize, usize, u64) {
    daemon.read(|s| {
        let rev = s
            .internal
            .missions
            .get(mission_id)
            .map_or(0, |m| m.plan_revision);
        (
            s.tables.plan_nodes.len(),
            s.tables.edges.len(),
            s.tables.file_locks.len(),
            s.tables.contracts.len(),
            rev,
        )
    })
}

fn assert_clean_snapshot(
    daemon: &AkortDaemon,
    mission_id: &str,
    expected_plan_rev: u64,
    stage: &str,
) {
    let (nodes, edges, locks, contracts, rev) = mission_counts(daemon, mission_id);
    assert_eq!(nodes, 0, "{stage}: expected 0 plan_nodes, found {nodes}");
    assert_eq!(edges, 0, "{stage}: expected 0 edges, found {edges}");
    assert_eq!(locks, 0, "{stage}: expected 0 file_locks, found {locks}");
    assert_eq!(
        contracts, 0,
        "{stage}: expected 0 contracts, found {contracts}"
    );
    assert_eq!(rev, expected_plan_rev, "{stage}: unexpected plan_revision");
    daemon.read(|s| {
        assert_eq!(
            s.internal.nodes.node_ids_for_mission(mission_id).count(),
            0,
            "{stage}: expected 0 indexed mission nodes"
        );
    });
}

fn assert_mission_clean(
    dir: &TestDir,
    clk: Arc<ManualClock>,
    daemon: Arc<AkortDaemon>,
    mission_id: &str,
    expected_plan_rev: u64,
) -> Arc<AkortDaemon> {
    assert_clean_snapshot(&daemon, mission_id, expected_plan_rev, "live");
    shutdown(daemon);
    let reopened = open_clean(dir, clk);
    assert_clean_snapshot(&reopened, mission_id, expected_plan_rev, "reopened");
    reopened
}

fn assert_diag_rejection(payload: &Value, expected_code: &str, require_metrics: bool) {
    assert_eq!(payload["phase"], "rejected", "{payload}");
    let diags = payload["diagnostics"]
        .as_array()
        .expect("diagnostics array");
    assert!(
        diags.iter().any(|d| d["code"] == expected_code),
        "expected diagnostic {expected_code} in {payload}"
    );
    let hint = payload["next_step"]["hint"]
        .as_str()
        .expect("next_step.hint");
    assert!(!hint.trim().is_empty(), "expected non-empty next_step.hint");
    if require_metrics {
        assert!(payload["metrics"].is_object(), "metrics missing: {payload}");
        assert_eq!(
            payload["metrics"]["antichain_definition"],
            "exact_dilworth_max_ready_antichain"
        );
    }
}

fn dag_args(
    expected_revision: u64,
    request_id: &str,
    dry_run: bool,
    nodes: Value,
    edges: Value,
    contracts: Value,
) -> Value {
    json!({
        "action": "commit_dag",
        "mission_id": MISSION,
        "repo_id": REPO,
        "expected_revision": expected_revision,
        "client_request_id": request_id,
        "dry_run": dry_run,
        "nodes": nodes,
        "edges": edges,
        "contracts": contracts,
    })
}

fn happy_dag_args(expected_revision: u64, request_id: &str, dry_run: bool) -> Value {
    dag_args(
        expected_revision,
        request_id,
        dry_run,
        json!([
            { "id": "seam", "title": "Alpha seam", "kind": "seam", "owned_files": ["crates/alpha/src/lib.rs"] },
            { "id": "lane_a", "title": "Lane A", "kind": "lane", "owned_files": ["crates/alpha/src/a.rs"] },
            { "id": "lane_b", "title": "Lane B", "kind": "lane", "owned_files": ["crates/beta/src/b.rs"] },
            { "id": "wire_up", "title": "Wire up", "kind": "lane", "owned_files": ["crates/alpha/src/wire.rs"] },
            { "id": "build", "title": "Build", "kind": "build" },
            { "id": "review", "title": "Review", "kind": "review" }
        ]),
        json!([
            { "prerequisite_id": "seam", "dependent_id": "lane_a", "required_output": "contract:alpha_seam@>=1" },
            { "prerequisite_id": "seam", "dependent_id": "lane_b", "required_output": "contract:alpha_seam@>=1" },
            { "prerequisite_id": "lane_a", "dependent_id": "wire_up", "required_output": "contract:lane_a_out@>=1" },
            { "prerequisite_id": "lane_b", "dependent_id": "wire_up", "required_output": "contract:lane_b_out@>=1" },
            { "prerequisite_id": "wire_up", "dependent_id": "build", "required_output": "" },
            { "prerequisite_id": "build", "dependent_id": "review", "required_output": "" }
        ]),
        json!([
            { "name": "alpha_seam", "publisher_node_id": "seam", "version": 1 },
            { "name": "lane_a_out", "publisher_node_id": "lane_a", "version": 1 },
            { "name": "lane_b_out", "publisher_node_id": "lane_b", "version": 1 }
        ]),
    )
}

async fn validate_via_mcp(daemon: &AkortDaemon) -> Value {
    let out = dispatch_builtin_tool(
        daemon,
        &Actor::owner(),
        "akort.plan_manage",
        json!({ "action": "validate", "mission_id": MISSION }),
    )
    .await
    .expect("validate");
    assert!(!out.is_error, "{:?}", out.payload);
    out.payload
}

#[tokio::test]
async fn happy_path_persists_validates_replays_and_detects_conflict() {
    let (dir, clk, daemon) = setup_mission("dag-happy").await;
    let owner = Actor::owner();
    let req_id = rid();
    let args = happy_dag_args(0, &req_id, false);

    let committed = dispatch_builtin_tool(&daemon, &owner, "akort.plan_manage", args.clone())
        .await
        .expect("commit_dag");
    assert!(!committed.is_error, "{:?}", committed.payload);
    assert_eq!(committed.payload["phase"], "accepted");
    assert_eq!(committed.payload["revision"], 1);
    assert_eq!(committed.payload["replayed"], false);
    assert!(
        committed.payload["metrics"]["max_ready_antichain"]
            .as_u64()
            .unwrap()
            >= 2
    );
    assert_eq!(committed.payload["ready_node_ids"], json!(["seam"]));
    assert_eq!(
        committed.payload["committed_node_ids"]
            .as_array()
            .unwrap()
            .len(),
        6
    );

    let validated = validate_via_mcp(&daemon).await;
    assert_eq!(validated["diagnostics"], json!([]));
    assert_eq!(validated["diagnostics_total"], 0);
    assert!(
        validated["metrics"]["max_ready_antichain"]
            .as_u64()
            .unwrap()
            >= 2
    );

    let replay_live = dispatch_builtin_tool(&daemon, &owner, "akort.plan_manage", args.clone())
        .await
        .expect("replay before reopen");
    assert!(!replay_live.is_error);
    assert_eq!(replay_live.payload["replayed"], true);
    assert_eq!(
        replay_live.payload["revision"],
        committed.payload["revision"]
    );
    assert_eq!(replay_live.payload["metrics"], committed.payload["metrics"]);
    assert_eq!(
        replay_live.payload["ready_node_ids"],
        committed.payload["ready_node_ids"]
    );

    shutdown(daemon);
    let reopened = open_clean(&dir, clk);
    assert_eq!(mission_counts(&reopened, MISSION), (6, 6, 4, 3, 1));

    let validated_reopen = validate_via_mcp(&reopened).await;
    assert_eq!(validated_reopen["diagnostics"], json!([]));
    assert_eq!(validated_reopen["diagnostics_total"], 0);
    assert!(
        validated_reopen["metrics"]["max_ready_antichain"]
            .as_u64()
            .unwrap()
            >= 2
    );

    let replay_reopen = dispatch_builtin_tool(&reopened, &owner, "akort.plan_manage", args)
        .await
        .expect("replay after reopen");
    assert!(!replay_reopen.is_error);
    assert_eq!(replay_reopen.payload["replayed"], true);
    assert_eq!(
        replay_reopen.payload["revision"],
        committed.payload["revision"]
    );
    assert_eq!(
        replay_reopen.payload["metrics"],
        committed.payload["metrics"]
    );
    assert_eq!(
        replay_reopen.payload["ready_node_ids"],
        committed.payload["ready_node_ids"]
    );
    assert_eq!(mission_counts(&reopened, MISSION), (6, 6, 4, 3, 1));

    let conflict = dispatch_builtin_tool(
        &reopened,
        &owner,
        "akort.plan_manage",
        dag_args(
            0,
            &req_id,
            false,
            json!([{ "id": "other", "title": "Other", "kind": "lane", "owned_files": ["crates/alpha/src/other.rs"] }]),
            json!([]),
            json!([]),
        ),
    )
    .await
    .expect_err("idempotency conflict");
    assert!(
        matches!(
            conflict,
            McpError::Rejected {
                code: v1::IssueCode::IdempotencyConflict,
                ..
            }
        ),
        "unexpected error: {conflict:?}"
    );
    assert_eq!(conflict.code(), "IDEMPOTENCY_CONFLICT");

    shutdown(reopened);
}

#[tokio::test]
async fn rejects_cycle_and_rolls_back_atomically() {
    let (dir, clk, daemon) = setup_mission("dag-cycle").await;
    let out = dispatch_builtin_tool(
        &daemon,
        &Actor::owner(),
        "akort.plan_manage",
        dag_args(
            0,
            &rid(),
            false,
            json!([
                { "id": "n1", "title": "N1", "kind": "lane", "owned_files": ["crates/alpha/src/n1.rs"] },
                { "id": "n2", "title": "N2", "kind": "lane", "owned_files": ["crates/alpha/src/n2.rs"] }
            ]),
            json!([
                { "prerequisite_id": "n1", "dependent_id": "n2", "required_output": "contract:c1@>=1" },
                { "prerequisite_id": "n2", "dependent_id": "n1", "required_output": "contract:c2@>=1" }
            ]),
            json!([
                { "name": "c1", "publisher_node_id": "n1", "version": 1 },
                { "name": "c2", "publisher_node_id": "n2", "version": 1 }
            ]),
        ),
    )
    .await
    .expect("cycle response");
    assert!(out.is_error);
    assert_diag_rejection(&out.payload, "cycle", true);
    let reopened = assert_mission_clean(&dir, clk, daemon, MISSION, 0);
    shutdown(reopened);
}

#[tokio::test]
async fn rejects_concurrent_file_overlap_exact_and_prefix_and_rolls_back() {
    let cases = [
        (
            "dag-overlap-exact",
            "crates/alpha/src/shared.rs",
            "crates/alpha/src/shared.rs",
        ),
        (
            "dag-overlap-prefix",
            "crates/alpha/src/sub/",
            "crates/alpha/src/sub/item.rs",
        ),
    ];
    for (name, path_a, path_b) in cases {
        let (dir, clk, daemon) = setup_mission(name).await;
        let out = dispatch_builtin_tool(
            &daemon,
            &Actor::owner(),
            "akort.plan_manage",
            dag_args(
                0,
                &rid(),
                false,
                json!([
                    { "id": "la", "title": "LA", "kind": "lane", "owned_files": [path_a] },
                    { "id": "lb", "title": "LB", "kind": "lane", "owned_files": [path_b] }
                ]),
                json!([]),
                json!([]),
            ),
        )
        .await
        .expect("overlap response");
        assert!(out.is_error);
        assert_diag_rejection(&out.payload, "concurrent_file_overlap", true);
        let reopened = assert_mission_clean(&dir, clk, daemon, MISSION, 0);
        shutdown(reopened);
    }
}

#[tokio::test]
async fn allows_shared_file_with_directed_happens_before_path() {
    let (_dir, _clk, daemon) = setup_mission("dag-ordered-overlap").await;
    let out = dispatch_builtin_tool(
        &daemon,
        &Actor::owner(),
        "akort.plan_manage",
        dag_args(
            0,
            &rid(),
            false,
            json!([
                { "id": "la", "title": "LA", "kind": "lane", "owned_files": ["crates/alpha/src/shared.rs"] },
                { "id": "lb", "title": "LB", "kind": "lane", "owned_files": ["crates/alpha/src/shared.rs"] }
            ]),
            json!([
                { "prerequisite_id": "la", "dependent_id": "lb", "required_output": "contract:la_out@>=1" }
            ]),
            json!([{ "name": "la_out", "publisher_node_id": "la", "version": 1 }]),
        ),
    )
    .await
    .expect("ordered overlap");
    assert!(!out.is_error, "{:?}", out.payload);
    assert_eq!(out.payload["phase"], "accepted");
    assert_eq!(out.payload["ready_node_ids"], json!(["la"]));
    assert_eq!(mission_counts(&daemon, MISSION), (2, 1, 1, 1, 1));
    shutdown(daemon);
}

#[tokio::test]
async fn rejects_shape_violations_and_rolls_back_atomically() {
    let nine_files: Vec<String> = (1..=9)
        .map(|i| format!("crates/alpha/src/f{i}.rs"))
        .collect();
    let cases = [
        (
            "dag-too-many-files",
            "lane_too_many_files",
            json!([{ "id": "l1", "title": "L1", "kind": "lane", "owned_files": nine_files }]),
            json!([]),
            json!([]),
        ),
        (
            "dag-too-many-modules",
            "lane_too_many_modules",
            json!([{
                "id": "l1",
                "title": "L1",
                "kind": "lane",
                "owned_files": ["crates/alpha/src/a.rs", "crates/beta/src/b.rs", "crates/gamma/src/c.rs"]
            }]),
            json!([]),
            json!([]),
        ),
        (
            "dag-broad-dir",
            "broad_directory_grant",
            json!([{ "id": "l1", "title": "L1", "kind": "lane", "owned_files": ["crates/alpha/"] }]),
            json!([]),
            json!([]),
        ),
        (
            "dag-hub-outside-seam",
            "hub_file_outside_seam",
            json!([{ "id": "l1", "title": "L1", "kind": "lane", "owned_files": ["crates/alpha/src/lib.rs"] }]),
            json!([]),
            json!([]),
        ),
        (
            "dag-edge-no-contract",
            "edge_without_contract",
            json!([
                { "id": "l1", "title": "L1", "kind": "lane", "owned_files": ["crates/alpha/src/a.rs"] },
                { "id": "l2", "title": "L2", "kind": "lane", "owned_files": ["crates/beta/src/b.rs"] }
            ]),
            json!([{ "prerequisite_id": "l1", "dependent_id": "l2", "required_output": "" }]),
            json!([]),
        ),
    ];

    for (name, expected_code, nodes, edges, contracts) in cases {
        let (dir, clk, daemon) = setup_mission(name).await;
        let out = dispatch_builtin_tool(
            &daemon,
            &Actor::owner(),
            "akort.plan_manage",
            dag_args(0, &rid(), false, nodes, edges, contracts),
        )
        .await
        .expect(name);
        assert!(
            out.is_error,
            "{name}: expected error, got {:?}",
            out.payload
        );
        assert_diag_rejection(&out.payload, expected_code, true);
        let reopened = assert_mission_clean(&dir, clk, daemon, MISSION, 0);
        shutdown(reopened);
    }
}

#[tokio::test]
async fn rejects_stale_expected_revision_without_partial_writes() {
    let (dir, clk, daemon) = setup_mission("dag-cas").await;
    let owner = Actor::owner();

    let stale_zero = dispatch_builtin_tool(
        &daemon,
        &owner,
        "akort.plan_manage",
        happy_dag_args(5, &rid(), false),
    )
    .await
    .expect("stale rev 5 on 0");
    assert!(stale_zero.is_error);
    assert_eq!(
        stale_zero.payload["issue"]["code"],
        "ISSUE_CODE_REVISION_CONFLICT"
    );
    assert_eq!(stale_zero.payload["issue"]["current_revision"], 0);
    assert!(
        !stale_zero.payload["next_step"]["hint"]
            .as_str()
            .unwrap()
            .is_empty()
    );
    let daemon = assert_mission_clean(&dir, clk.clone(), daemon, MISSION, 0);

    let committed = dispatch_builtin_tool(
        &daemon,
        &owner,
        "akort.plan_manage",
        happy_dag_args(0, &rid(), false),
    )
    .await
    .expect("commit rev 1");
    assert!(!committed.is_error);
    assert_eq!(committed.payload["revision"], 1);

    let stale_one = dispatch_builtin_tool(
        &daemon,
        &owner,
        "akort.plan_manage",
        dag_args(
            0,
            &rid(),
            false,
            json!([{ "id": "extra", "title": "Extra", "kind": "lane", "owned_files": ["crates/gamma/src/x.rs"] }]),
            json!([]),
            json!([]),
        ),
    )
    .await
    .expect("stale rev 0 on 1");
    assert!(stale_one.is_error);
    assert_eq!(
        stale_one.payload["issue"]["code"],
        "ISSUE_CODE_REVISION_CONFLICT"
    );
    assert_eq!(stale_one.payload["issue"]["current_revision"], 1);
    assert!(
        !stale_one.payload["next_step"]["hint"]
            .as_str()
            .unwrap()
            .is_empty()
    );
    assert_eq!(mission_counts(&daemon, MISSION), (6, 6, 4, 3, 1));

    shutdown(daemon);
    let reopened = open_clean(&dir, clk);
    assert_eq!(mission_counts(&reopened, MISSION), (6, 6, 4, 3, 1));
    assert!(reopened.read(|s| s.get::<v1::PlanNode>("extra").is_none()));
    shutdown(reopened);
}

#[tokio::test]
async fn dry_run_valid_and_invalid_leave_zero_state_and_no_receipt() {
    let (dir, clk, daemon) = setup_mission("dag-dry-run").await;
    let owner = Actor::owner();
    let shared_req = rid();

    let valid_dry = dispatch_builtin_tool(
        &daemon,
        &owner,
        "akort.plan_manage",
        happy_dag_args(0, &shared_req, true),
    )
    .await
    .expect("valid dry_run");
    assert!(!valid_dry.is_error, "{:?}", valid_dry.payload);
    assert_eq!(valid_dry.payload["dry_run"], true);
    assert_eq!(valid_dry.payload["phase"], "accepted");
    assert_eq!(valid_dry.payload["revision"], 0);
    let daemon = assert_mission_clean(&dir, clk.clone(), daemon, MISSION, 0);

    let invalid_dry = dispatch_builtin_tool(
        &daemon,
        &owner,
        "akort.plan_manage",
        dag_args(
            0,
            &rid(),
            true,
            json!([
                { "id": "c1", "title": "C1", "kind": "lane", "owned_files": ["crates/alpha/src/c1.rs"] },
                { "id": "c2", "title": "C2", "kind": "lane", "owned_files": ["crates/alpha/src/c2.rs"] }
            ]),
            json!([
                { "prerequisite_id": "c1", "dependent_id": "c2", "required_output": "contract:a@>=1" },
                { "prerequisite_id": "c2", "dependent_id": "c1", "required_output": "contract:b@>=1" }
            ]),
            json!([
                { "name": "a", "publisher_node_id": "c1", "version": 1 },
                { "name": "b", "publisher_node_id": "c2", "version": 1 }
            ]),
        ),
    )
    .await
    .expect("invalid dry_run");
    assert!(invalid_dry.is_error);
    assert_eq!(invalid_dry.payload["dry_run"], true);
    assert_diag_rejection(&invalid_dry.payload, "cycle", true);
    let daemon = assert_mission_clean(&dir, clk, daemon, MISSION, 0);

    let real = dispatch_builtin_tool(
        &daemon,
        &owner,
        "akort.plan_manage",
        happy_dag_args(0, &shared_req, false),
    )
    .await
    .expect("real commit after dry_run");
    assert!(!real.is_error, "{:?}", real.payload);
    assert_eq!(real.payload["dry_run"], false);
    assert_eq!(real.payload["replayed"], false);
    assert_eq!(real.payload["revision"], 1);
    assert_eq!(mission_counts(&daemon, MISSION), (6, 6, 4, 3, 1));
    shutdown(daemon);
}

#[tokio::test]
async fn unauthorized_worker_roles_denied_without_partial_writes() {
    let (dir, clk, daemon) = setup_mission("dag-authz").await;
    for (agent_id, role_key) in [
        ("worker-impl", "implementer"),
        ("worker-res", "researcher"),
        ("worker-test", "tester"),
    ] {
        let actor = mint_worker(&daemon, agent_id, role_key).await;
        let err = dispatch_builtin_tool(
            &daemon,
            &actor,
            "akort.plan_manage",
            happy_dag_args(0, &rid(), false),
        )
        .await
        .expect_err(&format!("{role_key} should be denied"));
        assert!(
            matches!(err, McpError::PermissionDenied(_)),
            "{role_key}: expected PermissionDenied, got {err:?}"
        );
    }
    let reopened = assert_mission_clean(&dir, clk, daemon, MISSION, 0);
    shutdown(reopened);
}

#[test]
fn all_eleven_roles_respect_schema_token_budget_and_commit_dag_projection() {
    assert_eq!(CanonicalRole::ALL.len(), 11);
    for role in CanonicalRole::ALL {
        let tools = list_tools_for_role(role);
        let tokens = estimate_schema_tokens(&tools);
        let is_coordinator = matches!(
            role,
            CanonicalRole::Root | CanonicalRole::SubCoordinator | CanonicalRole::Lead
        );
        let cap = if is_coordinator { 2_750 } else { 1_500 };
        assert!(
            tokens <= cap,
            "{:?} schema tokens {tokens} exceeds cap {cap}",
            role
        );
        let has_commit_dag = tools
            .iter()
            .find(|t| t.name == "akort.plan_manage")
            .and_then(|t| t.input_schema["properties"]["action"]["enum"].as_array())
            .is_some_and(|actions| actions.iter().any(|v| v == "commit_dag"));
        assert_eq!(
            has_commit_dag, is_coordinator,
            "{:?} commit_dag enum projection mismatch (expected {is_coordinator})",
            role
        );
        if is_coordinator {
            let props = &tools
                .iter()
                .find(|t| t.name == "akort.plan_manage")
                .expect("plan_manage")
                .input_schema["properties"];
            let nodes = &props["nodes"];
            assert_eq!(nodes["type"], "array");
            assert_eq!(nodes["items"]["required"], json!(["id", "title", "kind"]));
            assert_eq!(
                nodes["items"]["properties"]["kind"]["enum"],
                json!(["seam", "lane", "build", "review"])
            );
            assert_eq!(
                nodes["items"]["properties"]["owned_files"],
                json!({ "type": "array", "items": { "type": "string" } })
            );
            assert_eq!(nodes["items"]["properties"]["summary"]["type"], "string");
            let edges = &props["edges"];
            assert_eq!(edges["type"], "array");
            assert_eq!(
                edges["items"]["required"],
                json!(["prerequisite_id", "dependent_id"])
            );
            assert_eq!(
                edges["items"]["properties"]["required_output"]["type"],
                "string"
            );
            let contracts = &props["contracts"];
            assert_eq!(contracts["type"], "array");
            assert_eq!(
                contracts["items"]["required"],
                json!(["name", "publisher_node_id"])
            );
            assert_eq!(contracts["items"]["properties"]["name"]["type"], "string");
            assert_eq!(
                contracts["items"]["properties"]["version"]["type"],
                "integer"
            );
        }
    }
}

#[tokio::test]
async fn accepts_hub_file_on_thin_serialized_fanin_wireup_lane_only() {
    let (_dir, _clk, daemon) = setup_mission("dag-wireup-hub-ok").await;
    let out = dispatch_builtin_tool(
        &daemon,
        &Actor::owner(),
        "akort.plan_manage",
        dag_args(
            0,
            &rid(),
            false,
            json!([
                { "id": "seam", "title": "Seam", "kind": "seam", "owned_files": ["crates/alpha/src/lib.rs"] },
                { "id": "lane_a", "title": "Lane A", "kind": "lane", "owned_files": ["crates/alpha/src/a.rs"] },
                { "id": "lane_b", "title": "Lane B", "kind": "lane", "owned_files": ["crates/beta/src/b.rs"] },
                { "id": "wire_up", "title": "Wire up", "kind": "lane", "owned_files": ["crates/alpha/src/daemon.rs"] },
                { "id": "build", "title": "Build", "kind": "build" },
                { "id": "review", "title": "Review", "kind": "review" }
            ]),
            json!([
                { "prerequisite_id": "seam", "dependent_id": "lane_a", "required_output": "contract:alpha_seam@>=1" },
                { "prerequisite_id": "seam", "dependent_id": "lane_b", "required_output": "contract:alpha_seam@>=1" },
                { "prerequisite_id": "lane_a", "dependent_id": "wire_up", "required_output": "contract:lane_a_out@>=1" },
                { "prerequisite_id": "lane_b", "dependent_id": "wire_up", "required_output": "contract:lane_b_out@>=1" },
                { "prerequisite_id": "wire_up", "dependent_id": "build", "required_output": "" },
                { "prerequisite_id": "build", "dependent_id": "review", "required_output": "" }
            ]),
            json!([
                { "name": "alpha_seam", "publisher_node_id": "seam", "version": 1 },
                { "name": "lane_a_out", "publisher_node_id": "lane_a", "version": 1 },
                { "name": "lane_b_out", "publisher_node_id": "lane_b", "version": 1 }
            ]),
        ),
    )
    .await
    .expect("wireup commit");
    assert!(!out.is_error, "{:?}", out.payload);
    assert_eq!(out.payload["phase"], "accepted");
    let validated = validate_via_mcp(&daemon).await;
    assert_eq!(validated["diagnostics"], json!([]));
    assert_eq!(validated["diagnostics_total"], 0);
    shutdown(daemon);

    let cases = [
        (
            "dag-wireup-hub-parallel-lane",
            json!([
                { "id": "seam", "title": "Seam", "kind": "seam", "owned_files": ["crates/alpha/src/lib.rs"] },
                { "id": "lane_a", "title": "Lane A", "kind": "lane", "owned_files": ["crates/alpha/src/daemon.rs"] },
                { "id": "lane_b", "title": "Lane B", "kind": "lane", "owned_files": ["crates/beta/src/b.rs"] },
                { "id": "wire_up", "title": "Wire up", "kind": "lane", "owned_files": ["crates/alpha/src/wire.rs"] }
            ]),
            json!([
                { "prerequisite_id": "seam", "dependent_id": "lane_a", "required_output": "contract:alpha_seam@>=1" },
                { "prerequisite_id": "seam", "dependent_id": "lane_b", "required_output": "contract:alpha_seam@>=1" },
                { "prerequisite_id": "lane_a", "dependent_id": "wire_up", "required_output": "contract:lane_a_out@>=1" },
                { "prerequisite_id": "lane_b", "dependent_id": "wire_up", "required_output": "contract:lane_b_out@>=1" }
            ]),
            json!([
                { "name": "alpha_seam", "publisher_node_id": "seam", "version": 1 },
                { "name": "lane_a_out", "publisher_node_id": "lane_a", "version": 1 },
                { "name": "lane_b_out", "publisher_node_id": "lane_b", "version": 1 }
            ]),
        ),
        (
            "dag-wireup-hub-fat",
            json!([
                { "id": "seam", "title": "Seam", "kind": "seam", "owned_files": ["crates/alpha/src/lib.rs"] },
                { "id": "lane_a", "title": "Lane A", "kind": "lane", "owned_files": ["crates/alpha/src/a.rs"] },
                { "id": "lane_b", "title": "Lane B", "kind": "lane", "owned_files": ["crates/beta/src/b.rs"] },
                {
                    "id": "wire_up",
                    "title": "Wire up",
                    "kind": "lane",
                    "owned_files": [
                        "crates/alpha/src/daemon.rs",
                        "crates/alpha/src/w1.rs",
                        "crates/alpha/src/w2.rs",
                        "crates/alpha/src/w3.rs",
                        "crates/alpha/src/w4.rs"
                    ]
                }
            ]),
            json!([
                { "prerequisite_id": "seam", "dependent_id": "lane_a", "required_output": "contract:alpha_seam@>=1" },
                { "prerequisite_id": "seam", "dependent_id": "lane_b", "required_output": "contract:alpha_seam@>=1" },
                { "prerequisite_id": "lane_a", "dependent_id": "wire_up", "required_output": "contract:lane_a_out@>=1" },
                { "prerequisite_id": "lane_b", "dependent_id": "wire_up", "required_output": "contract:lane_b_out@>=1" }
            ]),
            json!([
                { "name": "alpha_seam", "publisher_node_id": "seam", "version": 1 },
                { "name": "lane_a_out", "publisher_node_id": "lane_a", "version": 1 },
                { "name": "lane_b_out", "publisher_node_id": "lane_b", "version": 1 }
            ]),
        ),
        (
            "dag-wireup-hub-single-feeder",
            json!([
                { "id": "seam", "title": "Seam", "kind": "seam", "owned_files": ["crates/alpha/src/lib.rs"] },
                { "id": "lane_a", "title": "Lane A", "kind": "lane", "owned_files": ["crates/alpha/src/a.rs"] },
                { "id": "wire_up", "title": "Wire up", "kind": "lane", "owned_files": ["crates/alpha/src/daemon.rs"] }
            ]),
            json!([
                { "prerequisite_id": "seam", "dependent_id": "lane_a", "required_output": "contract:alpha_seam@>=1" },
                { "prerequisite_id": "lane_a", "dependent_id": "wire_up", "required_output": "contract:lane_a_out@>=1" }
            ]),
            json!([
                { "name": "alpha_seam", "publisher_node_id": "seam", "version": 1 },
                { "name": "lane_a_out", "publisher_node_id": "lane_a", "version": 1 }
            ]),
        ),
        (
            "dag-wireup-hub-concurrent-peer",
            json!([
                { "id": "seam", "title": "Seam", "kind": "seam", "owned_files": ["crates/alpha/src/lib.rs"] },
                { "id": "lane_a", "title": "Lane A", "kind": "lane", "owned_files": ["crates/alpha/src/a.rs"] },
                { "id": "lane_b", "title": "Lane B", "kind": "lane", "owned_files": ["crates/beta/src/b.rs"] },
                { "id": "lane_c", "title": "Lane C", "kind": "lane", "owned_files": ["crates/gamma/src/c.rs"] },
                { "id": "wire_up", "title": "Wire up", "kind": "lane", "owned_files": ["crates/alpha/src/daemon.rs"] }
            ]),
            json!([
                { "prerequisite_id": "seam", "dependent_id": "lane_a", "required_output": "contract:alpha_seam@>=1" },
                { "prerequisite_id": "seam", "dependent_id": "lane_b", "required_output": "contract:alpha_seam@>=1" },
                { "prerequisite_id": "seam", "dependent_id": "lane_c", "required_output": "contract:alpha_seam@>=1" },
                { "prerequisite_id": "lane_a", "dependent_id": "wire_up", "required_output": "contract:lane_a_out@>=1" },
                { "prerequisite_id": "lane_b", "dependent_id": "wire_up", "required_output": "contract:lane_b_out@>=1" }
            ]),
            json!([
                { "name": "alpha_seam", "publisher_node_id": "seam", "version": 1 },
                { "name": "lane_a_out", "publisher_node_id": "lane_a", "version": 1 },
                { "name": "lane_b_out", "publisher_node_id": "lane_b", "version": 1 }
            ]),
        ),
    ];

    for (name, nodes, edges, contracts) in cases {
        let (dir, clk, daemon) = setup_mission(name).await;
        let out = dispatch_builtin_tool(
            &daemon,
            &Actor::owner(),
            "akort.plan_manage",
            dag_args(0, &rid(), false, nodes, edges, contracts),
        )
        .await
        .expect(name);
        assert!(
            out.is_error,
            "{name}: expected rejection, got {:?}",
            out.payload
        );
        assert_diag_rejection(&out.payload, "hub_file_outside_seam", true);
        let reopened = assert_mission_clean(&dir, clk, daemon, MISSION, 0);
        shutdown(reopened);
    }
}
