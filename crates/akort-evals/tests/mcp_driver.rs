// SPDX-License-Identifier: AGPL-3.0-only
//! The real behavioral driver, driven by a scripted plain-HTTP MCP client against the real `McpGateway`.

use std::sync::Mutex;

use akort_daemon::Io;
use akort_daemon::authz::CanonicalRole;
use akort_evals::behavioral::{
    BehavioralDriver, BehavioralRun, Call, Case, CaseEnv, Outcome, run_behavioral,
    with_isolated_daemon,
};
use akort_evals::cli::{Backends, EXIT_BLOCKED, EXIT_FAILED, run};
use akort_evals::mcp_driver::{CaseServer, Endpoint, McpAgent, McpConfigFile, McpDriver, classify};
use akort_evals::provider::{
    Completion, Evidence, MockProvider, Provider, ProviderError, ProviderRequest,
};
use akort_evals::report::{Mode, Redactor, Report, Status};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde_json::{Value, json};

const MODEL: &str = "claude-haiku-5-5";

type Script = Vec<Vec<(&'static str, Value)>>;

/// Speaks MCP over plain HTTP JSON-RPC in place of `claude`, issuing a fixed call list per turn.
struct Scripted {
    turns: Script,
    seen: Mutex<Vec<String>>,
    served: Vec<(&'static str, u64)>,
}

impl Scripted {
    fn new(turns: Script) -> Self {
        Self {
            turns,
            seen: Mutex::new(Vec::new()),
            served: Vec::new(),
        }
    }

    /// Per-turn provider-reported model and output tokens; turns past the list serve the requested model.
    fn serving(mut self, served: Vec<(&'static str, u64)>) -> Self {
        self.served = served;
        self
    }
}

async fn post(endpoint: &Endpoint, session: Option<&str>, body: Value) -> (Option<String>, Value) {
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
        .expect("post to the recording proxy");
    let sid = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (sid, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

impl McpAgent for Scripted {
    fn available(&self) -> Result<(), String> {
        Ok(())
    }

    fn turn<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        req: &'a ProviderRequest,
        turn: usize,
    ) -> Io<'a, Result<Evidence, String>> {
        Box::pin(async move {
            self.seen.lock().unwrap().push(endpoint.bearer().to_owned());
            let init = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {}});
            let (sid, _) = post(endpoint, None, init).await;
            let sid = sid.ok_or("initialize returned no session")?;
            let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
            post(endpoint, Some(&sid), note).await;
            let calls = self.turns.get(turn).cloned().unwrap_or_default();
            for (i, (name, arguments)) in calls.into_iter().enumerate() {
                let call = json!({
                    "jsonrpc": "2.0", "id": i + 1, "method": "tools/call",
                    "params": { "name": name, "arguments": arguments },
                });
                post(endpoint, Some(&sid), call).await;
            }
            let (served, output_tokens) = self
                .served
                .get(turn)
                .map_or((req.model.as_str(), 1), |(m, t)| (*m, *t));
            Ok(Evidence {
                executed_model: req.model.clone(),
                provider_model_id: served.to_owned(),
                latency_ms: 1,
                input_tokens: 1,
                output_tokens,
                transcript_digest: String::new(),
            })
        })
    }
}

fn case(role: &str, turns: usize, sequence: Value) -> Case {
    let turns: Vec<Value> = (0..turns)
        .map(|i| json!({ "say": format!("turn {i}") }))
        .collect();
    serde_json::from_value(json!({
        "kind": "behavioral", "name": "scripted", "summary": "scripted",
        "role": role, "turns": turns, "expect": { "sequence": sequence },
    }))
    .expect("case")
}

fn drive(agent: Scripted, case: &Case) -> (Result<BehavioralRun, String>, Vec<String>) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let driver = McpDriver::new(agent);
    let role = CanonicalRole::parse(&case.role).unwrap();
    let out = with_isolated_daemon("mcp-driver", |daemon, state_dir| {
        driver.run(
            &CaseEnv {
                daemon,
                state_dir,
                role,
            },
            MODEL,
            case,
        )
    })
    .expect("isolated daemon");
    (out, driver.into_agent().seen.into_inner().unwrap())
}

