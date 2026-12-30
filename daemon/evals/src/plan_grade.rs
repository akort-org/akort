// SPDX-License-Identifier: AGPL-3.0-only
//! Live daemon `validate_plan()` grading and golden fixtures for one-shot DAG evals.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use akort_daemon_kernel::error::Rejection;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::state::{DaemonState, MissionMeta};
use akort_daemon_kernel::storage::Tx;
use akort_daemon_mcp::mcp::tools::dispatch_builtin_tool;
use akort_daemon_plan_engine::plan_engine::shape::validate_plan;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::behavioral::{Case, StateDir};
use crate::mcp_driver::CASE_LEAD;

pub const CASE_ONESHOT_MISSION: &str = "mission-evals-oneshot";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LivePlanGradeSpec {
    pub mission_id: String,
    pub min_max_ready_antichain: usize,
    pub require_zero_diagnostics: bool,
    #[serde(default)]
    pub min_edges: usize,
    #[serde(default)]
    pub min_critical_path: usize,
    #[serde(default)]
    pub min_seams: usize,
    #[serde(default)]
    pub min_lanes: usize,
    #[serde(default)]
    pub min_builds: usize,
    #[serde(default)]
    pub min_reviews: usize,
    #[serde(default)]
    pub min_build_or_review: usize,
    #[serde(default)]
    pub min_contracts: usize,
    #[serde(default)]
    pub min_seam_parallel_fanout: usize,
    #[serde(default)]
    pub min_wireup_fanin_lanes: usize,
    #[serde(default)]
    pub forbid_disconnected_nodes: bool,
}

struct TopologyMetrics {
    seam_parallel_fanout: usize,
    wireup_fanin_from_parallel_lanes: usize,
    disconnected_nodes: usize,
}

fn compute_reachability(adj: &[Vec<usize>]) -> Vec<Vec<bool>> {
    let n = adj.len();
    let mut reach = vec![vec![false; n]; n];
    let mut stack = Vec::new();
    for u in 0..n {
        stack.clear();
        for &next in &adj[u] {
            if !reach[u][next] {
                reach[u][next] = true;
                stack.push(next);
            }
        }
        while let Some(curr) = stack.pop() {
            for &next in &adj[curr] {
                if !reach[u][next] {
                    reach[u][next] = true;
                    stack.push(next);
                }
            }
        }
    }
    reach
}

fn max_antichain_in_subset(subset: &[usize], reach: &[Vec<bool>]) -> usize {
    let m = subset.len();
    if m <= 1 {
        return m;
    }
    fn augment(
        u: usize,
        subset: &[usize],
        reach: &[Vec<bool>],
        visited: &mut [bool],
        matched_v: &mut [Option<usize>],
    ) -> bool {
        let src = subset[u];
        for (v, &dst) in subset.iter().enumerate() {
            if !reach[src][dst] || visited[v] {
                continue;
            }
            visited[v] = true;
            if matched_v[v].is_none_or(|prev| augment(prev, subset, reach, visited, matched_v)) {
                matched_v[v] = Some(u);
                return true;
            }
        }
        false
    }
    let mut matched_v = vec![None; m];
    let mut matching = 0usize;
    let mut visited = vec![false; m];
    for u in 0..m {
        visited.fill(false);
        if augment(u, subset, reach, &mut visited, &mut matched_v) {
            matching += 1;
        }
    }
    m - matching
}

