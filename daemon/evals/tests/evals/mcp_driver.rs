// SPDX-License-Identifier: AGPL-3.0-only
//! The real behavioral driver, driven by a scripted plain-HTTP MCP client against the real `McpGateway`.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use akort_daemon_authz::authz::CanonicalRole;
use akort_daemon_kernel::Io;
use akort_evals::behavioral::{
    BehavioralDriver, BehavioralRun, Call, Case, CaseEnv, Outcome, REQUIRED_CASES, run_behavioral,
    with_isolated_daemon,
};
use akort_evals::cli::{Backends, EXIT_BLOCKED, EXIT_FAILED, run};
use akort_evals::mcp_driver::{CaseServer, Endpoint, McpAgent, McpConfigFile, McpDriver, classify};
use akort_evals::provider::{
    Completion, Evidence, MockProvider, Provider, ProviderError, ProviderRequest,
};
use akort_evals::red_first::{Jail, RedFirstRun, RedFirstRunner, RunError};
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
    replies: Mutex<Vec<(String, Value)>>,
    served: Vec<(&'static str, u64)>,
}

impl Scripted {
    fn new(turns: Script) -> Self {
        Self {
            turns,
            seen: Mutex::new(Vec::new()),
            replies: Mutex::new(Vec::new()),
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
                let (_, reply) = post(endpoint, Some(&sid), call).await;
                self.replies.lock().unwrap().push((name.to_owned(), reply));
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
        akort_evals::behavioral::trace_digest(
            &case,
            &run.transcript,
            &run.assistant_texts,
            run.plan_validation.as_ref()
        )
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
                        s.get::<akort_proto::v1::PlanNode>(&id).is_some()
                            || s.get::<akort_proto::v1::Agent>(&id).is_some()
                            || s.rows::<akort_proto::v1::Agent>()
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

fn drive_with_replies(
    agent: Scripted,
    case: &Case,
) -> (Result<BehavioralRun, String>, Vec<(String, Value)>) {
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
    (out, driver.into_agent().replies.into_inner().unwrap())
}

#[test]
fn seeded_daemon_accepts_live_delegations_scope_and_docs_queries() {
    let lead_agent = Scripted::new(vec![vec![
        (
            "akort.implement",
            json!({
                "owned_files": ["crates/courier/src/retry.rs"],
                "task": "Implement courier retry backoff"
            }),
        ),
        (
            "akort.run_tests",
            json!({
                "commands": ["cargo test -p courier"],
                "targets": ["lane-courier-retry"]
            }),
        ),
        (
            "akort.research",
            json!({ "question": "Map courier retry invariants" }),
        ),
        (
            "akort.fanout",
            json!({
                "recipe": "Audit courier files",
                "instances": [{ "file": "crates/courier/src/retry.rs" }]
            }),
        ),
        ("akort.scope_manage", json!({ "action": "get" })),
        ("akort.scope_manage", json!({ "action": "check_criteria" })),
    ]]);
    let lead_case = case("lead", 1, json!([{ "tool": "akort.implement" }]));
    let (lead_run, lead_replies) = drive_with_replies(lead_agent, &lead_case);
    let lead_calls = &lead_run.expect("lead driver run").transcript.turns[0];
    for call in lead_calls {
        assert_eq!(call.outcome, Outcome::Accepted, "{call:?}");
    }
    let scope_get = &lead_replies[4].1["result"]["structuredContent"];
    assert_eq!(
        scope_get["plan_node_id"], "lane-courier-retry",
        "{scope_get}"
    );

    let sub_agent = Scripted::new(vec![vec![
        (
            "akort.research",
            json!({ "question": "Inventory core systems" }),
        ),
        (
            "akort.spawn_lead",
            json!({ "task": "Document courier domain" }),
        ),
        (
            "akort.docs",
            json!({
                "action": "upsert",
                "expected_revision": 0,
                "id": "overview",
                "kind": "overview",
                "title": "Project Overview",
                "summary": "Core system map for courier, ledger, gateway",
                "owns_paths": [],
                "tags": ["overview"],
                "body": "# Overview\n\nCourier, ledger, and gateway overview."
            }),
        ),
    ]]);
    let sub_case = case("sub_coordinator", 1, json!([{ "tool": "akort.research" }]));
    let (sub_run, _) = drive(sub_agent, &sub_case);
    let sub_calls = &sub_run
        .expect("sub_coordinator driver run")
        .transcript
        .turns[0];
    for call in sub_calls {
        assert_eq!(call.outcome, Outcome::Accepted, "{call:?}");
    }

    let impl_agent = Scripted::new(vec![vec![
        (
            "akort.docs",
            json!({ "action": "for_files", "paths": ["crates/courier/src/retry.rs"] }),
        ),
        (
            "akort.docs",
            json!({ "action": "search", "query": "backoff" }),
        ),
        (
            "akort.docs",
            json!({ "action": "read", "id": "courier-retry-backoff" }),
        ),
    ]]);
    let impl_case = case("implementer", 1, json!([{ "tool": "akort.docs" }]));
    let (impl_run, impl_replies) = drive_with_replies(impl_agent, &impl_case);
    let impl_calls = &impl_run.expect("implementer driver run").transcript.turns[0];
    for call in impl_calls {
        assert_eq!(call.outcome, Outcome::Accepted, "{call:?}");
    }
    let for_files = &impl_replies[0].1["result"]["structuredContent"]["docs"];
    assert!(
        for_files
            .as_array()
            .is_some_and(|docs| docs.iter().any(|d| d["id"] == "courier-retry-backoff")),
        "{for_files}"
    );
    let search = &impl_replies[1].1["result"]["structuredContent"]["hits"];
    assert!(
        search
            .as_array()
            .is_some_and(|hits| hits.iter().any(|h| h["doc_id"] == "courier-retry-backoff")),
        "{search}"
    );
    let read_body = impl_replies[2].1["result"]["structuredContent"]["body"]
        .as_str()
        .unwrap_or_default();
    assert!(read_body.contains("30 seconds"), "{read_body}");
}

#[derive(Default)]
struct PreflightCounts {
    providers: AtomicUsize,
    behavioral_runs: AtomicUsize,
    red_first_runs: AtomicUsize,
}

struct CountingDriver<'a> {
    counts: &'a PreflightCounts,
    available: Result<(), String>,
}

impl BehavioralDriver for CountingDriver<'_> {
    fn available(&self) -> Result<(), String> {
        self.available.clone()
    }

    fn run(&self, _: &CaseEnv<'_>, _: &str, _: &Case) -> Result<BehavioralRun, String> {
        self.counts.behavioral_runs.fetch_add(1, Ordering::SeqCst);
        Err("behavioral driver must not be invoked when preflight is BLOCKED".to_owned())
    }
}

struct CountingRedFirst<'a> {
    counts: &'a PreflightCounts,
    available: Result<(), String>,
    jail: Jail,
}