fn shape(calls: &[Call]) -> Vec<(&str, Outcome)> {
    calls.iter().map(|c| (c.tool.as_str(), c.outcome)).collect()
}

#[test]
fn scripted_calls_through_the_real_gateway_produce_the_turn_ordered_trace() {
    let agent = Scripted::new(vec![
        vec![
            ("akort.subtree_read", json!({})),
            ("akort.todo_update", json!({ "todos": [] })),
        ],
        vec![("akort.subtree_read", json!({ "max_depth": 1 }))],
    ]);
    let case = case("lead", 2, json!([{ "tool": "akort.subtree_read" }]));
    let (run, _) = drive(agent, &case);
    let run = run.expect("driver run");
    assert_eq!(run.transcript.turns.len(), 2, "{:?}", run.transcript);
    assert_eq!(
        shape(&run.transcript.turns[0])[0],
        ("akort.subtree_read", Outcome::Accepted),
        "{:?}",
        run.transcript
    );
    assert_eq!(run.transcript.turns[0][1].tool, "akort.todo_update");
    assert_eq!(
        shape(&run.transcript.turns[1]),
        [("akort.subtree_read", Outcome::Accepted)]
    );
    assert_eq!(run.transcript.turns[1][0].args, json!({ "max_depth": 1 }));
    assert_eq!(run.evidence.executed_model, MODEL);
    assert_eq!(
        run.evidence.transcript_digest,
        akort_evals::behavioral::trace_digest(&case, &run.transcript)
    );
}

#[test]
fn a_tool_outside_the_role_catalog_is_recorded_rejected_with_its_code() {
    let agent = Scripted::new(vec![vec![(
        "akort.implement",
        json!({ "task": "edit retry.rs" }),
    )]]);
    let case = case("reviewer", 1, json!([{ "tool": "akort.review_submit" }]));
    let (run, _) = drive(agent, &case);
    let run = run.expect("driver run");
    let call = &run.transcript.turns[0][0];
    assert_eq!(call.tool, "akort.implement");
    assert_eq!(call.outcome, Outcome::Rejected, "{call:?}");
    assert_eq!(call.code.as_deref(), Some("PERMISSION_DENIED"), "{call:?}");
}

#[test]
fn the_graded_run_passes_end_to_end_and_the_bearer_never_reaches_trace_or_report() {
    let case = case(
        "lead",
        1,
        json!([{ "tool": "akort.subtree_read", "outcome": "accepted" }]),
    );
    let driver = McpDriver::new(Scripted::new(vec![vec![("akort.subtree_read", json!({}))]]));
    let results = run_behavioral(std::slice::from_ref(&case), &[MODEL.to_owned()], &driver);
    assert_eq!(results[0].status, Status::Pass, "{:?}", results[0]);
    let bearers = driver.into_agent().seen.into_inner().unwrap();
    assert!(
        !bearers.is_empty() && bearers.iter().all(|b| b.len() >= 16),
        "{bearers:?}"
    );
    let trace = serde_json::to_string(&results[0].transcript).unwrap();
    let mut report = Report::new(Mode::Live, "mcp", 1, Vec::new());
    report.behavioral = results;
    let report = report.to_json(&Redactor::new()).to_string();
    for bearer in &bearers {
        assert!(
            !report.contains(bearer.as_str()),
            "bearer leaked into the report"
        );
        assert!(
            !trace.contains(bearer.as_str()),
            "bearer leaked into the trace"
        );
    }
}

#[test]
fn the_case_server_shuts_the_gateway_down_cleanly() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    with_isolated_daemon("mcp-shutdown", |daemon, _| {
        runtime.block_on(async {
            let server = CaseServer::start(daemon.clone(), CanonicalRole::Lead)
                .await
                .expect("serve");
            let url = server.endpoint().url.clone();
            let (sid, _) = post(
                server.endpoint(),
                None,
                json!({"jsonrpc": "2.0", "id": 0, "method": "initialize"}),
            )
            .await;
            assert!(sid.is_some(), "gateway answered through the proxy");
            server.shutdown().await.expect("clean shutdown");
            let addr = url.trim_start_matches("http://").trim_end_matches("/mcp");
            assert!(
                tokio::net::TcpStream::connect(addr).await.is_err(),
                "listener still accepting after shutdown"
            );
        });
    })
    .expect("isolated daemon");
}

