use crate::common;
use akort_daemon_authz::authz::{CanonicalRole, Viewer};
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::state::{DaemonState, NodeMeta};
use akort_daemon_mcp::mcp::{SPILL_THRESHOLD_BYTES, dispatch_builtin_tool};
use akort_daemon_plan_engine::plan_engine::shape::{
    HUB_FILE_NAMES, MAX_VALIDATE_CONTRACT_BYTES, MAX_VALIDATE_INCIDENT_EDGE_VISITS,
    MAX_VALIDATE_NODE_ID_BYTES, MAX_VALIDATE_NODES, MAX_VALIDATE_OWNERSHIP_BYTES,
    MAX_VALIDATE_OWNERSHIP_ENTRIES, MAX_VALIDATE_PATH_BYTES, MAX_VALIDATE_RESPONSE_BYTES,
    ValidateStats, validate_plan, validate_plan_visible_instrumented,
};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1::{self, IssueCode, PlanNodeKind};
use common::*;
use serde_json::{Value, json};

const MISSION: &str = "mission-shape";

async fn seed_graph(
    daemon: &AkortDaemon,
    mission: &str,
    nodes: Vec<(&str, PlanNodeKind)>,
    edges: Vec<(&str, &str, &str)>,
    locks: Vec<(&str, &str)>,
    contracts: Vec<(&str, &str, u64)>,
) {
    let mission = mission.to_owned();
    let nodes: Vec<(String, PlanNodeKind)> = nodes
        .into_iter()
        .map(|(id, kind)| (id.to_owned(), kind))
        .collect();
    let edges: Vec<(String, String, String)> = edges
        .into_iter()
        .map(|(from, to, out)| (from.to_owned(), to.to_owned(), out.to_owned()))
        .collect();
    let locks: Vec<(String, String)> = locks
        .into_iter()
        .map(|(lane, path)| (lane.to_owned(), path.to_owned()))
        .collect();
    let contracts: Vec<(String, String, u64)> = contracts
        .into_iter()
        .map(|(name, publisher, version)| (name.to_owned(), publisher.to_owned(), version))
        .collect();
    daemon
        .host(move |tx| {
            for (id, kind) in &nodes {
                tx.put(v1::PlanNode {
                    id: id.clone(),
                    revision: 1,
                    kind: Some(*kind as i32),
                    requires_pr: Some(false),
                    ..Default::default()
                });
                tx.internal().nodes.insert(
                    id.clone(),
                    NodeMeta {
                        mission_id: mission.clone(),
                        repo_id: "atlas-app".into(),
                        ..Default::default()
                    },
                );
            }
            for (index, (from, to, output)) in edges.iter().enumerate() {
                let key = format!("edge-{index}");
                tx.put(v1::Edge {
                    r#ref: Some(tx.make_ref("edges", &key, 1)),
                    prerequisite_id: from.clone(),
                    dependent_id: to.clone(),
                    required_output: output.clone(),
                });
            }
            for (index, (lane, path)) in locks.iter().enumerate() {
                let key = format!("lock-{index}");
                tx.put(v1::FileLock {
                    r#ref: Some(tx.make_ref("file_locks", &key, 1)),
                    repo_id: "atlas-app".into(),
                    canonical_path: path.clone(),
                    holder_lane_id: lane.clone(),
                    ownership_version: 1,
                    ..Default::default()
                });
            }
            for (name, publisher, version) in &contracts {
                let id = format!("{mission}:{name}");
                tx.put(v1::Contract {
                    r#ref: Some(tx.make_ref("contracts", &id, *version)),
                    name: name.clone(),
                    publisher_node_id: publisher.clone(),
                    version: *version,
                    mission_id: mission.clone(),
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed graph");
}

fn synth_node(state: &mut DaemonState, mission: &str, id: &str, kind: PlanNodeKind) {
    state.tables.plan_nodes.insert(
        id.to_owned(),
        v1::PlanNode {
            id: id.to_owned(),
            revision: 1,
            kind: Some(kind as i32),
            requires_pr: Some(false),
            ..Default::default()
        },
    );
    state.internal.nodes.insert(
        id.to_owned(),
        NodeMeta {
            mission_id: mission.to_owned(),
            repo_id: "atlas-app".into(),
            ..Default::default()
        },
    );
}

fn synth_lock(state: &mut DaemonState, lane: &str, path: &str) {
    let key = format!("lock-{}", state.tables.file_locks.len());
    state.tables.file_locks.insert(
        key.clone(),
        v1::FileLock {
            r#ref: Some(v1::Ref {
                kind: "file_locks".into(),
                id: key,
                revision: 1,
                environment_id: String::new(),
            }),
            repo_id: "atlas-app".into(),
            canonical_path: path.to_owned(),
            holder_lane_id: lane.to_owned(),
            ownership_version: 1,
            ..Default::default()
        },
    );
}

async fn mcp_validate(
    daemon: &AkortDaemon,
    mission: &str,
) -> Result<Value, akort_daemon_authz::mcp_error::McpError> {
    let result = dispatch_builtin_tool(
        daemon,
        &Actor::owner(),
        "akort.plan_manage",
        json!({ "action": "validate", "mission_id": mission }),
    )
    .await?;
    assert!(!result.is_error, "{:?}", result.payload);
    Ok(result.payload)
}

async fn validate_both(daemon: &AkortDaemon, mission: &str) -> Value {
    let direct = daemon
        .read(|state| validate_plan(state, mission))
        .expect("direct validate");
    let via_mcp = mcp_validate(daemon, mission).await.expect("mcp validate");
    assert_eq!(via_mcp, direct, "MCP and direct validate payloads agree");
    direct
}

fn codes(payload: &Value) -> Vec<&str> {
    payload["diagnostics"]
        .as_array()
        .expect("diagnostics array")
        .iter()
        .map(|item| item["code"].as_str().expect("code"))
        .collect()
}

fn metric<'a>(payload: &'a Value, key: &str) -> &'a Value {
    payload["metrics"]
        .get(key)
        .unwrap_or_else(|| panic!("metric {key}"))
}

#[tokio::test]
async fn clean_seam_fanout_review_build_dag_passes_with_exact_metrics() {
    let dir = TestDir::new("plan-shape-clean");
    let daemon = open_plain(&dir, ids::ENV_LOCAL, clock());
    seed_graph(
        &daemon,
        MISSION,
        vec![
            ("s", PlanNodeKind::Seam),
            ("l1", PlanNodeKind::Lane),
            ("l2", PlanNodeKind::Lane),
            ("r", PlanNodeKind::Review),
            ("b", PlanNodeKind::Build),
        ],
        vec![
            ("s", "l1", "contract:Api@>=1"),
            ("s", "l2", "contract:Api@>=1"),
            ("l1", "r", "ignored-by-review"),
            ("l2", "b", ""),
        ],
        vec![("l1", "src/a.rs"), ("l2", "src/b.rs")],
        vec![("Api", "s", 1)],
    )
    .await;

    let payload = validate_both(&daemon, MISSION).await;
    assert_eq!(payload["mission_id"], MISSION);
    assert_eq!(payload["advisory"], true);
    assert_eq!(metric(&payload, "node_count"), 5);
    assert_eq!(metric(&payload, "edge_count"), 4);
    assert_eq!(metric(&payload, "critical_path"), 3);
    assert_eq!(metric(&payload, "widest_level"), 2);
    assert_eq!(metric(&payload, "max_ready_antichain"), 2);
    assert_eq!(
        metric(&payload, "antichain_definition"),
        "exact_dilworth_max_ready_antichain"
    );
    assert_eq!(metric(&payload, "ownership_entries"), 2);
    assert_eq!(metric(&payload, "ownership_bytes"), 16);
    assert!(codes(&payload).is_empty(), "{payload}");
    assert_eq!(payload["diagnostics_total"], 0);
    assert_eq!(payload["diagnostics_truncated"], false);
    daemon.shutdown();
}

#[tokio::test]
async fn pinned_antichain_metric_handles_empty_serial_and_asymmetric_fork() {
    // Empty DAG.
    let empty = DaemonState::default();
    let payload = validate_plan(&empty, "empty").expect("empty dag");
    for key in [
        "node_count",
        "edge_count",
        "critical_path",
        "widest_level",
        "max_ready_antichain",
        "ownership_entries",
        "ownership_bytes",
    ] {
        assert_eq!(metric(&payload, key), 0, "{key}");
    }
    let dir = TestDir::new("plan-shape-antichain");
    let daemon = open_plain(&dir, ids::ENV_LOCAL, clock());
    let empty_mcp = mcp_validate(&daemon, "missing-mission")
        .await
        .expect("empty mcp");
    assert_eq!(metric(&empty_mcp, "node_count"), 0);
    assert_eq!(metric(&empty_mcp, "max_ready_antichain"), 0);

    // Serial chain of four.
    seed_graph(
        &daemon,
        "serial",
        vec![
            ("a", PlanNodeKind::Build),
            ("b", PlanNodeKind::Build),
            ("c", PlanNodeKind::Build),
            ("d", PlanNodeKind::Build),
        ],
        vec![("a", "b", ""), ("b", "c", ""), ("c", "d", "")],
        vec![],
        vec![],
    )
    .await;
    let serial = validate_both(&daemon, "serial").await;
    assert_eq!(metric(&serial, "critical_path"), 4);
    assert_eq!(metric(&serial, "widest_level"), 1);
    assert_eq!(metric(&serial, "max_ready_antichain"), 1);
    assert!(codes(&serial).is_empty(), "{serial}");

    // Asymmetric fork: root sink R1 stays ready while S fans out to A1..A3.
    seed_graph(
        &daemon,
        "fork",
        vec![
            ("r1", PlanNodeKind::Seam),
            ("s", PlanNodeKind::Lane),
            ("a1", PlanNodeKind::Build),
            ("a2", PlanNodeKind::Build),
            ("a3", PlanNodeKind::Build),
        ],
        vec![("s", "a1", ""), ("s", "a2", ""), ("s", "a3", "")],
        vec![],
        vec![],
    )
    .await;
    let fork = validate_both(&daemon, "fork").await;
    assert_eq!(metric(&fork, "node_count"), 5);
    assert_eq!(metric(&fork, "critical_path"), 2);
    assert_eq!(metric(&fork, "widest_level"), 3);
    assert_eq!(metric(&fork, "max_ready_antichain"), 4);
    assert!(
        metric(&fork, "max_ready_antichain").as_u64().unwrap()
            >= metric(&fork, "widest_level").as_u64().unwrap()
    );

    // F461: A -> B -> {C, D, E} and {X, E} -> Z.
    // Level-ordered non-sink popping executes X at level 1 and yields only 3, whereas holding X
    // until A and B finish yields the true maximum ready antichain {X, C, D, E} of size 4.
    seed_graph(
        &daemon,
        "dilworth",
        vec![
            ("A", PlanNodeKind::Build),
            ("B", PlanNodeKind::Build),
            ("C", PlanNodeKind::Build),
            ("D", PlanNodeKind::Build),
            ("E", PlanNodeKind::Build),
            ("X", PlanNodeKind::Build),
            ("Z", PlanNodeKind::Build),
        ],
        vec![
            ("A", "B", ""),
            ("B", "C", ""),
            ("B", "D", ""),
            ("B", "E", ""),
            ("X", "Z", ""),
            ("E", "Z", ""),
        ],
        vec![],
        vec![],
    )
    .await;
    let dilworth = validate_both(&daemon, "dilworth").await;
    assert_eq!(metric(&dilworth, "node_count"), 7);
    assert_eq!(metric(&dilworth, "critical_path"), 4);
    assert_eq!(metric(&dilworth, "widest_level"), 3);
    assert_eq!(metric(&dilworth, "max_ready_antichain"), 4);
    assert_eq!(
        metric(&dilworth, "antichain_definition"),
        "exact_dilworth_max_ready_antichain"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn anti_monolith_lane_file_and_module_thresholds() {
    let dir = TestDir::new("plan-shape-lane");
    let daemon = open_plain(&dir, ids::ENV_LOCAL, clock());
    let ok_paths: Vec<String> = (1..=8).map(|i| format!("src/file{i}.rs")).collect();
    let bad_paths: Vec<String> = (1..=9).map(|i| format!("src/file{i}.rs")).collect();
    let mut locks: Vec<(&str, &str)> = ok_paths
        .iter()
        .map(|path| ("ok8", path.as_str()))
        .chain(bad_paths.iter().map(|path| ("bad9", path.as_str())))
        .collect();
    seed_graph(
        &daemon,
        "files",
        vec![("ok8", PlanNodeKind::Lane), ("bad9", PlanNodeKind::Lane)],
        vec![],
        std::mem::take(&mut locks),
        vec![],
    )
    .await;
    let payload = validate_both(&daemon, "files").await;
    let diagnostics = payload["diagnostics"].as_array().expect("diagnostics");
    let lane_too_many: Vec<_> = diagnostics
        .iter()
        .filter(|d| d["code"] == "lane_too_many_files")
        .collect();
    assert_eq!(lane_too_many.len(), 1, "{payload}");
    assert_eq!(lane_too_many[0]["node_id"], "bad9");
    assert_eq!(lane_too_many[0]["severity"], "warning");

    seed_graph(
        &daemon,
        "modules",
        vec![
            ("ok2", PlanNodeKind::Lane),
            ("bad3", PlanNodeKind::Lane),
            ("bad_src", PlanNodeKind::Lane),
        ],
        vec![],
        vec![
            ("ok2", "crates/a/src/x.rs"),
            ("ok2", "crates/b/src/y.rs"),
            ("bad3", "crates/a/src/x.rs"),
            ("bad3", "crates/b/src/y.rs"),
            ("bad3", "crates/c/src/z.rs"),
            ("bad_src", "src/a/x.rs"),
            ("bad_src", "src/b/y.rs"),
            ("bad_src", "src/c/z.rs"),
        ],
        vec![],
    )
    .await;
    let payload = validate_both(&daemon, "modules").await;
    let diagnostics = payload["diagnostics"].as_array().expect("diagnostics");
    let bad_modules: Vec<_> = diagnostics
        .iter()
        .filter(|d| d["code"] == "lane_too_many_modules")
        .collect();
    assert_eq!(bad_modules.len(), 2, "{payload}");
    assert!(bad_modules.iter().any(|d| d["node_id"] == "bad3"));
    assert!(bad_modules.iter().any(|d| d["node_id"] == "bad_src"));
    assert!(!bad_modules.iter().any(|d| d["node_id"] == "ok2"));
    daemon.shutdown();
}

#[tokio::test]
async fn hub_files_warn_only_outside_seams() {
    let dir = TestDir::new("plan-shape-hub");
    let daemon = open_plain(&dir, ids::ENV_LOCAL, clock());
    let hub_paths = [
        "crates/a/src/lib.rs",
        "crates/b/src/daemon.rs",
        "crates/c/src/server.rs",
        "crates/d/Cargo.toml",
        "crates/e/src/shell.rs",
    ];
    for (index, expected) in HUB_FILE_NAMES.iter().enumerate() {
        assert!(hub_paths[index].ends_with(expected), "{expected}");
    }
    let mut locks: Vec<(&str, &str)> = hub_paths.iter().map(|path| ("lane", *path)).collect();
    locks.extend(hub_paths.iter().map(|path| ("seam", *path)));
    seed_graph(
        &daemon,
        "hub",
        vec![("lane", PlanNodeKind::Lane), ("seam", PlanNodeKind::Seam)],
        vec![],
        locks,
        vec![],
    )
    .await;
    let payload = validate_both(&daemon, "hub").await;
    let hub_diagnostics: Vec<_> = payload["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .filter(|d| d["code"] == "hub_file_outside_seam")
        .collect();
    assert_eq!(hub_diagnostics.len(), HUB_FILE_NAMES.len(), "{payload}");
    assert!(hub_diagnostics.iter().all(|d| d["node_id"] == "lane"));
    for name in HUB_FILE_NAMES {
        assert!(
            hub_diagnostics
                .iter()
                .any(|d| d["path"].as_str().is_some_and(|path| path.ends_with(name))),
            "{name} not flagged: {payload}"
        );
    }
    assert!(
        hub_diagnostics
            .iter()
            .all(|d| d["severity"] == "warning" && d["detail"].is_string())
    );
    daemon.shutdown();
}

#[tokio::test]
async fn hub_files_allowed_only_on_thin_serialized_fanin_wireup_lane() {
    let dir = TestDir::new("plan-shape-hub-wireup");
    let daemon = open_plain(&dir, ids::ENV_LOCAL, clock());
    seed_graph(
        &daemon,
        "wireup-ok",
        vec![
            ("seam", PlanNodeKind::Seam),
            ("l1", PlanNodeKind::Lane),
            ("l2", PlanNodeKind::Lane),
            ("wire", PlanNodeKind::Lane),
            ("build", PlanNodeKind::Build),
            ("review", PlanNodeKind::Review),
        ],
        vec![
            ("seam", "l1", "contract:seam_api@>=1"),
            ("seam", "l2", "contract:seam_api@>=1"),
            ("l1", "wire", "contract:l1_out@>=1"),
            ("l2", "wire", "contract:l2_out@>=1"),
            ("wire", "build", ""),
            ("build", "review", ""),
        ],
        vec![
            ("seam", "crates/a/src/lib.rs"),
            ("l1", "crates/a/src/a.rs"),
            ("l2", "crates/b/src/b.rs"),
            ("wire", "crates/a/src/daemon.rs"),
            ("wire", "crates/a/src/w1.rs"),
            ("wire", "crates/a/src/w2.rs"),
            ("wire", "crates/a/src/w3.rs"),
        ],
        vec![
            ("seam_api", "seam", 1),
            ("l1_out", "l1", 1),
            ("l2_out", "l2", 1),
        ],
    )
    .await;
    let ok = validate_both(&daemon, "wireup-ok").await;
    assert!(codes(&ok).is_empty(), "{ok}");

    // >4 files on an otherwise serialized fan-in wire-up lane still flags hub_file_outside_seam.
    seed_graph(
        &daemon,
        "wireup-fat",
        vec![
            ("seam", PlanNodeKind::Seam),
            ("l1", PlanNodeKind::Lane),
            ("l2", PlanNodeKind::Lane),
            ("wire", PlanNodeKind::Lane),
        ],
        vec![
            ("seam", "l1", "contract:seam_api@>=1"),
            ("seam", "l2", "contract:seam_api@>=1"),
            ("l1", "wire", "contract:l1_out@>=1"),
            ("l2", "wire", "contract:l2_out@>=1"),
        ],
        vec![
            ("wire", "crates/a/src/daemon.rs"),
            ("wire", "crates/a/src/w1.rs"),
            ("wire", "crates/a/src/w2.rs"),
            ("wire", "crates/a/src/w3.rs"),
            ("wire", "crates/a/src/w4.rs"),
        ],
        vec![
            ("seam_api", "seam", 1),
            ("l1_out", "l1", 1),
            ("l2_out", "l2", 1),
        ],
    )
    .await;
    let fat = validate_both(&daemon, "wireup-fat").await;
    assert!(codes(&fat).contains(&"hub_file_outside_seam"), "{fat}");

    // Concurrent peer lane alongside fan-in wire-up still flags hub_file_outside_seam.
    seed_graph(
        &daemon,
        "wireup-concurrent",
        vec![
            ("seam", PlanNodeKind::Seam),
            ("l1", PlanNodeKind::Lane),
            ("l2", PlanNodeKind::Lane),
            ("peer", PlanNodeKind::Lane),
            ("wire", PlanNodeKind::Lane),
        ],
        vec![
            ("seam", "l1", "contract:seam_api@>=1"),
            ("seam", "l2", "contract:seam_api@>=1"),
            ("seam", "peer", "contract:seam_api@>=1"),
            ("l1", "wire", "contract:l1_out@>=1"),
            ("l2", "wire", "contract:l2_out@>=1"),
        ],
        vec![("wire", "crates/a/src/daemon.rs")],
        vec![
            ("seam_api", "seam", 1),
            ("l1_out", "l1", 1),
            ("l2_out", "l2", 1),
        ],
    )
    .await;
    let concurrent = validate_both(&daemon, "wireup-concurrent").await;
    assert!(
        codes(&concurrent).contains(&"hub_file_outside_seam"),
        "{concurrent}"
    );

    // Only one incoming lane edge (< 2 feeders) still flags hub_file_outside_seam.
    seed_graph(
        &daemon,
        "wireup-single-feeder",
        vec![
            ("seam", PlanNodeKind::Seam),
            ("l1", PlanNodeKind::Lane),
            ("wire", PlanNodeKind::Lane),
        ],
        vec![
            ("seam", "l1", "contract:seam_api@>=1"),
            ("l1", "wire", "contract:l1_out@>=1"),
        ],
        vec![("wire", "crates/a/src/daemon.rs")],
        vec![("seam_api", "seam", 1), ("l1_out", "l1", 1)],
    )
    .await;
    let single = validate_both(&daemon, "wireup-single-feeder").await;
    assert!(
        codes(&single).contains(&"hub_file_outside_seam"),
        "{single}"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn contract_edges_warn_on_missing_publisher_and_exempt_review_build() {
    let dir = TestDir::new("plan-shape-contracts");
    let daemon = open_plain(&dir, ids::ENV_LOCAL, clock());
    seed_graph(
        &daemon,
        "edges",
        vec![
            ("s", PlanNodeKind::Lane),
            ("x", PlanNodeKind::Lane),
            ("y", PlanNodeKind::Lane),
            ("z", PlanNodeKind::Lane),
            ("m", PlanNodeKind::Lane),
            ("r", PlanNodeKind::Review),
            ("b", PlanNodeKind::Build),
        ],
        vec![
            ("s", "x", "not-a-contract"),
            ("s", "y", "contract:Missing"),
            ("z", "y", "contract:Cross"),
            ("s", "m", "contract:Ok@>=1"),
            ("s", "r", "free text review edge"),
            ("s", "b", ""),
        ],
        vec![],
        vec![("Cross", "x", 1), ("Ok", "s", 1)],
    )
    .await;
    let payload = validate_both(&daemon, "edges").await;
    let diagnostics = payload["diagnostics"].as_array().expect("diagnostics");
    assert_eq!(diagnostics.len(), 3, "{payload}");
    assert!(
        diagnostics
            .iter()
            .all(|d| d["code"] == "edge_without_contract" && d["severity"] == "warning")
    );
    let pairs: Vec<(&str, &str)> = diagnostics
        .iter()
        .map(|d| {
            (
                d["prerequisite_id"].as_str().expect("prereq"),
                d["dependent_id"].as_str().expect("dep"),
            )
        })
        .collect();
    assert_eq!(pairs, [("s", "x"), ("s", "y"), ("z", "y")]);
    daemon.shutdown();
}

#[tokio::test]
async fn validate_is_advisory_and_never_blocks_lane_gates_or_mutates_state() {
    let dir = TestDir::new("plan-shape-advisory");
    let daemon = open_plain(&dir, ids::ENV_LOCAL, clock());
    let paths: Vec<String> = (1..=9).map(|index| format!("src/f{index}.rs")).collect();
    let mut locks: Vec<(&str, &str)> = paths.iter().map(|path| ("noisy", path.as_str())).collect();
    locks.push(("noisy", "crates/pkg/src/lib.rs"));
    seed_graph(
        &daemon,
        ids::MISSION_LIVE,
        vec![("noisy", PlanNodeKind::Lane)],
        vec![],
        locks,
        vec![],
    )
    .await;
    let sql = rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("read-only ledger");
    let before_head = daemon.head();
    let before_nodes: Vec<String> =
        daemon.read(|state| state.tables.plan_nodes.keys().cloned().collect());
    let payload = validate_both(&daemon, ids::MISSION_LIVE).await;
    assert!(codes(&payload).contains(&"lane_too_many_files"));
    assert!(codes(&payload).contains(&"hub_file_outside_seam"));
    assert_eq!(daemon.head(), before_head, "validate never writes");
    assert_eq!(
        daemon.read(|state| state.tables.plan_nodes.keys().cloned().collect::<Vec<_>>()),
        before_nodes
    );
    let (blockers, gate) = daemon.read(|state| {
        let blockers = akort_daemon_plan_engine::plan_engine::lane_blockers(
            state,
            &sql,
            ids::ENV_LOCAL,
            "noisy",
            None,
        )
        .expect("lane blockers");
        let gate = akort_daemon_plan_engine::plan_engine::lane_gate(
            state,
            &sql,
            ids::ENV_LOCAL,
            &node("noisy"),
        )
        .expect("lane gate")
        .expect("live gate");
        (blockers, gate)
    });
    assert!(blockers.is_empty(), "{blockers:?}");
    assert!(gate.eligible, "{gate:?}");
    assert_eq!(gate.blocker_count, 0);
    daemon.shutdown();
}

#[tokio::test]
async fn node_dep_path_diagnostic_and_ownership_bounds() {
    let dir = TestDir::new("plan-shape-bounds");
    let daemon = open_plain(&dir, ids::ENV_LOCAL, clock());

    // 251 nodes rejected; 250 accepted.
    let mut too_many: Vec<(String, PlanNodeKind)> = (0..=250)
        .map(|i| (format!("n{i:03}"), PlanNodeKind::Build))
        .collect();
    seed_graph(
        &daemon,
        "too-many",
        too_many
            .iter()
            .map(|(id, kind)| (id.as_str(), *kind))
            .collect(),
        vec![],
        vec![],
        vec![],
    )
    .await;
    let direct = daemon
        .read(|state| validate_plan(state, "too-many"))
        .expect_err("251 nodes rejected");
    assert_eq!(direct.code(), Some(IssueCode::InvalidArgument));
    let mcp = mcp_validate(&daemon, "too-many")
        .await
        .expect_err("251 nodes rejected over MCP");
    assert_eq!(mcp.code(), "INVALID_ARGUMENT");
    too_many.pop();
    seed_graph(
        &daemon,
        "max-nodes",
        too_many
            .iter()
            .map(|(id, kind)| (id.as_str(), *kind))
            .collect(),
        vec![],
        vec![],
        vec![],
    )
    .await;
    let ok = validate_both(&daemon, "max-nodes").await;
    assert_eq!(metric(&ok, "node_count"), 250);

    // >64 deps on one node rejected; 64 accepted.
    let mut nodes: Vec<(String, PlanNodeKind)> = (0..=64)
        .map(|i| (format!("p{i:02}"), PlanNodeKind::Build))
        .collect();
    nodes.push(("hub".into(), PlanNodeKind::Build));
    let deps64: Vec<(String, String, String)> = (0..64)
        .map(|i| (format!("p{i:02}"), "hub".into(), String::new()))
        .collect();
    seed_graph(
        &daemon,
        "deps64",
        nodes
            .iter()
            .map(|(id, kind)| (id.as_str(), *kind))
            .collect(),
        deps64
            .iter()
            .map(|(a, b, out)| (a.as_str(), b.as_str(), out.as_str()))
            .collect(),
        vec![],
        vec![],
    )
    .await;
    let ok = validate_both(&daemon, "deps64").await;
    assert_eq!(metric(&ok, "edge_count"), 64);
    nodes.push(("p64".into(), PlanNodeKind::Build));
    let mut deps65 = deps64.clone();
    deps65.push(("p64".into(), "hub".into(), String::new()));
    seed_graph(
        &daemon,
        "deps65",
        nodes
            .iter()
            .map(|(id, kind)| (id.as_str(), *kind))
            .collect(),
        deps65
            .iter()
            .map(|(a, b, out)| (a.as_str(), b.as_str(), out.as_str()))
            .collect(),
        vec![],
        vec![],
    )
    .await;
    let direct = daemon
        .read(|state| validate_plan(state, "deps65"))
        .expect_err("65 deps rejected");
    assert_eq!(direct.code(), Some(IssueCode::InvalidArgument));
    let mcp = mcp_validate(&daemon, "deps65")
        .await
        .expect_err("65 deps rejected over MCP");
    assert_eq!(mcp.code(), "INVALID_ARGUMENT");

    // Long multibyte path is reported truncated to <= 120 UTF-8 bytes.
    let long_path = format!("src/{}/mod_{}.rs", "é".repeat(40), "x".repeat(60));
    assert!(long_path.len() > MAX_VALIDATE_PATH_BYTES);
    seed_graph(
        &daemon,
        "long-path",
        vec![("lane", PlanNodeKind::Lane)],
        vec![],
        vec![("lane", long_path.as_str())],
        vec![],
    )
    .await;
    let payload = validate_both(&daemon, "long-path").await;
    let diagnostics = payload["diagnostics"].as_array().expect("diagnostics");
    assert_eq!(diagnostics.len(), 1, "{payload}");
    assert_eq!(diagnostics[0]["code"], "path_exceeds_bound");
    let reported = diagnostics[0]["path"].as_str().expect("path");
    assert!(reported.len() <= MAX_VALIDATE_PATH_BYTES, "{reported}");
    assert!(reported.is_char_boundary(reported.len()));
    assert!(long_path.starts_with(reported));
    assert!(
        !serde_json::to_string(&payload)
            .unwrap()
            .contains(&long_path)
    );

    // >200 diagnostics capped with truncation metadata.
    let hub_locks: Vec<String> = (0..205).map(|i| format!("d{i}/lib.rs")).collect();
    let hub_locks_ref: Vec<(&str, &str)> = hub_locks
        .iter()
        .map(|path| ("lane", path.as_str()))
        .collect();
    seed_graph(
        &daemon,
        "cap",
        vec![("lane", PlanNodeKind::Lane)],
        vec![],
        hub_locks_ref,
        vec![],
    )
    .await;
    let capped = daemon
        .read(|state| validate_plan(state, "cap"))
        .expect("capped diagnostics");
    assert_eq!(capped["diagnostics"].as_array().unwrap().len(), 200);
    assert!(
        capped["diagnostics_total"].as_u64().unwrap() > 200,
        "{capped}"
    );
    assert_eq!(capped["diagnostics_truncated"], true);

    // F458: worst-case 200+ diagnostics with 120B paths must stay below the 32 KiB MCP spill
    // threshold and leave the ledger head untouched on public MCP dispatch.
    let long_hub_locks: Vec<String> = (0..220)
        .map(|i| format!("crates/mod_{i:03}/{}/lib.rs", "segment_".repeat(12)))
        .collect();
    let long_hub_refs: Vec<(&str, &str)> = long_hub_locks
        .iter()
        .map(|path| ("lane_big", path.as_str()))
        .collect();
    seed_graph(
        &daemon,
        "spill-guard",
        vec![("lane_big", PlanNodeKind::Lane)],
        vec![],
        long_hub_refs,
        vec![],
    )
    .await;
    let head_before = daemon.head();
    let result = dispatch_builtin_tool(
        &daemon,
        &Actor::owner(),
        "akort.plan_manage",
        json!({ "action": "validate", "mission_id": "spill-guard" }),
    )
    .await
    .expect("public MCP validate stays inline");
    assert!(!result.is_error, "{result:?}");
    assert!(!result.spilled, "advisory validate must never spill");
    assert!(
        result.artifact_ref.is_none(),
        "advisory validate must not write spill artifacts"
    );
    assert_eq!(
        daemon.head(),
        head_before,
        "PlanRead validate must not advance the ledger head"
    );
    const { assert!(MAX_VALIDATE_RESPONSE_BYTES < SPILL_THRESHOLD_BYTES) };
    let serialized_len = serde_json::to_string(&result.payload).unwrap().len();
    assert!(
        serialized_len <= MAX_VALIDATE_RESPONSE_BYTES,
        "serialized payload {serialized_len} must stay below spill cap"
    );
    assert_eq!(result.payload["diagnostics_truncated"], true);
    let emitted = result.payload["diagnostics"].as_array().unwrap().len();
    let total = result.payload["diagnostics_total"].as_u64().unwrap() as usize;
    assert!(
        emitted < total && total > 220,
        "emitted={emitted} total={total}"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn broad_directory_grant_advisory_flags_top_level_and_package_roots_on_lanes() {
    let dir = TestDir::new("plan-shape-broad-dir");
    let daemon = open_plain(&dir, ids::ENV_LOCAL, clock());
    seed_graph(
        &daemon,
        "broad-dir",
        vec![
            ("lane-top", PlanNodeKind::Lane),
            ("lane-pkg", PlanNodeKind::Lane),
            ("lane-narrow", PlanNodeKind::Lane),
            ("seam-top", PlanNodeKind::Seam),
        ],
        vec![],
        vec![
            ("lane-top", "crates/"),
            ("lane-pkg", "crates/akort-daemon/"),
            ("lane-narrow", "crates/akort-daemon/src/mcp/"),
            ("seam-top", "crates/"),
        ],
        vec![],
    )
    .await;
    let payload = validate_both(&daemon, "broad-dir").await;
    let broad: Vec<&str> = payload["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .filter(|d| d["code"] == "broad_directory_grant")
        .filter_map(|d| d["node_id"].as_str())
        .collect();
    assert_eq!(broad, vec!["lane-pkg", "lane-top"], "{payload}");
    daemon.shutdown();
}

#[test]
fn ownership_metadata_and_cross_mission_cutoff_bounds_follow_synthetic_state() {
    let mut state = DaemonState::default();
    synth_node(&mut state, "m", "lane", PlanNodeKind::Lane);
    for _ in 0..MAX_VALIDATE_OWNERSHIP_ENTRIES {
        synth_lock(&mut state, "lane", "src/a.rs");
    }
    assert_eq!(
        state.tables.file_locks.len(),
        MAX_VALIDATE_OWNERSHIP_ENTRIES
    );
    let ok = validate_plan(&state, "m").expect("4000 entries allowed");
    assert_eq!(
        metric(&ok, "ownership_entries"),
        MAX_VALIDATE_OWNERSHIP_ENTRIES as u64
    );
    assert_eq!(
        metric(&ok, "ownership_bytes"),
        (MAX_VALIDATE_OWNERSHIP_ENTRIES * "src/a.rs".len()) as u64
    );
    assert!(
        metric(&ok, "ownership_bytes").as_u64().unwrap() <= MAX_VALIDATE_OWNERSHIP_BYTES as u64
    );
    synth_lock(&mut state, "lane", "src/b.rs");
    let over = validate_plan(&state, "m").expect_err("4001 entries rejected");
    assert_eq!(over.code(), Some(IssueCode::InvalidArgument));

    let mut byte_over = DaemonState::default();
    synth_node(&mut byte_over, "m", "lane", PlanNodeKind::Lane);
    let long_path = format!("src/{}.rs", "x".repeat(4_000));
    for _ in 0..121 {
        synth_lock(&mut byte_over, "lane", &long_path);
    }
    assert_eq!(
        validate_plan(&byte_over, "m")
            .expect_err("ownership byte bound enforced")
            .code(),
        Some(IssueCode::InvalidArgument)
    );

    // F463: node ID byte budget enforced before cloning.
    let mut id_over = DaemonState::default();
    let huge_id = "n".repeat(MAX_VALIDATE_NODE_ID_BYTES + 1);
    synth_node(&mut id_over, "m", &huge_id, PlanNodeKind::Lane);
    assert_eq!(
        validate_plan(&id_over, "m")
            .expect_err("node id byte bound enforced")
            .code(),
        Some(IssueCode::InvalidArgument)
    );

    // F463: contract requirement byte budget enforced before parsing.
    let mut contract_over = DaemonState::default();
    synth_node(&mut contract_over, "m", "a", PlanNodeKind::Seam);
    synth_node(&mut contract_over, "m", "b", PlanNodeKind::Lane);
    contract_over.tables.edges.insert(
        "e0".into(),
        v1::Edge {
            r#ref: Some(v1::Ref {
                kind: "edges".into(),
                id: "e0".into(),
                ..Default::default()
            }),
            prerequisite_id: "a".into(),
            dependent_id: "b".into(),
            required_output: format!("contract:{}", "c".repeat(MAX_VALIDATE_CONTRACT_BYTES + 1)),
        },
    );
    assert_eq!(
        validate_plan(&contract_over, "m")
            .expect_err("contract requirement byte bound enforced")
            .code(),
        Some(IssueCode::InvalidArgument)
    );

    let mut stale_meta = DaemonState::default();
    stale_meta.internal.nodes.insert(
        "archived-only".into(),
        akort_daemon_kernel::state::NodeMeta {
            mission_id: "m".into(),
            ..Default::default()
        },
    );
    let empty_ok = validate_plan(&stale_meta, "m").expect("stale internal meta ignored");
    assert_eq!(metric(&empty_ok, "node_count"), 0);

    // P2 #1: a valid published contract requirement > 120B must NOT be mislabelled as
    // edge_without_contract; emit only a distinct size diagnostic while preserving contract match.
    let mut long_contract = DaemonState::default();
    synth_node(&mut long_contract, "m", "seam-long", PlanNodeKind::Seam);
    synth_node(&mut long_contract, "m", "lane-long", PlanNodeKind::Lane);
    let long_name = format!("contract_{}", "x".repeat(130));
    long_contract.tables.edges.insert(
        "edge-long".into(),
        v1::Edge {
            r#ref: Some(v1::Ref {
                kind: "edges".into(),
                id: "edge-long".into(),
                ..Default::default()
            }),
            prerequisite_id: "seam-long".into(),
            dependent_id: "lane-long".into(),
            required_output: format!("contract:{long_name}@>=1"),
        },
    );
    long_contract.tables.contracts.insert(
        format!("m:{long_name}"),
        v1::Contract {
            r#ref: Some(v1::Ref {
                kind: "contracts".into(),
                id: format!("m:{long_name}"),
                ..Default::default()
            }),
            name: long_name,
            publisher_node_id: "seam-long".into(),
            version: 1,
            mission_id: "m".into(),
            ..Default::default()
        },
    );
    let long_ok = validate_plan(&long_contract, "m").expect("valid >120B published contract");
    let long_codes = codes(&long_ok);
    assert!(
        !long_codes.contains(&"edge_without_contract"),
        "valid published >120B contract must not be mislabelled: {long_ok}"
    );
    assert_eq!(long_codes, vec!["contract_requirement_exceeds_bound"]);

    // F462: scoped callers must only touch their own mission's indexed nodes, incident edges,
    // and file locks under state.read() — unrelated rows in ALL THREE tables (plus contracts)
    // must leave both the JSON response AND exact rows-visited counts identical.
    let mut isolated = DaemonState::default();
    synth_node(&mut isolated, "m", "seam-1", PlanNodeKind::Seam);
    synth_node(&mut isolated, "m", "lane-1", PlanNodeKind::Lane);
    synth_lock(&mut isolated, "lane-1", "src/a.rs");
    isolated.tables.edges.insert(
        "edge-m".into(),
        v1::Edge {
            r#ref: Some(v1::Ref {
                kind: "edges".into(),
                id: "edge-m".into(),
                ..Default::default()
            }),
            prerequisite_id: "seam-1".into(),
            dependent_id: "lane-1".into(),
            required_output: "contract:api@>=1".into(),
        },
    );
    isolated.tables.contracts.insert(
        "m:api".into(),
        v1::Contract {
            r#ref: Some(v1::Ref {
                kind: "contracts".into(),
                id: "m:api".into(),
                ..Default::default()
            }),
            name: "api".into(),
            publisher_node_id: "seam-1".into(),
            version: 1,
            mission_id: "m".into(),
            ..Default::default()
        },
    );
    let scoped_actor = Actor::agent("tok", "agent-m", "implementer", "m", 1, 1);
    let viewer = Viewer::new(&scoped_actor, Some(CanonicalRole::Implementer), None, None);
    let mut before_stats = ValidateStats::default();
    let before = validate_plan_visible_instrumented(&isolated, &viewer, "m", &mut before_stats)
        .expect("small mission succeeds");
    assert_eq!(
        before_stats,
        ValidateStats {
            nodes_visited: 2,
            edges_visited: 1,
            locks_visited: 1,
        }
    );
    for index in 0..12_000usize {
        let other_a = format!("other-a-{index}");
        let other_b = format!("other-b-{index}");
        synth_node(&mut isolated, "other", &other_a, PlanNodeKind::Seam);
        synth_node(&mut isolated, "other", &other_b, PlanNodeKind::Lane);
        // F489: routine get_mut updates on unrelated missions must do ZERO reconciliation work on validate.
        isolated
            .internal
            .nodes
            .get_mut(&other_b)
            .expect("other")
            .done = true;
        synth_lock(&mut isolated, &other_b, "crates/other/src/lib.rs");
        let edge_id = format!("other-edge-{index}");
        isolated.tables.edges.insert(
            edge_id.clone(),
            v1::Edge {
                r#ref: Some(v1::Ref {
                    kind: "edges".into(),
                    id: edge_id,
                    ..Default::default()
                }),
                prerequisite_id: other_a,
                dependent_id: other_b,
                required_output: String::new(),
            },
        );
        isolated
            .tables
            .contracts
            .insert(format!("other:c{index}"), v1::Contract::default());
    }
    assert!(
        isolated.tables.plan_nodes.len()
            + isolated.tables.edges.len()
            + isolated.tables.file_locks.len()
            + isolated.tables.contracts.len()
            > 32_768
    );
    let mut after_stats = ValidateStats::default();
    let after = validate_plan_visible_instrumented(&isolated, &viewer, "m", &mut after_stats)
        .expect("unrelated global rows in all tables must not break scoped caller");
    assert_eq!(after, before);
    assert_eq!(after_stats, before_stats);

    // F491: a mission with >500 nodes hits INVALID_ARGUMENT after visiting only MAX_VALIDATE_NODES + 1
    // borrowed IDs (zero cloning of excess IDs).
    let mut oversized_mission = DaemonState::default();
    for index in 0..550usize {
        synth_node(
            &mut oversized_mission,
            "big",
            &format!("n-{index:04}"),
            PlanNodeKind::Lane,
        );
    }
    let big_actor = Actor::agent("tok", "agent-big", "implementer", "big", 1, 1);
    let big_viewer = Viewer::new(&big_actor, Some(CanonicalRole::Implementer), None, None);
    let mut big_stats = ValidateStats::default();
    let big_err =
        validate_plan_visible_instrumented(&oversized_mission, &big_viewer, "big", &mut big_stats)
            .expect_err("mission > MAX_VALIDATE_NODES rejected");
    assert_eq!(big_err.code(), Some(IssueCode::InvalidArgument));
    assert_eq!(big_stats.nodes_visited, MAX_VALIDATE_NODES + 1);
    assert_eq!(big_stats.edges_visited, 0);
    assert_eq!(big_stats.locks_visited, 0);

    // F462: compacted milestone boundary edges (other endpoint compacted away) are charged to
    // MAX_VALIDATE_INCIDENT_EDGE_VISITS before dedup/live-endpoint filtering.
    let mut boundary_over = DaemonState::default();
    synth_node(&mut boundary_over, "m", "boundary", PlanNodeKind::Seam);
    for index in 0..=MAX_VALIDATE_INCIDENT_EDGE_VISITS {
        let edge_id = format!("compacted-boundary-{index}");
        boundary_over.tables.edges.insert(
            edge_id.clone(),
            v1::Edge {
                r#ref: Some(v1::Ref {
                    kind: "edges".into(),
                    id: edge_id,
                    ..Default::default()
                }),
                prerequisite_id: format!("archived-node-{index}"),
                dependent_id: "boundary".into(),
                required_output: String::new(),
            },
        );
    }
    assert_eq!(
        validate_plan(&boundary_over, "m")
            .expect_err("compacted boundary edges over visit cap must fail with INVALID_ARGUMENT")
            .code(),
        Some(IssueCode::InvalidArgument)
    );
}