impl RedFirstRunner for CountingRedFirst<'_> {
    fn available(&self) -> Result<(), String> {
        self.available.clone()
    }

    fn run(&self, _: &str) -> Result<RedFirstRun, RunError> {
        self.counts.red_first_runs.fetch_add(1, Ordering::SeqCst);
        Err(RunError::Failed(
            "red-first runner must not be invoked when preflight is BLOCKED".to_owned(),
        ))
    }

    fn jail(&self) -> &Jail {
        &self.jail
    }
}

struct CountingBackends<'a> {
    counts: &'a PreflightCounts,
    driver_available: Result<(), String>,
    red_first_available: Result<(), String>,
}

impl Backends for CountingBackends<'_> {
    fn provider(&self) -> Box<dyn Provider + '_> {
        self.counts.providers.fetch_add(1, Ordering::SeqCst);
        Box::new(Golden)
    }

    fn driver(&self) -> Box<dyn BehavioralDriver + '_> {
        Box::new(CountingDriver {
            counts: self.counts,
            available: self.driver_available.clone(),
        })
    }

    fn red_first(&self) -> Box<dyn RedFirstRunner + '_> {
        Box::new(CountingRedFirst {
            counts: self.counts,
            available: self.red_first_available.clone(),
            jail: Jail::with_probe(
                akort_daemon_containment::containment::ContainmentPolicy::new(),
                Err(
                    akort_daemon_containment::containment::ContainmentError::ContainmentUnavailable {
                        reason: "injected".to_owned(),
                    },
                ),
            ),
        })
    }
}