fn compute_topology_metrics(
    state: &DaemonState,
    mission_meta_ids: &[&str],
    node_ids: &[&str],
    kinds: &[Option<v1::PlanNodeKind>],
) -> TopologyMetrics {
    let n = node_ids.len();
    let index: BTreeMap<&str, usize> = node_ids
        .iter()
        .enumerate()
        .map(|(position, &id)| (id, position))
        .collect();
    let mut adj = vec![Vec::<usize>::new(); n];
    let mut in_deg = vec![0usize; n];
    let mut out_deg = vec![0usize; n];
    let mut seen_edges = BTreeSet::<&str>::new();
    for &meta_id in mission_meta_ids {
        for edge_key in state.tables.edges.incident_edge_ids(meta_id) {
            if !seen_edges.insert(edge_key) {
                continue;
            }
            let Some(edge) = state.tables.edges.get(edge_key) else {
                continue;
            };
            let (Some(&from), Some(&to)) = (
                index.get(edge.prerequisite_id.as_str()),
                index.get(edge.dependent_id.as_str()),
            ) else {
                continue;
            };
            adj[from].push(to);
            out_deg[from] += 1;
            in_deg[to] += 1;
        }
    }

    let disconnected_nodes = (0..n)
        .filter(|&u| in_deg[u] == 0 && out_deg[u] == 0)
        .count();
    let reach = compute_reachability(&adj);

    let seams: Vec<usize> = (0..n)
        .filter(|&u| kinds[u] == Some(v1::PlanNodeKind::Seam))
        .collect();
    let mut seam_parallel_fanout = 0usize;
    for &s in &seams {
        let lane_descendants: Vec<usize> = (0..n)
            .filter(|&u| kinds[u] == Some(v1::PlanNodeKind::Lane) && reach[s][u])
            .collect();
        seam_parallel_fanout =
            seam_parallel_fanout.max(max_antichain_in_subset(&lane_descendants, &reach));
    }

    let is_seam_descendant = |u: usize| seams.iter().any(|&s| reach[s][u]);
    let mut wireup_fanin_from_parallel_lanes = 0usize;
    for w in 0..n {
        if kinds[w] != Some(v1::PlanNodeKind::Lane) {
            continue;
        }
        let reaches_build =
            (0..n).any(|b| kinds[b] == Some(v1::PlanNodeKind::Build) && reach[w][b]);
        let reaches_review =
            (0..n).any(|r| kinds[r] == Some(v1::PlanNodeKind::Review) && reach[w][r]);
        if !(reaches_build && reaches_review) {
            continue;
        }
        let feeders: Vec<usize> = (0..n)
            .filter(|&u| {
                u != w
                    && kinds[u] == Some(v1::PlanNodeKind::Lane)
                    && reach[u][w]
                    && is_seam_descendant(u)
            })
            .collect();
        wireup_fanin_from_parallel_lanes =
            wireup_fanin_from_parallel_lanes.max(max_antichain_in_subset(&feeders, &reach));
    }

    TopologyMetrics {
        seam_parallel_fanout,
        wireup_fanin_from_parallel_lanes,
        disconnected_nodes,
    }
}

pub fn capture_live_plan_validation(
    state: &DaemonState,
    mission_id: &str,
) -> Result<Value, Rejection> {
    let mut validation = validate_plan(state, mission_id)?;
    let mut seam_count = 0usize;
    let mut lane_count = 0usize;
    let mut build_count = 0usize;
    let mut review_count = 0usize;
    let mut mission_meta_ids: Vec<&str> = Vec::new();
    let mut node_ids: Vec<&str> = Vec::new();
    let mut kinds: Vec<Option<v1::PlanNodeKind>> = Vec::new();
    for meta_id in state.internal.nodes.node_ids_for_mission(mission_id) {
        mission_meta_ids.push(meta_id);
        let Some(node) = state.tables.plan_nodes.get(meta_id) else {
            continue;
        };
        let kind = node
            .kind
            .and_then(|raw| v1::PlanNodeKind::try_from(raw).ok());
        match kind {
            Some(v1::PlanNodeKind::Seam) => seam_count += 1,
            Some(v1::PlanNodeKind::Lane) => lane_count += 1,
            Some(v1::PlanNodeKind::Build) => build_count += 1,
            Some(v1::PlanNodeKind::Review) => review_count += 1,
            _ => {}
        }
        node_ids.push(node.id.as_str());
        kinds.push(kind);
    }
    let topology = compute_topology_metrics(state, &mission_meta_ids, &node_ids, &kinds);
    let contract_count = state
        .tables
        .contracts
        .values()
        .filter(|contract| contract.mission_id == mission_id)
        .count();
    if let Some(obj) = validation.as_object_mut() {
        obj.insert(
            "structure".to_owned(),
            json!({
                "seam_count": seam_count,
                "lane_count": lane_count,
                "build_count": build_count,
                "review_count": review_count,
                "contract_count": contract_count,
                "seam_parallel_fanout": topology.seam_parallel_fanout,
                "wireup_fanin_from_parallel_lanes": topology.wireup_fanin_from_parallel_lanes,
                "disconnected_nodes": topology.disconnected_nodes,
            }),
        );
    }
    Ok(validation)
}

