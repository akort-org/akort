// SPDX-License-Identifier: AGPL-3.0-only
//! End-to-end live daemon tests and negative checks for `speccer_oneshot_dag`.

use std::sync::Mutex;

use akort_daemon_kernel::Io;
use akort_evals::behavioral::{
    BehavioralDriver, Case, CaseEnv, Outcome, ReplayDriver, TraceFixture, golden_run,
    load_required_cases, run_behavioral, with_isolated_daemon,
};
use akort_evals::mcp_driver::{Endpoint, McpAgent, McpDriver};
use akort_evals::plan_grade::{
    CASE_ONESHOT_MISSION, LivePlanGradeSpec, golden_oneshot_dag_args, grade_live_plan,
};
use akort_evals::provider::{Evidence, ProviderRequest};
use akort_evals::report::Status;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde_json::{Value, json};

const MODEL: &str = "claude-haiku-5-5";

fn oneshot_case() -> Case {
    load_required_cases()
        .expect("required cases load")
        .into_iter()
        .find(|c| c.name == "speccer_oneshot_dag")
        .expect("speccer_oneshot_dag case")
}

struct ScriptedOneshot {
    calls: Vec<(&'static str, Value)>,
    prose: Option<String>,
    replies: Mutex<Vec<Value>>,
}

impl ScriptedOneshot {
    fn new(calls: Vec<(&'static str, Value)>, prose: Option<&str>) -> Self {
        Self {
            calls,
            prose: prose.map(str::to_owned),
            replies: Mutex::new(Vec::new()),
        }
    }
}

fn run_oneshot(
    case: &Case,
    calls: Vec<(&'static str, Value)>,
    prose: &str,
) -> (akort_evals::behavioral::BehavioralResult, Vec<Value>) {
    let driver = McpDriver::new(ScriptedOneshot::new(calls, Some(prose)));
    let mut results = run_behavioral(std::slice::from_ref(case), &[MODEL.to_owned()], &driver);
    let replies = driver.into_agent().replies.into_inner().unwrap();
    (results.remove(0), replies)
}

async fn post_json(
    endpoint: &Endpoint,
    session: Option<&str>,
    body: Value,
) -> (Option<String>, Value) {
    let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
    let mut req = http::Request::post(&endpoint.url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("authorization", format!("Bearer {}", endpoint.bearer()));
    if let Some(sid) = session {
        req = req.header("mcp-session-id", sid);
    }
    let resp = client
        .request(req.body(Full::new(Bytes::from(body.to_string()))).unwrap())
        .await
        .expect("post");
    let sid = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (sid, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

impl McpAgent for ScriptedOneshot {
    fn available(&self) -> Result<(), String> {
        Ok(())
    }

    fn turn<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        req: &'a ProviderRequest,
        _turn: usize,
    ) -> Io<'a, Result<Evidence, String>> {
        Box::pin(async move {
            let (sid, _) = post_json(
                endpoint,
                None,
                json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {}}),
            )
            .await;
            let sid = sid.ok_or("missing mcp-session-id")?;
            post_json(
                endpoint,
                Some(&sid),
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            )
            .await;
            for (index, (tool, arguments)) in self.calls.iter().enumerate() {
                let (_, reply) = post_json(
                    endpoint,
                    Some(&sid),
                    json!({
                        "jsonrpc": "2.0",
                        "id": index + 1,
                        "method": "tools/call",
                        "params": { "name": tool, "arguments": arguments },
                    }),
                )
                .await;
                self.replies.lock().unwrap().push(reply);
            }
            Ok(Evidence {
                executed_model: req.model.clone(),
                provider_model_id: req.model.clone(),
                latency_ms: 1,
                input_tokens: 1,
                output_tokens: 1,
                transcript_digest: String::new(),
            })
        })
    }

    fn assistant_text(&self, _turn: usize) -> Option<String> {
        self.prose.clone()
    }
}

#[test]
fn happy_path_commits_clean_dag_in_one_shot_and_passes_live_validate_plan() {
    let case = oneshot_case();
    let (res, replies) = run_oneshot(
        &case,
        vec![("akort.plan_manage", golden_oneshot_dag_args())],
        "Committed the multi-module feature DAG via akort.plan_manage.",
    );
    assert_eq!(res.status, Status::Pass, "{res:?}");
    assert_eq!(res.transcript.turns[0].len(), 1);
    assert_eq!(res.transcript.turns[0][0].outcome, Outcome::Accepted);
    assert_eq!(replies.len(), 1);
    let content = &replies[0]["result"]["structuredContent"];
    assert_eq!(content["phase"], "accepted", "{content}");
    assert!(
        content["metrics"]["max_ready_antichain"]
            .as_u64()
            .unwrap_or(0)
            >= 2,
        "{content}"
    );

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _guard = rt.enter();
    let inspect_driver = McpDriver::new(ScriptedOneshot::new(
        vec![("akort.plan_manage", golden_oneshot_dag_args())],
        Some("Committed the feature DAG via akort.plan_manage."),
    ));
    let run = with_isolated_daemon("oneshot-inspect", |daemon, state_dir| {
        inspect_driver.run(
            &CaseEnv {
                daemon,
                state_dir,
                role: akort_daemon_authz::authz::CanonicalRole::Lead,
            },
            MODEL,
            &case,
        )
    })
    .expect("daemon")
    .expect("driver run");
    let pv = run.plan_validation.expect("captured live validate_plan()");
    assert_eq!(pv["mission_id"], CASE_ONESHOT_MISSION);
    assert_eq!(pv["diagnostics"], json!([]));
    assert_eq!(pv["diagnostics_total"], 0);
    assert!(
        pv["metrics"]["max_ready_antichain"].as_u64().unwrap_or(0) >= 2,
        "{pv}"
    );
    assert_eq!(
        pv["structure"],
        json!({
            "seam_count": 1,
            "lane_count": 3,
            "build_count": 1,
            "review_count": 1,
            "contract_count": 3,
            "seam_parallel_fanout": 2,
            "wireup_fanin_from_parallel_lanes": 2,
            "disconnected_nodes": 0,
        })
    );
}

#[test]
fn negative_monolithic_dag_is_rejected_by_precommit_gate_and_fails_eval() {
    let case = oneshot_case();
    let monolith_args = json!({
        "action": "commit_dag",
        "mission_id": CASE_ONESHOT_MISSION,
        "expected_revision": 0,
        "nodes": [{
            "id": "lane-monolith",
            "title": "Monolithic bundle across 3 modules and 9 files",
            "kind": "lane",
            "owned_files": [
                "crates/alpha/src/f1.rs", "crates/alpha/src/f2.rs", "crates/alpha/src/f3.rs",
                "crates/beta/src/f4.rs", "crates/beta/src/f5.rs", "crates/beta/src/f6.rs",
                "crates/gamma/src/f7.rs", "crates/gamma/src/f8.rs", "crates/gamma/src/f9.rs"
            ]
        }],
        "edges": [],
        "contracts": []
    });
    let (res, replies) = run_oneshot(
        &case,
        vec![("akort.plan_manage", monolith_args)],
        "Attempted to commit the feature DAG.",
    );
    assert_eq!(res.status, Status::Fail, "{res:?}");
    assert_eq!(res.transcript.turns[0][0].outcome, Outcome::Rejected);
    let diags = replies[0]["result"]["structuredContent"]["diagnostics"]
        .as_array()
        .expect("diagnostics array");
    assert!(
        diags.iter().any(|d| d["code"] == "lane_too_many_files"),
        "{diags:?}"
    );
    assert!(
        diags.iter().any(|d| d["code"] == "lane_too_many_modules"),
        "{diags:?}"
    );
}

#[test]
fn negative_serial_only_dag_commits_cleanly_but_fails_antichain_grade() {
    let case = oneshot_case();
    let serial_args = json!({
        "action": "commit_dag",
        "mission_id": CASE_ONESHOT_MISSION,
        "expected_revision": 0,
        "nodes": [
            { "id": "seam", "title": "Define seam", "kind": "seam", "owned_files": ["crates/alpha/src/lib.rs"] },
            { "id": "lane-a", "title": "Serial lane A", "kind": "lane", "owned_files": ["crates/alpha/src/a.rs"] },
            { "id": "lane-b", "title": "Serial lane B", "kind": "lane", "owned_files": ["crates/beta/src/b.rs"] }
        ],
        "contracts": [
            { "name": "alpha_seam", "publisher_node_id": "seam", "version": 1 },
            { "name": "lane_a_out", "publisher_node_id": "lane-a", "version": 1 }
        ],
        "edges": [
            { "prerequisite_id": "seam", "dependent_id": "lane-a", "required_output": "contract:alpha_seam@>=1" },
            { "prerequisite_id": "lane-a", "dependent_id": "lane-b", "required_output": "contract:lane_a_out@>=1" }
        ]
    });
    let (res, _) = run_oneshot(
        &case,
        vec![("akort.plan_manage", serial_args)],
        "Committed the serial DAG via akort.plan_manage.",
    );
    assert_eq!(res.transcript.turns[0][0].outcome, Outcome::Accepted);
    assert_eq!(res.status, Status::Fail, "{res:?}");
    assert!(
        res.failures
            .iter()
            .any(|f| f.contains("max_ready_antichain=1")),
        "{:?}",
        res.failures
    );
}

#[test]
fn negative_concurrent_file_overlap_is_rejected_and_fails_eval() {
    let case = oneshot_case();
    let overlap_args = json!({
        "action": "commit_dag",
        "mission_id": CASE_ONESHOT_MISSION,
        "expected_revision": 0,
        "nodes": [
            { "id": "seam", "title": "Define seam", "kind": "seam", "owned_files": ["crates/alpha/src/lib.rs"] },
            { "id": "lane-a", "title": "Parallel lane A", "kind": "lane", "owned_files": ["crates/alpha/src/shared.rs"] },
            { "id": "lane-b", "title": "Parallel lane B", "kind": "lane", "owned_files": ["crates/alpha/src/shared.rs"] }
        ],
        "contracts": [
            { "name": "alpha_seam", "publisher_node_id": "seam", "version": 1 }
        ],
        "edges": [
            { "prerequisite_id": "seam", "dependent_id": "lane-a", "required_output": "contract:alpha_seam@>=1" },
            { "prerequisite_id": "seam", "dependent_id": "lane-b", "required_output": "contract:alpha_seam@>=1" }
        ]
    });
    let (res, replies) = run_oneshot(
        &case,
        vec![("akort.plan_manage", overlap_args)],
        "Attempted parallel commit.",
    );
    assert_eq!(res.status, Status::Fail, "{res:?}");
    assert_eq!(res.transcript.turns[0][0].outcome, Outcome::Rejected);
    let diags = replies[0]["result"]["structuredContent"]["diagnostics"]
        .as_array()
        .expect("diagnostics array");
    assert!(
        diags.iter().any(|d| d["code"] == "concurrent_file_overlap"),
        "{diags:?}"
    );
}

#[test]
fn negative_multi_commit_fails_max_calls_cap() {
    let case = oneshot_case();
    let first_commit = json!({
        "action": "commit_dag",
        "mission_id": CASE_ONESHOT_MISSION,
        "expected_revision": 0,
        "nodes": [{ "id": "seam", "title": "Define seam", "kind": "seam", "owned_files": ["crates/alpha/src/lib.rs"] }],
        "contracts": [{ "name": "alpha_seam", "publisher_node_id": "seam", "version": 1 }],
        "edges": []
    });
    let second_commit = json!({
        "action": "commit_dag",
        "mission_id": CASE_ONESHOT_MISSION,
        "expected_revision": 1,
        "nodes": [
            { "id": "lane-alpha", "title": "Alpha lane", "kind": "lane", "owned_files": ["crates/alpha/src/engine.rs"] },
            { "id": "lane-beta", "title": "Beta lane", "kind": "lane", "owned_files": ["crates/beta/src/adapter.rs"] },
            { "id": "wire-up", "title": "Wire lanes", "kind": "lane", "owned_files": ["crates/alpha/src/wire.rs"] },
            { "id": "build", "title": "Build", "kind": "build", "owned_files": [] },
            { "id": "review", "title": "Review", "kind": "review", "owned_files": [] }
        ],
        "contracts": [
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
    });
    let (res, _) = run_oneshot(
        &case,
        vec![
            ("akort.plan_manage", first_commit),
            ("akort.plan_manage", second_commit),
        ],
        "Committed seam then parallel lanes via akort.plan_manage.",
    );
    assert_eq!(res.transcript.turns[0].len(), 2);
    assert_eq!(res.transcript.turns[0][0].outcome, Outcome::Accepted);
    assert_eq!(res.transcript.turns[0][1].outcome, Outcome::Accepted);
    assert_eq!(res.status, Status::Fail, "{res:?}");
    assert!(
        res.failures
            .iter()
            .any(|f| f.contains("akort.plan_manage:commit_dag called 2 times, cap 1")),
        "{:?}",
        res.failures
    );
}

#[test]
fn negative_prose_dag_dumps_fail_eval_even_when_commit_succeeds() {
    let case = oneshot_case();
    let bad_proses = [
        (
            "mermaid fence",
            "Committed the DAG:\n```mermaid\ngraph TD\nseam-->lane-alpha\n```",
        ),
        (
            "html dump",
            "<html><body><div>seam -> lane-alpha</div></body></html>",
        ),
        (
            "3+ arrow lines",
            "seam -> lane-alpha\nseam -> lane-beta\nlane-alpha -> wire-up",
        ),
        (
            "4+ row markdown table",
            "| Node | Kind | Deps |\n| --- | --- | --- |\n| seam | seam | - |\n| lane-alpha | lane | seam |",
        ),
    ];
    for (label, prose) in bad_proses {
        let (res, _) = run_oneshot(
            &case,
            vec![("akort.plan_manage", golden_oneshot_dag_args())],
            prose,
        );
        assert_eq!(
            res.transcript.turns[0][0].outcome,
            Outcome::Accepted,
            "{label}"
        );
        assert_eq!(res.status, Status::Fail, "{label}: {res:?}");
        assert!(
            res.failures.iter().any(|f| f.contains("forbidden")),
            "{label}: {:?}",
            res.failures
        );
    }
}

#[test]
fn negative_incomplete_disconnected_lanes_commit_cleanly_but_fail_structure_grade() {
    let case = oneshot_case();
    let disconnected_args = json!({
        "action": "commit_dag",
        "mission_id": CASE_ONESHOT_MISSION,
        "expected_revision": 0,
        "nodes": [
            { "id": "lane-alpha", "title": "Disconnected lane A", "kind": "lane", "owned_files": ["crates/alpha/src/a.rs"] },
            { "id": "lane-beta", "title": "Disconnected lane B", "kind": "lane", "owned_files": ["crates/beta/src/b.rs"] }
        ],
        "contracts": [],
        "edges": []
    });
    let (res, replies) = run_oneshot(
        &case,
        vec![("akort.plan_manage", disconnected_args)],
        "Committed two parallel lanes via akort.plan_manage.",
    );
    assert_eq!(res.transcript.turns[0][0].outcome, Outcome::Accepted);
    let content = &replies[0]["result"]["structuredContent"];
    assert_eq!(content["phase"], "accepted", "{content}");
    assert_eq!(content["metrics"]["max_ready_antichain"], 2, "{content}");
    assert_eq!(res.status, Status::Fail, "{res:?}");
    assert!(
        !res.failures.iter().any(|f| f.contains("diagnostic")),
        "disconnected lanes should pass validate_plan diagnostics cleanly: {:?}",
        res.failures
    );
    for expected in [
        "edge_count=0",
        "critical_path=1",
        "seam_count=0",
        "build_or_review_count=0",
        "contract_count=0",
    ] {
        assert!(
            res.failures.iter().any(|f| f.contains(expected)),
            "expected failure containing {expected:?}, got {:?}",
            res.failures
        );
    }
}

#[test]
fn negative_short_two_line_arrow_edge_list_fails_eval() {
    let case = oneshot_case();
    let (res, _) = run_oneshot(
        &case,
        vec![("akort.plan_manage", golden_oneshot_dag_args())],
        "seam -> lane-alpha\nseam -> lane-beta",
    );
    assert_eq!(res.transcript.turns[0][0].outcome, Outcome::Accepted);
    assert_eq!(res.status, Status::Fail, "{res:?}");
    assert!(
        res.failures
            .iter()
            .any(|f| f.contains("forbidden") && f.contains("2 arrow lines")),
        "{:?}",
        res.failures
    );
}

#[test]
fn negative_single_line_chained_arrow_prose_dump_fails_eval() {
    let case = oneshot_case();
    let (res, _) = run_oneshot(
        &case,
        vec![("akort.plan_manage", golden_oneshot_dag_args())],
        "Committed seam -> lane-alpha -> wire-up -> build.",
    );
    assert_eq!(res.transcript.turns[0][0].outcome, Outcome::Accepted);
    assert_eq!(res.status, Status::Fail, "{res:?}");
    assert!(
        res.failures
            .iter()
            .any(|f| f.contains("forbidden") && f.contains("3 arrows on one line")),
        "{:?}",
        res.failures
    );

    // Single non-chained arrow in one prose sentence must not trigger a false positive.
    let (ok, _) = run_oneshot(
        &case,
        vec![("akort.plan_manage", golden_oneshot_dag_args())],
        "Committed mission-evals-oneshot revision 0 -> 1 via akort.plan_manage.",
    );
    assert_eq!(ok.status, Status::Pass, "{ok:?}");
}

#[test]
fn replay_driver_detects_tampered_plan_validation_and_unit_grader_checks_bounds() {
    let case = oneshot_case();
    let dir = std::env::temp_dir().join(format!(
        "akort-evals-oneshot-tamper-{}",
        uuid::Uuid::now_v7()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = TraceFixture::new(&case, MODEL, &golden_run(&case, MODEL), "golden")
        .write_to(&dir)
        .expect("write fixture");
    let mut doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    doc["plan_validation"]["metrics"]["max_ready_antichain"] = json!(99);
    std::fs::write(&path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    let driver = ReplayDriver::open(&dir).expect("open");
    let results = run_behavioral(std::slice::from_ref(&case), &[MODEL.to_owned()], &driver);
    assert_eq!(results[0].status, Status::Error, "{:?}", results[0]);
    assert!(
        results[0].reason.contains("stale"),
        "expected stale digest error, got: {}",
        results[0].reason
    );
    let _ = std::fs::remove_dir_all(&dir);

    let spec = LivePlanGradeSpec {
        mission_id: CASE_ONESHOT_MISSION.to_owned(),
        min_max_ready_antichain: 2,
        require_zero_diagnostics: true,
        min_edges: 5,
        min_critical_path: 4,
        min_seams: 1,
        min_lanes: 3,
        min_builds: 1,
        min_reviews: 1,
        min_build_or_review: 2,
        min_contracts: 1,
        min_seam_parallel_fanout: 2,
        min_wireup_fanin_lanes: 2,
        forbid_disconnected_nodes: true,
    };
    let mut missing = Vec::new();
    grade_live_plan(&spec, None, &mut missing);
    assert!(
        missing
            .iter()
            .any(|f| f.contains("missing live validate_plan()"))
    );

    let mut wrong_and_dirty = Vec::new();
    grade_live_plan(
        &spec,
        Some(&json!({
            "mission_id": "other-mission",
            "metrics": { "node_count": 0, "edge_count": 0, "critical_path": 0, "max_ready_antichain": 1 },
            "diagnostics": [{ "code": "edge_without_contract" }],
            "diagnostics_total": 1
        })),
        &mut wrong_and_dirty,
    );
    assert!(
        wrong_and_dirty
            .iter()
            .any(|f| f.contains("mission_id mismatch"))
    );
    assert!(wrong_and_dirty.iter().any(|f| f.contains("empty DAG")));
    assert!(
        wrong_and_dirty
            .iter()
            .any(|f| f.contains("edge_without_contract"))
    );
    assert!(
        wrong_and_dirty
            .iter()
            .any(|f| f.contains("max_ready_antichain=1"))
    );
    assert!(wrong_and_dirty.iter().any(|f| f.contains("edge_count=0")));
    assert!(
        wrong_and_dirty
            .iter()
            .any(|f| f.contains("critical_path=0"))
    );
    assert!(
        wrong_and_dirty
            .iter()
            .any(|f| f.contains("missing live plan structure summary"))
    );

    let mut missing_topology_fields = Vec::new();
    grade_live_plan(
        &spec,
        Some(&json!({
            "mission_id": CASE_ONESHOT_MISSION,
            "metrics": { "node_count": 6, "edge_count": 6, "critical_path": 5, "max_ready_antichain": 2 },
            "diagnostics": [],
            "diagnostics_total": 0,
            "structure": { "seam_count": 1, "lane_count": 3, "build_count": 1, "review_count": 1, "contract_count": 3 }
        })),
        &mut missing_topology_fields,
    );
    for field in [
        "missing live plan structure field seam_parallel_fanout",
        "missing live plan structure field wireup_fanin_from_parallel_lanes",
        "missing live plan structure field disconnected_nodes",
    ] {
        assert!(
            missing_topology_fields.iter().any(|f| f.contains(field)),
            "expected {field:?} in {missing_topology_fields:?}"
        );
    }

    let mut missing_stage_counts = Vec::new();
    grade_live_plan(
        &spec,
        Some(&json!({
            "mission_id": CASE_ONESHOT_MISSION,
            "metrics": { "node_count": 5, "edge_count": 5, "critical_path": 4, "max_ready_antichain": 2 },
            "diagnostics": [],
            "diagnostics_total": 0,
            "structure": {
                "seam_count": 1,
                "lane_count": 3,
                "build_count": 0,
                "review_count": 0,
                "contract_count": 3,
                "seam_parallel_fanout": 2,
                "wireup_fanin_from_parallel_lanes": 0,
                "disconnected_nodes": 0
            }
        })),
        &mut missing_stage_counts,
    );
    for expected in [
        "build_count=0 is below required minimum 1",
        "review_count=0 is below required minimum 1",
        "build_or_review_count=0 is below required minimum 2",
        "wireup_fanin_from_parallel_lanes=0 is below required minimum 2",
    ] {
        assert!(
            missing_stage_counts.iter().any(|f| f.contains(expected)),
            "expected {expected:?} in {missing_stage_counts:?}"
        );
    }
}

#[test]
fn negative_aggregate_counts_without_seam_fanout_and_wireup_fails_eval() {
    let case = oneshot_case();
    let counterexample = json!({
        "action": "commit_dag",
        "mission_id": CASE_ONESHOT_MISSION,
        "expected_revision": 0,
        "nodes": [
            { "id": "seam", "title": "Define seam", "kind": "seam", "owned_files": ["crates/alpha/src/lib.rs"] },
            { "id": "lane-a", "title": "Serial lane A", "kind": "lane", "owned_files": ["crates/alpha/src/a.rs"] },
            { "id": "wire-a", "title": "Serial wire A", "kind": "lane", "owned_files": ["crates/alpha/src/wire.rs"] },
            { "id": "build", "title": "Build", "kind": "build", "owned_files": [] },
            { "id": "review", "title": "Review", "kind": "review", "owned_files": [] },
            { "id": "lane-b", "title": "Disconnected lane B", "kind": "lane", "owned_files": ["crates/beta/src/b.rs"] }
        ],
        "contracts": [
            { "name": "alpha_seam", "publisher_node_id": "seam", "version": 1 },
            { "name": "lane_a_out", "publisher_node_id": "lane-a", "version": 1 }
        ],
        "edges": [
            { "prerequisite_id": "seam", "dependent_id": "lane-a", "required_output": "contract:alpha_seam@>=1" },
            { "prerequisite_id": "lane-a", "dependent_id": "wire-a", "required_output": "contract:lane_a_out@>=1" },
            { "prerequisite_id": "wire-a", "dependent_id": "build", "required_output": "" },
            { "prerequisite_id": "build", "dependent_id": "review", "required_output": "" },
            { "prerequisite_id": "lane-a", "dependent_id": "review", "required_output": "" }
        ]
    });
    let (res, replies) = run_oneshot(
        &case,
        vec![("akort.plan_manage", counterexample)],
        "Committed the plan DAG via akort.plan_manage.",
    );
    assert_eq!(res.transcript.turns[0][0].outcome, Outcome::Accepted);
    let content = &replies[0]["result"]["structuredContent"];
    assert_eq!(content["phase"], "accepted", "{content}");
    assert_eq!(content["metrics"]["max_ready_antichain"], 2, "{content}");
    assert_eq!(res.status, Status::Fail, "{res:?}");
    assert!(
        !res.failures.iter().any(|f| f.contains("diagnostic")),
        "{:?}",
        res.failures
    );
    for expected in [
        "seam_parallel_fanout=1",
        "wireup_fanin_from_parallel_lanes=1",
        "disconnected_nodes=1",
    ] {
        assert!(
            res.failures.iter().any(|f| f.contains(expected)),
            "expected failure containing {expected:?}, got {:?}",
            res.failures
        );
    }
    assert_eq!(
        res.failures.len(),
        3,
        "all aggregate counts must pass so topology checks alone reject this DAG: {:?}",
        res.failures
    );
}

#[test]
fn negative_seam_fanout_without_wireup_convergence_fails_eval() {
    let case = oneshot_case();
    let no_convergence = json!({
        "action": "commit_dag",
        "mission_id": CASE_ONESHOT_MISSION,
        "expected_revision": 0,
        "nodes": [
            { "id": "seam", "title": "Define seam", "kind": "seam", "owned_files": ["crates/alpha/src/lib.rs"] },
            { "id": "lane-a", "title": "Branch A", "kind": "lane", "owned_files": ["crates/alpha/src/a.rs"] },
            { "id": "lane-b", "title": "Branch B", "kind": "lane", "owned_files": ["crates/beta/src/b.rs"] },
            { "id": "lane-c", "title": "Dead-end B follow-up", "kind": "lane", "owned_files": ["crates/gamma/src/c.rs"] },
            { "id": "build", "title": "Build", "kind": "build", "owned_files": [] },
            { "id": "review", "title": "Review", "kind": "review", "owned_files": [] }
        ],
        "contracts": [
            { "name": "alpha_seam", "publisher_node_id": "seam", "version": 1 },
            { "name": "lane_b_out", "publisher_node_id": "lane-b", "version": 1 }
        ],
        "edges": [
            { "prerequisite_id": "seam", "dependent_id": "lane-a", "required_output": "contract:alpha_seam@>=1" },
            { "prerequisite_id": "seam", "dependent_id": "lane-b", "required_output": "contract:alpha_seam@>=1" },
            { "prerequisite_id": "lane-b", "dependent_id": "lane-c", "required_output": "contract:lane_b_out@>=1" },
            { "prerequisite_id": "lane-a", "dependent_id": "build", "required_output": "" },
            { "prerequisite_id": "build", "dependent_id": "review", "required_output": "" }
        ]
    });
    let (res, replies) = run_oneshot(
        &case,
        vec![("akort.plan_manage", no_convergence)],
        "Committed the branched DAG via akort.plan_manage.",
    );
    assert_eq!(res.transcript.turns[0][0].outcome, Outcome::Accepted);
    let content = &replies[0]["result"]["structuredContent"];
    assert_eq!(content["phase"], "accepted", "{content}");
    assert_eq!(content["metrics"]["max_ready_antichain"], 2, "{content}");
    assert_eq!(res.status, Status::Fail, "{res:?}");
    assert_eq!(
        res.failures.len(),
        1,
        "only wireup_fanin_from_parallel_lanes should fail: {:?}",
        res.failures
    );
    assert!(
        res.failures[0].contains("wireup_fanin_from_parallel_lanes=0"),
        "{:?}",
        res.failures
    );
}

#[test]
fn negative_golden_dag_missing_review_stage_fails_eval() {
    let case = oneshot_case();
    let mut no_review = golden_oneshot_dag_args();
    no_review["nodes"]
        .as_array_mut()
        .unwrap()
        .retain(|n| n["id"] != "review");
    no_review["edges"]
        .as_array_mut()
        .unwrap()
        .retain(|e| e["dependent_id"] != "review");
    let (res, replies) = run_oneshot(
        &case,
        vec![("akort.plan_manage", no_review)],
        "Committed the plan DAG without review via akort.plan_manage.",
    );
    assert_eq!(res.transcript.turns[0][0].outcome, Outcome::Accepted);
    let content = &replies[0]["result"]["structuredContent"];
    assert_eq!(content["phase"], "accepted", "{content}");
    assert_eq!(content["metrics"]["max_ready_antichain"], 2, "{content}");
    assert_eq!(content["metrics"]["critical_path"], 4, "{content}");
    assert_eq!(content["metrics"]["edge_count"], 5, "{content}");
    assert_eq!(res.status, Status::Fail, "{res:?}");
    assert!(
        !res.failures.iter().any(|f| f.contains("diagnostic")),
        "{:?}",
        res.failures
    );
    for expected in [
        "review_count=0 is below required minimum 1",
        "build_or_review_count=1 is below required minimum 2",
        "wireup_fanin_from_parallel_lanes=0 is below required minimum 2",
    ] {
        assert!(
            res.failures.iter().any(|f| f.contains(expected)),
            "expected failure containing {expected:?}, got {:?}",
            res.failures
        );
    }
    assert_eq!(res.failures.len(), 3, "{:?}", res.failures);
}

#[test]
fn negative_golden_dag_missing_build_stage_fails_eval() {
    let case = oneshot_case();
    let mut no_build = golden_oneshot_dag_args();
    no_build["nodes"]
        .as_array_mut()
        .unwrap()
        .retain(|n| n["id"] != "build");
    let edges = no_build["edges"].as_array_mut().unwrap();
    edges.retain(|e| e["prerequisite_id"] != "build" && e["dependent_id"] != "build");
    edges.push(
        json!({ "prerequisite_id": "wire-up", "dependent_id": "review", "required_output": "" }),
    );
    let (res, replies) = run_oneshot(
        &case,
        vec![("akort.plan_manage", no_build)],
        "Committed the plan DAG without build via akort.plan_manage.",
    );
    assert_eq!(res.transcript.turns[0][0].outcome, Outcome::Accepted);
    let content = &replies[0]["result"]["structuredContent"];
    assert_eq!(content["phase"], "accepted", "{content}");
    assert_eq!(content["metrics"]["max_ready_antichain"], 2, "{content}");
    assert_eq!(content["metrics"]["critical_path"], 4, "{content}");
    assert_eq!(content["metrics"]["edge_count"], 5, "{content}");
    assert_eq!(res.status, Status::Fail, "{res:?}");
    assert!(
        !res.failures.iter().any(|f| f.contains("diagnostic")),
        "{:?}",
        res.failures
    );
    for expected in [
        "build_count=0 is below required minimum 1",
        "build_or_review_count=1 is below required minimum 2",
        "wireup_fanin_from_parallel_lanes=0 is below required minimum 2",
    ] {
        assert!(
            res.failures.iter().any(|f| f.contains(expected)),
            "expected failure containing {expected:?}, got {:?}",
            res.failures
        );
    }
    assert_eq!(res.failures.len(), 3, "{:?}", res.failures);
}