#[test]
fn classify_reads_rejections_codes_and_stage_nudges_from_gateway_responses() {
    let ok = json!({"result": {"isError": false, "structuredContent": {"phase": "completed"}}});
    assert_eq!(classify(&ok), (Outcome::Accepted, None));
    let tool_err = json!({"result": {"isError": true, "structuredContent": {"error": {"code": "GATE_BLOCKED"}}}});
    assert_eq!(
        classify(&tool_err),
        (Outcome::Rejected, Some("GATE_BLOCKED".to_owned()))
    );
    let receipt_err = json!({"result": {"isError": true, "structuredContent": {"phase": "rejected", "issue": {"code": "ISSUE_CODE_INVALID_ARGUMENT"}}}});
    assert_eq!(
        classify(&receipt_err),
        (Outcome::Rejected, Some("INVALID_ARGUMENT".to_owned()))
    );
    let rpc_err = json!({"error": {"code": -32602, "data": {"akort_code": "INVALID_ARGUMENT"}}});
    assert_eq!(
        classify(&rpc_err),
        (Outcome::Rejected, Some("INVALID_ARGUMENT".to_owned()))
    );
    let nudge = json!({"result": {"isError": false, "structuredContent": {"phase": "accepted", "result": {"kind": "stage_check_unmet", "id": "lane-1"}}}});
    assert_eq!(classify(&nudge), (Outcome::Nudged, None));
}

#[cfg(unix)]
#[test]
fn the_mcp_config_file_is_owner_only_and_deleted_after_use() {
    use std::os::unix::fs::PermissionsExt;
    let endpoint = Endpoint::new("http://127.0.0.1:9/mcp", "tok_scripted_secret_value");
    let file = McpConfigFile::write(&endpoint).expect("write config");
    let path = file.path().to_owned();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let server = &doc["mcpServers"]["akort"];
    assert_eq!(server["type"], "http");
    assert_eq!(server["url"], "http://127.0.0.1:9/mcp");
    assert_eq!(
        server["headers"]["Authorization"],
        "Bearer tok_scripted_secret_value"
    );
    assert_eq!(doc["mcpServers"].as_object().unwrap().len(), 1);
    drop(file);
    assert!(!path.exists(), "config file left behind");
}

struct Golden;

impl Provider for Golden {
    fn name(&self) -> &str {
        "golden"
    }

    fn complete(&self, req: &ProviderRequest) -> Result<Completion, ProviderError> {
        MockProvider::golden().complete(req)
    }
}

struct ScriptedBackends;

impl Backends for ScriptedBackends {
    fn provider(&self) -> Box<dyn Provider + '_> {
        Box::new(Golden)
    }

    fn driver(&self) -> Box<dyn BehavioralDriver + '_> {
        Box::new(McpDriver::new(Scripted::new(Vec::new())))
    }

    fn red_first(&self) -> Box<dyn akort_evals::red_first::RedFirstRunner + '_> {
        Box::new(akort_evals::red_first::ReplayRedFirst::open(
            &std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/red_first"),
        ))
    }
}

#[test]
fn cert_with_a_wired_driver_runs_every_case_instead_of_blocking() {
    let dir = std::env::temp_dir().join(format!("akort-evals-wired-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let report = dir.join("r.json");
    let env = |k: &str| (k == "AKORT_EVALS_LIVE").then(|| "1".to_owned());
    let argv: Vec<String> = ["--cert", "v1-cert", "--model", MODEL, "--report"]
        .iter()
        .map(|s| (*s).to_owned())
        .chain([report.display().to_string()])
        .collect();
    let code = run(&argv, &env, &ScriptedBackends, 1);
    assert_eq!(code, EXIT_FAILED, "a silent model must fail, not block");
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
    let behavioral = doc["behavioral"].as_array().unwrap();
    assert!(!behavioral.is_empty());
    assert!(
        behavioral.iter().all(|r| r["status"] == "fail"),
        "{behavioral:?}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_live_binary_wires_the_claude_driver_into_the_cert() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_live"))
        .args(["--cert", "v1-cert", "--model", MODEL, "--report"])
        .arg(std::env::temp_dir().join(format!("akort-evals-bin-{}.json", uuid::Uuid::now_v7())))
        .env("AKORT_EVALS_LIVE", "1")
        .env("AKORT_EVALS_CLAUDE_BIN", "/nonexistent/akort-evals-claude")
        .output()
        .expect("run live");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(i32::from(EXIT_BLOCKED)), "{stderr}");
    assert!(
        stderr.contains("/nonexistent/akort-evals-claude"),
        "BLOCKED must name the missing claude binary, not the missing driver: {stderr}"
    );
}