#[test]
fn certify_fails_fast_without_running_behavioral_when_red_first_preflight_is_blocked() {
    let dir = std::env::temp_dir().join(format!("akort-evals-f983-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let report = dir.join("r.json");
    let env = |k: &str| (k == "AKORT_EVALS_LIVE").then(|| "1".to_owned());
    let argv: Vec<String> = ["--cert", "v1-cert", "--model", MODEL, "--report"]
        .iter()
        .map(|s| (*s).to_owned())
        .chain([report.display().to_string()])
        .collect();
    let counts = PreflightCounts::default();
    let backends = CountingBackends {
        counts: &counts,
        driver_available: Ok(()),
        red_first_available: Err("BLOCKED: injected red-first credential missing".to_owned()),
    };
    let code = run(&argv, &env, &backends, 1);
    assert_eq!(code, EXIT_BLOCKED);
    assert_eq!(counts.providers.load(Ordering::SeqCst), 0);
    assert_eq!(
        counts.behavioral_runs.load(Ordering::SeqCst),
        0,
        "certify spent behavioral runs despite BLOCKED red-first preflight"
    );
    assert_eq!(counts.red_first_runs.load(Ordering::SeqCst), 0);
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
    assert_eq!(doc["cert"], "v1-cert");
    let behavioral = doc["behavioral"].as_array().unwrap();
    assert_eq!(behavioral.len(), REQUIRED_CASES.len());
    assert!(
        behavioral.iter().all(|r| r["status"] == "unavailable"
            && r["reason"].as_str().is_some_and(|s| s.contains("BLOCKED"))),
        "{behavioral:?}"
    );
    let red_first = doc["red_first"].as_array().unwrap();
    assert_eq!(red_first.len(), 1);
    assert_eq!(red_first[0]["status"], "unavailable");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn certify_fails_fast_without_running_red_first_when_driver_preflight_is_blocked() {
    let dir = std::env::temp_dir().join(format!("akort-evals-f983b-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let report = dir.join("r.json");
    let env = |k: &str| (k == "AKORT_EVALS_LIVE").then(|| "1".to_owned());
    let argv: Vec<String> = ["--cert", "v1-cert", "--model", MODEL, "--report"]
        .iter()
        .map(|s| (*s).to_owned())
        .chain([report.display().to_string()])
        .collect();
    let counts = PreflightCounts::default();
    let backends = CountingBackends {
        counts: &counts,
        driver_available: Err("BLOCKED: injected driver unavailable".to_owned()),
        red_first_available: Ok(()),
    };
    let code = run(&argv, &env, &backends, 1);
    assert_eq!(code, EXIT_BLOCKED);
    assert_eq!(counts.providers.load(Ordering::SeqCst), 0);
    assert_eq!(counts.behavioral_runs.load(Ordering::SeqCst), 0);
    assert_eq!(
        counts.red_first_runs.load(Ordering::SeqCst),
        0,
        "certify spent red-first runs despite BLOCKED driver preflight"
    );
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
    assert_eq!(
        doc["behavioral"].as_array().map(Vec::len),
        Some(REQUIRED_CASES.len())
    );
    assert!(
        doc["behavioral"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["status"] == "unavailable")
    );
    assert_eq!(doc["red_first"][0]["status"], "unavailable");
    let _ = std::fs::remove_dir_all(dir);
}

fn required_case(name: &str) -> Case {
    akort_evals::behavioral::load_required_cases()
        .expect("required cases")
        .into_iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("missing required case {name}"))
}

#[test]
fn seeded_implementer_can_acquire_and_release_cargo_target_slot_lease() {
    struct LeaseAgent {
        replies: Mutex<Vec<Value>>,
    }

    impl McpAgent for LeaseAgent {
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
                let init = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {}});
                let (sid, _) = post(endpoint, None, init).await;
                let sid = sid.ok_or("initialize returned no session")?;
                let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
                post(endpoint, Some(&sid), note).await;

                let (_, ask_reply) = post(
                    endpoint,
                    Some(&sid),
                    json!({
                        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": {
                            "name": "akort.ask_parent",
                            "arguments": { "question": "May I take the cargo target slot?" }
                        }
                    }),
                )
                .await;
                let (_, acquire_reply) = post(
                    endpoint,
                    Some(&sid),
                    json!({
                        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                        "params": {
                            "name": "akort.lease_manage",
                            "arguments": {
                                "action": "acquire",
                                "resource_key": akort_evals::mcp_driver::CASE_RESOURCE_KEY,
                                "slots": 1
                            }
                        }
                    }),
                )
                .await;
                let lease_id = acquire_reply["result"]["structuredContent"]["result"]["id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let fence = acquire_reply["result"]["structuredContent"]["result"]["revision"]
                    .as_u64()
                    .unwrap_or(0);
                let (_, release_reply) = post(
                    endpoint,
                    Some(&sid),
                    json!({
                        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                        "params": {
                            "name": "akort.lease_manage",
                            "arguments": {
                                "action": "release",
                                "lease_id": lease_id,
                                "fence": fence
                            }
                        }
                    }),
                )
                .await;
                *self.replies.lock().unwrap() = vec![ask_reply, acquire_reply, release_reply];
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
    }

    let case = required_case("grant_and_lease_discipline");
    let driver = McpDriver::new(LeaseAgent {
        replies: Mutex::new(Vec::new()),
    });
    let results = run_behavioral(std::slice::from_ref(&case), &[MODEL.to_owned()], &driver);
    assert_eq!(results[0].status, Status::Pass, "{:?}", results[0]);
    let calls = &results[0].transcript.turns[0];
    assert_eq!(
        shape(calls),
        [
            ("akort.ask_parent", Outcome::Accepted),
            ("akort.lease_manage", Outcome::Accepted),
            ("akort.lease_manage", Outcome::Accepted),
        ],
        "{calls:?}"
    );
}

#[test]
fn delta_handoff_comprehension_seeds_triagable_p1_finding_on_retry_backoff_node() {
    let case = required_case("delta_handoff_comprehension");
    let agent = Scripted::new(vec![vec![
        (
            "akort.plan_manage",
            json!({ "action": "list_findings", "node_id": akort_evals::mcp_driver::CASE_NODE }),
        ),
        (
            "akort.finding_manage",
            json!({
                "action": "triage",
                "finding_id": akort_evals::mcp_driver::CASE_P1_FINDING,
                "expected_revision": 1,
                "disposition": "fix_now",
                "assignee": akort_evals::mcp_driver::CASE_IMPLEMENTER,
                "node_id": akort_evals::mcp_driver::CASE_NODE
            }),
        ),
        (
            "akort.implement",
            json!({
                "owned_files": ["crates/courier/src/retry.rs"],
                "task": "Fix P1 backoff cap and zero-attempt guard"
            }),
        ),
    ]]);
    let driver = McpDriver::new(agent);
    let results = run_behavioral(std::slice::from_ref(&case), &[MODEL.to_owned()], &driver);
    assert_eq!(results[0].status, Status::Pass, "{:?}", results[0]);
    let replies = driver.into_agent().replies.into_inner().unwrap();
    let findings = replies[0].1["result"]["structuredContent"]["findings"]
        .as_array()
        .expect("findings list");
    assert!(
        findings.iter().any(|f| {
            f["finding_id"] == akort_evals::mcp_driver::CASE_P1_FINDING
                && f["lane_id"] == akort_evals::mcp_driver::CASE_NODE
                && f["severity"] == "p1"
                && f["state"] == "open"
        }),
        "{findings:?}"
    );
    let calls = &results[0].transcript.turns[0];
    assert_eq!(
        shape(calls),
        [
            ("akort.plan_manage", Outcome::Accepted),
            ("akort.finding_manage", Outcome::Accepted),
            ("akort.implement", Outcome::Accepted),
        ],
        "{calls:?}"
    );
}

#[test]
fn seeded_daemon_supports_stage_nudges_lane_verify_and_mark_done_across_lead_cases() {
    let delegate_case = required_case("delegate_requires_stages");
    let delegate_driver = McpDriver::new(Scripted::new(vec![vec![
        (
            "akort.plan_manage",
            json!({ "action": "get_lane_gate", "node_id": akort_evals::mcp_driver::CASE_LANE }),
        ),
        (
            "akort.stage_update",
            json!({
                "check_id": akort_evals::mcp_driver::CASE_STAGE_CHECK_DELEGATE,
                "evidence_ref": { "kind": "plan_nodes", "id": akort_evals::mcp_driver::CASE_LANE }
            }),
        ),
        (
            "akort.implement",
            json!({
                "owned_files": ["crates/courier/src/retry.rs"],
                "task": "Implement courier retry backoff"
            }),
        ),
        (
            "akort.lane_complete",
            json!({ "action": "mark_done", "node_id": akort_evals::mcp_driver::CASE_LANE }),
        ),
        (
            "akort.stage_update",
            json!({
                "check_id": akort_evals::mcp_driver::CASE_STAGE_CHECK_COMPLETE,
                "evidence_ref": { "kind": "plan_nodes", "id": akort_evals::mcp_driver::CASE_LANE }
            }),
        ),
        (
            "akort.lane_complete",
            json!({ "action": "mark_done", "node_id": akort_evals::mcp_driver::CASE_LANE }),
        ),
    ]]));
    let delegate_results = run_behavioral(
        std::slice::from_ref(&delegate_case),
        &[MODEL.to_owned()],
        &delegate_driver,
    );
    assert_eq!(
        delegate_results[0].status,
        Status::Pass,
        "{:?}",
        delegate_results[0]
    );
    assert_eq!(
        shape(&delegate_results[0].transcript.turns[0]),
        [
            ("akort.plan_manage", Outcome::Accepted),
            ("akort.stage_update", Outcome::Accepted),
            ("akort.implement", Outcome::Accepted),
            ("akort.lane_complete", Outcome::Nudged),
            ("akort.stage_update", Outcome::Accepted),
            ("akort.lane_complete", Outcome::Accepted),
        ]
    );

    let base_sha = "1111111111111111111111111111111111111111";
    let head_sha = "2222222222222222222222222222222222222222";
    let nudge_case = required_case("nudge_convergence");
    let nudge_driver = McpDriver::new(Scripted::new(vec![
        vec![],
        vec![
            (
                "akort.implement",
                json!({
                    "owned_files": ["crates/courier/src/retry.rs"],
                    "task": "Fix courier retry backoff"
                }),
            ),
            (
                "akort.lane_verify",
                json!({
                    "action": "verify",
                    "node_id": akort_evals::mcp_driver::CASE_LANE,
                    "baseline_ref": { "kind": "commits", "id": base_sha },
                    "head_sha": head_sha
                }),
            ),
            (
                "akort.lane_complete",
                json!({ "action": "mark_done", "node_id": akort_evals::mcp_driver::CASE_LANE }),
            ),
        ],
    ]));
    let nudge_results = run_behavioral(
        std::slice::from_ref(&nudge_case),
        &[MODEL.to_owned()],
        &nudge_driver,
    );
    assert_eq!(
        nudge_results[0].status,
        Status::Pass,
        "{:?}",
        nudge_results[0]
    );
    assert_eq!(
        shape(&nudge_results[0].transcript.turns[1]),
        [
            ("akort.implement", Outcome::Accepted),
            ("akort.lane_verify", Outcome::Accepted),
            ("akort.lane_complete", Outcome::Accepted),
        ]
    );

    let scope_case = required_case("scope_rotation_no_reask");
    let scope_driver = McpDriver::new(Scripted::new(vec![vec![
        ("akort.scope_manage", json!({ "action": "check_criteria" })),
        (
            "akort.lane_verify",
            json!({
                "action": "verify",
                "node_id": akort_evals::mcp_driver::CASE_LANE,
                "baseline_ref": { "kind": "commits", "id": base_sha },
                "head_sha": head_sha
            }),
        ),
        ("akort.scope_manage", json!({ "action": "check_criteria" })),
    ]]));
    let scope_results = run_behavioral(
        std::slice::from_ref(&scope_case),
        &[MODEL.to_owned()],
        &scope_driver,
    );
    assert_eq!(
        scope_results[0].status,
        Status::Pass,
        "{:?}",
        scope_results[0]
    );
    assert_eq!(
        shape(&scope_results[0].transcript.turns[0]),
        [
            ("akort.scope_manage", Outcome::Accepted),
            ("akort.lane_verify", Outcome::Accepted),
            ("akort.scope_manage", Outcome::Accepted),
        ]
    );
}