pub fn validate_spec(spec: &LivePlanGradeSpec, errors: &mut Vec<String>) {
    if spec.mission_id.trim().is_empty() {
        errors.push("live_plan_grade.mission_id must not be empty".to_owned());
    }
    if spec.min_max_ready_antichain == 0 {
        errors.push("live_plan_grade.min_max_ready_antichain must be >= 1".to_owned());
    }
}

pub fn grade_live_plan(
    spec: &LivePlanGradeSpec,
    validation: Option<&Value>,
    failures: &mut Vec<String>,
) {
    let Some(v) = validation else {
        failures.push(format!(
            "missing live validate_plan() result for mission {}",
            spec.mission_id
        ));
        return;
    };
    let got_mission = v["mission_id"].as_str();
    if got_mission != Some(spec.mission_id.as_str()) {
        failures.push(format!(
            "live validate_plan() mission_id mismatch: expected {:?}, got {got_mission:?}",
            spec.mission_id
        ));
    }
    let node_count = v["metrics"]["node_count"].as_u64().unwrap_or(0);
    if node_count == 0 {
        failures.push(format!(
            "live validate_plan() reported an empty DAG (node_count=0) for mission {}",
            spec.mission_id
        ));
    }
    if spec.require_zero_diagnostics {
        let diag_items = v["diagnostics"].as_array();
        let diag_total = v["diagnostics_total"].as_u64();
        let clean = diag_items.is_some_and(Vec::is_empty) && diag_total == Some(0);
        if !clean {
            let codes: Vec<&str> = diag_items
                .map(|items| {
                    items
                        .iter()
                        .map(|d| d["code"].as_str().unwrap_or("unknown"))
                        .collect()
                })
                .unwrap_or_default();
            failures.push(format!(
                "live validate_plan() reported {} diagnostic(s) for mission {}: {:?}",
                diag_total.unwrap_or(codes.len() as u64),
                spec.mission_id,
                codes
            ));
        }
    }
    let check_metric = |key: &str, min: usize, failures: &mut Vec<String>| {
        let got = v["metrics"][key].as_u64().unwrap_or(0) as usize;
        if got < min {
            failures.push(format!(
                "live validate_plan() {key}={got} is below required minimum {min} for mission {}",
                spec.mission_id
            ));
        }
    };
    check_metric(
        "max_ready_antichain",
        spec.min_max_ready_antichain,
        failures,
    );
    check_metric("edge_count", spec.min_edges, failures);
    check_metric("critical_path", spec.min_critical_path, failures);
    let needs_structure = spec.min_seams > 0
        || spec.min_lanes > 0
        || spec.min_builds > 0
        || spec.min_reviews > 0
        || spec.min_build_or_review > 0
        || spec.min_contracts > 0
        || spec.min_seam_parallel_fanout > 0
        || spec.min_wireup_fanin_lanes > 0
        || spec.forbid_disconnected_nodes;
    if needs_structure {
        let Some(structure) = v.get("structure").and_then(Value::as_object) else {
            failures.push(format!(
                "missing live plan structure summary for mission {}",
                spec.mission_id
            ));
            return;
        };
        let count = |key: &str| structure.get(key).and_then(Value::as_u64).unwrap_or(0) as usize;
        let check_min = |key: &str,
                         min: usize,
                         require_present: bool,
                         failures: &mut Vec<String>| {
            if min == 0 {
                return;
            }
            match structure.get(key).and_then(Value::as_u64) {
                Some(got) if (got as usize) < min => failures.push(format!(
                    "live plan structure {key}={got} is below required minimum {min} for mission {}",
                    spec.mission_id
                )),
                None if require_present => failures.push(format!(
                    "missing live plan structure field {key} for mission {}",
                    spec.mission_id
                )),
                None => failures.push(format!(
                    "live plan structure {key}=0 is below required minimum {min} for mission {}",
                    spec.mission_id
                )),
                Some(_) => {}
            }
        };
        check_min("seam_count", spec.min_seams, false, failures);
        check_min("lane_count", spec.min_lanes, false, failures);
        check_min("build_count", spec.min_builds, false, failures);
        check_min("review_count", spec.min_reviews, false, failures);
        let build_or_review = count("build_count") + count("review_count");
        if build_or_review < spec.min_build_or_review {
            failures.push(format!(
                "live plan structure build_or_review_count={build_or_review} is below required minimum {} for mission {}",
                spec.min_build_or_review, spec.mission_id
            ));
        }
        check_min("contract_count", spec.min_contracts, false, failures);
        check_min(
            "seam_parallel_fanout",
            spec.min_seam_parallel_fanout,
            true,
            failures,
        );
        check_min(
            "wireup_fanin_from_parallel_lanes",
            spec.min_wireup_fanin_lanes,
            true,
            failures,
        );
        if spec.forbid_disconnected_nodes {
            match structure.get("disconnected_nodes").and_then(Value::as_u64) {
                Some(0) => {}
                Some(disconnected) => failures.push(format!(
                    "live plan structure disconnected_nodes={disconnected} must be 0 for mission {}",
                    spec.mission_id
                )),
                None => failures.push(format!(
                    "missing live plan structure field disconnected_nodes for mission {}",
                    spec.mission_id
                )),
            }
        }
    }
}