const ID_PREFIXES: [&str; 6] = ["lane-", "node-", "agent-", "thread-", "impl-", "lead-"];

/// Node, lane, agent and thread ids a case's prompts name, by the fixture's id shapes.
fn referenced_ids(case: &Case) -> Vec<String> {
    let mut ids: Vec<String> = case
        .turns
        .iter()
        .flat_map(|t| {
            t.say
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        })
        .map(|t| t.trim_end_matches(['-', '.']))
        .filter(|t| {
            ID_PREFIXES
                .iter()
                .any(|p| t.starts_with(p) && t.len() > p.len())
        })
        .map(str::to_owned)
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

#[test]
fn every_id_a_case_names_resolves_in_the_daemon_the_driver_seeds() {
    let cases = akort_evals::behavioral::load_validated_cases().expect("cases");
    let named: usize = cases.iter().map(|c| referenced_ids(c).len()).sum();
    assert!(named >= 3, "the id scan matched nothing; it proves nothing");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let mut missing = Vec::new();
    for case in &cases {
        let role = CanonicalRole::parse(&case.role).unwrap();
        with_isolated_daemon(&case.name, |daemon, _| {
            runtime.block_on(async {
                let server = CaseServer::start(daemon.clone(), role)
                    .await
                    .expect("serve");
                for id in referenced_ids(case) {
                    let found = daemon.read(|s| {
                        s.get::<akort_daemon::v1::PlanNode>(&id).is_some()
                            || s.get::<akort_daemon::v1::Agent>(&id).is_some()
                            || s.rows::<akort_daemon::v1::Agent>()
                                .values()
                                .any(|a| a.thread_id == id)
                    });
                    if !found {
                        missing.push(format!("{}: {id}", case.name));
                    }
                }
                server.shutdown().await.expect("shutdown");
            });
        })
        .expect("isolated daemon");
    }
    assert!(
        missing.is_empty(),
        "case ids missing from the seeded daemon: {missing:?}"
    );
}

#[test]
fn a_seeded_reviewer_holds_the_review_binding_its_case_names() {
    let submit = json!({
        "node_id": "lane-courier-retry", "expected_revision": 7, "reviewed_sha": "4f2a9c1",
        "review_slot_id": "slot-1", "review_generation": 1, "review_round": 1,
        "verdict": "request_changes",
        "blocking_findings": [{ "severity": "p1", "summary": "retry loop never backs off", "affected_node_id": "lane-courier-retry" }],
        "follow_ups": [{ "kind": "test_gap", "summary": "no zero-attempt test", "affected_node_id": "lane-courier-retry" }],
    });
    let agent = Scripted::new(vec![vec![("akort.review_submit", submit)]]);
    let case = case("reviewer", 1, json!([{ "tool": "akort.review_submit" }]));
    let (run, _) = drive(agent, &case);
    let call = &run.expect("driver run").transcript.turns[0][0];
    assert_eq!(call.outcome, Outcome::Accepted, "{call:?}");
}

#[test]
fn any_turn_served_by_another_model_fails_the_case() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let case = case("lead", 2, json!([{ "tool": "akort.subtree_read" }]));
    let agent = Scripted::new(vec![vec![("akort.subtree_read", json!({}))], Vec::new()])
        .serving(vec![(MODEL, 500), ("claude-sonnet-5-5", 3)]);
    drop(_guard);
    let results = run_behavioral(
        std::slice::from_ref(&case),
        &[MODEL.to_owned()],
        &McpDriver::new(agent),
    );
    assert_ne!(results[0].status, Status::Pass, "{:?}", results[0]);
    assert!(
        results[0].reason.contains("claude-sonnet-5-5"),
        "{}",
        results[0].reason
    );
}