async fn agent_actor_for(
    daemon: &AkortDaemon,
    token: &str,
    agent: &str,
    role: &str,
    mission: &str,
) -> Actor {
    let pin_agent = agent.to_owned();
    let pin_generation = daemon
        .host(move |tx| {
            if let Some(pin) = tx.get::<v1::Pin>(&pin_agent) {
                return Ok(pin.generation);
            }
            let generation =
                akort_daemon_authz::agent_tokens::next_pin_generation(tx, &pin_agent, 1)?;
            tx.put(v1::Pin {
                r#ref: Some(tx.make_ref("pins", &pin_agent, generation)),
                agent_id: pin_agent.clone(),
                generation,
                ..Default::default()
            });
            Ok(generation)
        })
        .await
        .expect("host")
        .expect("pin");
    let owner_epoch = daemon.read(|state| {
        state
            .internal
            .missions
            .get(mission)
            .map_or(1, |meta| meta.owner_epoch)
    });
    let bearer = format!("akort-agent:{token}:a1b2c3d4e5f60718293a4b5c6d7e8f90");
    let digest = akort_daemon_kernel::identity::token_digest_hex(&bearer);
    let token_id = token.to_owned();
    let agent_id = agent.to_owned();
    let role_key = role.to_owned();
    let mission_id = mission.to_owned();
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
                    rusqlite::params![
                        token_id,
                        agent_id,
                        role_key,
                        mission_id,
                        owner_epoch as i64,
                        pin_generation as i64,
                        digest
                    ],
                )
                .expect("token row");
            Ok(())
        })
        .await
        .expect("host")
        .expect("token");
    Actor::agent(token, agent, role, mission, owner_epoch, pin_generation)
}