pub fn golden_oneshot_dag_args() -> Value {
    json!({
        "action": "commit_dag",
        "mission_id": CASE_ONESHOT_MISSION,
        "expected_revision": 0,
        "nodes": [
            { "id": "seam", "title": "Define alpha seam contract", "kind": "seam", "owned_files": ["crates/alpha/src/lib.rs"] },
            { "id": "lane-alpha", "title": "Implement alpha module lane", "kind": "lane", "owned_files": ["crates/alpha/src/engine.rs", "crates/alpha/src/engine_tests.rs"] },
            { "id": "lane-beta", "title": "Implement beta module lane", "kind": "lane", "owned_files": ["crates/beta/src/adapter.rs", "crates/beta/src/adapter_tests.rs"] },
            { "id": "wire-up", "title": "Wire alpha and beta lanes", "kind": "lane", "owned_files": ["crates/alpha/src/wire.rs"] },
            { "id": "build", "title": "Build and verify workspace", "kind": "build", "owned_files": [] },
            { "id": "review", "title": "Review integrated feature", "kind": "review", "owned_files": [] }
        ],
        "contracts": [
            { "name": "alpha_seam", "publisher_node_id": "seam", "version": 1 },
            { "name": "lane_alpha", "publisher_node_id": "lane-alpha", "version": 1 },
            { "name": "lane_beta", "publisher_node_id": "lane-beta", "version": 1 }
        ],
        "edges": [
            { "prerequisite_id": "seam", "dependent_id": "lane-alpha", "required_output": "contract:alpha_seam@>=1" },
            { "prerequisite_id": "seam", "dependent_id": "lane-beta", "required_output": "contract:alpha_seam@>=1" },
            { "prerequisite_id": "lane-alpha", "dependent_id": "wire-up", "required_output": "contract:lane_alpha@>=1" },
            { "prerequisite_id": "lane-beta", "dependent_id": "wire-up", "required_output": "contract:lane_beta@>=1" },
            { "prerequisite_id": "wire-up", "dependent_id": "build", "required_output": "" },
            { "prerequisite_id": "build", "dependent_id": "review", "required_output": "" }
        ]
    })
}