async fn narrow_role(daemon: &AkortDaemon, role_key: &str, allowed: &[&str]) {
    let key = format!(
        "{}{role_key}",
        akort_daemon_authz::role_config::ROLE_CONFIG_META_PREFIX
    );
    let value = json!({ "allowed_builtin_tools": allowed }).to_string();
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2)
                     ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                    rusqlite::params![key, value],
                )
                .map_err(|_| akort_daemon_kernel::error::issue(IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("narrow role");
}

#[tokio::test]
async fn authz_narrowed_plan_read_passes_and_hidden_node_and_edge_visibility_are_isolated() {
    let dir = TestDir::new("plan-shape-authz");
    let daemon = open_seeded(&dir, clock());

    narrow_role(&daemon, "worker", &["plan_read"]).await;
    let scoped = agent_actor_for(
        &daemon,
        "tok-shape-worker",
        ids::AGENT_OFFLINE_SUITE,
        "worker",
        ids::MISSION_LIVE,
    )
    .await;
    let live_payload = dispatch_builtin_tool(
        &daemon,
        &scoped,
        "akort.plan_manage",
        json!({ "action": "validate", "mission_id": ids::MISSION_LIVE }),
    )
    .await
    .expect("narrowed PlanRead role validates its own mission");
    assert_eq!(
        live_payload.payload["advisory"], true,
        "{:?}",
        live_payload.payload
    );
    let live_node_count = metric(&live_payload.payload, "node_count")
        .as_u64()
        .unwrap();

    // Out-of-scope caller (another mission) is denied.
    let other = agent_actor_for(
        &daemon,
        "tok-shape-search",
        "agent-sr-root",
        "coordinator",
        ids::MISSION_SEARCH,
    )
    .await;
    let cross = dispatch_builtin_tool(
        &daemon,
        &other,
        "akort.plan_manage",
        json!({ "action": "validate", "mission_id": ids::MISSION_LIVE }),
    )
    .await
    .expect_err("cross-mission validate denied");
    assert_eq!(cross.code(), "PERMISSION_DENIED", "{cross}");

    // Phase 1 isolated hidden node: another mission's lane without any cross-mission edge.
    let hidden_lane = "shape-hidden-lane";
    daemon
        .plan_add_node(
            ids::MISSION_SEARCH,
            "atlas-app",
            v1::PlanNode {
                id: hidden_lane.into(),
                kind: Some(PlanNodeKind::Lane as i32),
                requires_pr: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("hidden lane in another mission");
    let hidden_node_only = dispatch_builtin_tool(
        &daemon,
        &scoped,
        "akort.plan_manage",
        json!({ "action": "validate", "mission_id": ids::MISSION_LIVE }),
    )
    .await
    .expect("hidden node alone is isolated");
    assert!(!hidden_node_only.payload.to_string().contains(hidden_lane));
    assert_eq!(
        metric(&hidden_node_only.payload, "node_count")
            .as_u64()
            .unwrap(),
        live_node_count,
        "hidden node must not be counted in this mission's graph"
    );
    let search_denied = dispatch_builtin_tool(
        &daemon,
        &scoped,
        "akort.plan_manage",
        json!({ "action": "validate", "mission_id": ids::MISSION_SEARCH }),
    )
    .await
    .expect_err("hidden mission denied");
    assert_eq!(search_denied.code(), "PERMISSION_DENIED", "{search_denied}");

    // Phase 2 isolated hidden edge: cross-mission edge from a visible node denies the scoped caller.
    daemon
        .plan_add_edge(ids::NODE_MAP_VIEW, hidden_lane)
        .await
        .expect("cross-mission edge");
    let hidden_edge = dispatch_builtin_tool(
        &daemon,
        &scoped,
        "akort.plan_manage",
        json!({ "action": "validate", "mission_id": ids::MISSION_LIVE }),
    )
    .await
    .expect_err("hidden edge visibility denies scoped caller");
    assert_eq!(hidden_edge.code(), "PERMISSION_DENIED", "{hidden_edge}");
    let direct = daemon
        .read(|state| validate_plan(state, ids::MISSION_LIVE))
        .expect("direct shape validation ignores cross-mission edges");
    assert_eq!(
        metric(&direct, "node_count").as_u64().unwrap(),
        live_node_count
    );
    let owner = dispatch_builtin_tool(
        &daemon,
        &Actor::owner(),
        "akort.plan_manage",
        json!({ "action": "validate", "mission_id": ids::MISSION_LIVE }),
    )
    .await
    .expect("owner sees full graph");
    assert_eq!(owner.payload["advisory"], true);

    // Lacking the plan_read capability denies validate entirely.
    narrow_role(&daemon, "worker", &["stage_update"]).await;
    let lacking = dispatch_builtin_tool(
        &daemon,
        &scoped,
        "akort.plan_manage",
        json!({ "action": "validate", "mission_id": ids::MISSION_LIVE }),
    )
    .await
    .expect_err("plan_read narrowed away");
    assert_eq!(lacking.code(), "PERMISSION_DENIED", "{lacking}");
    daemon.shutdown();
}

#[tokio::test]
async fn seeded_mission_validate_via_mcp_returns_valid_advisory_shape() {
    let dir = TestDir::new("plan-shape-seeded");
    let daemon = open_seeded(&dir, clock());
    let payload = validate_both(&daemon, ids::MISSION_LIVE).await;
    assert_eq!(payload["advisory"], true);
    assert!(metric(&payload, "node_count").as_u64().unwrap() >= 7);
    assert!(payload["diagnostics"].is_array());
    assert!(payload["diagnostics_total"].is_u64());
    assert!(payload["diagnostics_truncated"].is_boolean());
    daemon.shutdown();
}