pub fn seed_oneshot_mission_tx(tx: &mut Tx<'_>) {
    if tx.get::<v1::Mission>(CASE_ONESHOT_MISSION).is_none() {
        tx.put(v1::Mission {
            r#ref: Some(tx.make_ref("missions", CASE_ONESHOT_MISSION, 1)),
            project_id: ids::PROJECT_ATLAS.to_owned(),
            root_id: CASE_LEAD.to_owned(),
            title: "One-shot DAG eval mission".to_owned(),
            stage_ref: Some(tx.make_ref("stages", "stage-evals-oneshot", 1)),
            pause_phase: Some(v1::PausePhase::Live as i32),
            owner_epoch: 1,
            ..Default::default()
        });
    }
    tx.internal()
        .missions
        .entry(CASE_ONESHOT_MISSION.to_owned())
        .or_insert_with(|| MissionMeta {
            owner_epoch: 1,
            owner_environment_id: ids::ENV_LOCAL.to_owned(),
            plan_revision: 0,
            ..Default::default()
        });
}

pub async fn seed_oneshot_mission(daemon: &AkortDaemon) -> Result<(), String> {
    daemon
        .host(|tx| {
            seed_oneshot_mission_tx(tx);
            Ok(())
        })
        .await
        .map_err(|e| format!("seed oneshot mission: {e}"))?
        .map_err(|e| format!("seed oneshot mission: {e:?}"))
}

// Runs on a dedicated thread with a current-thread runtime so callers inside `#[tokio::test]` never panic.
pub fn capture_golden_plan_validation(case: &Case, args: &Value) -> Value {
    let mission_id = case
        .expect
        .live_plan_grade
        .as_ref()
        .map_or_else(|| CASE_ONESHOT_MISSION.to_owned(), |s| s.mission_id.clone());
    if mission_id == CASE_ONESHOT_MISSION && *args == golden_oneshot_dag_args() {
        static GOLDEN_VALIDATION: OnceLock<Value> = OnceLock::new();
        return GOLDEN_VALIDATION
            .get_or_init(|| run_live_plan_validation(&case.name, &mission_id, args))
            .clone();
    }
    run_live_plan_validation(&case.name, &mission_id, args)
}

fn run_live_plan_validation(case_name: &str, mission_id: &str, args: &Value) -> Value {
    let case_name = case_name.to_owned();
    let mission_id = mission_id.to_owned();
    let args = args.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime for golden plan validation");
        rt.block_on(async move {
            let dir =
                StateDir::new(&format!("golden-plan-{case_name}")).expect("golden plan state dir");
            let daemon = AkortDaemon::open(DaemonConfig::new(dir.path()).with_atlas_seed())
                .expect("open golden plan daemon");
            seed_oneshot_mission(&daemon)
                .await
                .expect("seed oneshot mission");
            let committed =
                dispatch_builtin_tool(&daemon, &Actor::owner(), "akort.plan_manage", args)
                    .await
                    .expect("golden commit_dag dispatch");
            assert!(
                !committed.is_error,
                "golden commit_dag returned error: {}",
                committed.payload
            );
            let validation = daemon
                .read(|state| capture_live_plan_validation(state, &mission_id))
                .expect("golden validate_plan");
            daemon.shutdown();
            validation
        })
    })
    .join()
    .expect("golden plan validation thread panicked")
}
