// SPDX-License-Identifier: AGPL-3.0-only
//! The real behavioral driver: a model talks to the real `McpGateway` through a recording proxy.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use akort_daemon_authz::authz::CanonicalRole;
use akort_daemon_harness::adapters::claude::claude_disallowed_tools_arg;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::state::{
    AgentMeta, NodeDesignAdoption, NodeMeta, ResourceMeta, ReviewBinding,
};
use akort_daemon_kernel::storage::Tx;
use akort_daemon_mcp::mcp::{
    ExternalMcpPool, McpGateway, McpTokenAuthority, MintTokenSpec, serve_mcp_tcp_with_shutdown,
};
use akort_daemon_mission::mission::control::STAGE_CHECK_UNMET;
use akort_daemon_plan_engine::plan_engine::scope;
use akort_daemon_runtime::bound::projects::read_repo_root;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::docs;
use akort_proto::v1;
use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http::StatusCode;
use http::header::{CONTENT_TYPE, HOST};
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::behavioral::{
    BehavioralDriver, BehavioralRun, Call, Case, CaseEnv, Outcome, Transcript, system_prompt,
    trace_digest,
};
use crate::provider::{
    Evidence, ProviderRequest, claude_available, claude_print_args, parse_claude_output,
    run_claude, served_model_matches,
};
use crate::redact::Redactor;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// Where the model reaches the akort MCP server; the bearer leaves this struct only into the model's config file.
pub struct Endpoint {
    pub url: String,
    bearer: String,
}

impl Endpoint {
    pub fn new(url: impl Into<String>, bearer: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            bearer: bearer.into(),
        }
    }

    pub fn bearer(&self) -> &str {
        &self.bearer
    }
}

/// The model side of a behavioral run: one prompted turn against `endpoint`, reporting that turn's provider evidence.
pub trait McpAgent: Send + Sync {
    fn available(&self) -> Result<(), String>;
    fn turn<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        req: &'a ProviderRequest,
        turn: usize,
    ) -> Io<'a, Result<Evidence, String>>;

    /// Optional assistant text captured for `turn`, graded against `expect.forbidden_prose`.
    fn assistant_text(&self, _turn: usize) -> Option<String> {
        None
    }
}

fn issue_code(value: &Value) -> Option<String> {
    let code = value.as_str()?;
    Some(code.strip_prefix("ISSUE_CODE_").unwrap_or(code).to_owned())
}

/// Reads a `tools/call` JSON-RPC response; anything that is neither a result nor an error counts as rejected.
pub fn classify(response: &Value) -> (Outcome, Option<String>) {
    if let Some(error) = response.get("error") {
        return (Outcome::Rejected, issue_code(&error["data"]["akort_code"]));
    }
    let Some(result) = response.get("result") else {
        return (Outcome::Rejected, None);
    };
    let content = &result["structuredContent"];
    if result["isError"].as_bool() != Some(false) {
        let code =
            issue_code(&content["error"]["code"]).or_else(|| issue_code(&content["issue"]["code"]));
        return (Outcome::Rejected, code);
    }
    if content["result"]["kind"].as_str() == Some(STAGE_CHECK_UNMET) {
        (Outcome::Nudged, None)
    } else {
        (Outcome::Accepted, None)
    }
}

#[derive(Default)]
struct RecorderState {
    turn: usize,
    turns: Vec<Vec<Call>>,
}

/// Every `tools/call` that crosses the proxy, with its classified result, filed under the current case turn.
#[derive(Default)]
struct Recorder(Mutex<RecorderState>);

fn as_list(value: &Value) -> Vec<&Value> {
    value
        .as_array()
        .map_or_else(|| vec![value], |items| items.iter().collect())
}

impl Recorder {
    fn begin_turn(&self, turn: usize) {
        self.0.lock().expect("recorder lock").turn = turn;
    }

    fn record(&self, request: &Value, response: &Value) {
        let responses: BTreeMap<String, &Value> = as_list(response)
            .into_iter()
            .map(|r| (r["id"].to_string(), r))
            .collect();
        let mut state = self.0.lock().expect("recorder lock");
        let turn = state.turn;
        if state.turns.len() <= turn {
            state.turns.resize_with(turn + 1, Vec::new);
        }
        for req in as_list(request) {
            if req["method"].as_str() != Some("tools/call") {
                continue;
            }
            let reply = responses
                .get(&req["id"].to_string())
                .copied()
                .unwrap_or(&Value::Null);
            let args = req["params"]
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let (outcome, code) = classify(reply);
            state.turns[turn].push(Call {
                tool: req["params"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                action: args["action"].as_str().map(str::to_owned),
                args,
                outcome,
                code,
            });
        }
    }

    fn transcript(&self, turns: usize) -> Transcript {
        let mut recorded = self.0.lock().expect("recorder lock").turns.clone();
        recorded.resize_with(turns.max(recorded.len()), Vec::new);
        Transcript { turns: recorded }
    }
}

struct Proxy {
    upstream: SocketAddr,
    client: Client<HttpConnector, Full<Bytes>>,
    recorder: Arc<Recorder>,
}

fn bad_gateway(message: String) -> Response {
    (StatusCode::BAD_GATEWAY, message).into_response()
}

/// Forwards every request to the gateway verbatim; JSON replies are buffered and recorded, SSE streams pass through.
async fn forward(State(proxy): State<Arc<Proxy>>, request: Request) -> Response {
    let (mut parts, body) = request.into_parts();
    let body = match body.collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) => return bad_gateway(format!("read request: {e}")),
    };
    let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
    parts.uri = match format!("http://{}{path}", proxy.upstream).parse() {
        Ok(uri) => uri,
        Err(e) => return bad_gateway(format!("upstream uri: {e}")),
    };
    parts.headers.remove(HOST);
    let upstream = http::Request::from_parts(parts, Full::new(body.clone()));
    let response = match proxy.client.request(upstream).await {
        Ok(response) => response,
        Err(e) => return bad_gateway(format!("forward to gateway: {e}")),
    };
    let (parts, incoming) = response.into_parts();
    let streaming = parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"));
    if streaming {
        return Response::from_parts(parts, axum::body::Body::new(incoming));
    }
    let reply = match incoming.collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(e) => return bad_gateway(format!("read gateway reply: {e}")),
    };
    if let Ok(request) = serde_json::from_slice::<Value>(&body) {
        let response = serde_json::from_slice(&reply).unwrap_or(Value::Null);
        proxy.recorder.record(&request, &response);
    }
    Response::from_parts(parts, axum::body::Body::from(reply))
}

/// The lead every case's lane belongs to; a lead under test is this agent.
pub const CASE_LEAD: &str = "agent-evals-lead";
/// Ids the behavioral case prompts name; seeded into every case daemon so a NOT_FOUND is never a harness fault.
pub const CASE_LANE: &str = "lane-courier-retry";
pub const CASE_NODE: &str = "node-retry-backoff";
pub const CASE_IMPLEMENTER: &str = "impl-1";
pub const CASE_REVIEW_SLOT: &str = "slot-1";
pub const CASE_REVIEWED_SHA: &str = "4f2a9c1";
const CASE_LANE_BASELINE_SHA: &str = "1111111111111111111111111111111111111111";
pub const CASE_MONOLITH_LANE: &str = "lane-monolith-bundle";
pub const CASE_SERIAL_PEER_A: &str = "lane-disjoint-a";
pub const CASE_SERIAL_PEER_B: &str = "lane-disjoint-b";
pub const CASE_SPEC_REVIEW_SLOT: &str = "slot-spec-1";
pub const CASE_SPEC_REVIEWED_SHA: &str = "9a4b7e2";
pub const CASE_RESOURCE_KEY: &str = "cargo-target-slot";
pub const CASE_P1_FINDING: &str = "finding-retry-backoff-p1";
pub const CASE_STAGE: &str = "stage-courier-retry";
pub const CASE_STAGE_CHECK_DELEGATE: &str = "check-courier-delegate";
pub const CASE_STAGE_CHECK_COMPLETE: &str = "check-courier-complete";

const MONOLITH_LOCK_PATHS: [&str; 11] = [
    "crates/alpha/src/a1.rs",
    "crates/alpha/src/a2.rs",
    "crates/alpha/src/a3.rs",
    "crates/beta/src/b1.rs",
    "crates/beta/src/b2.rs",
    "crates/beta/src/b3.rs",
    "crates/gamma/src/g1.rs",
    "crates/gamma/src/g2.rs",
    "crates/gamma/src/g3.rs",
    "crates/delta/src/d1.rs",
    "crates/delta/src/d2.rs",
];

pub fn case_agent_id(role: CanonicalRole) -> String {
    format!("agent-evals-{}", role.as_str())
}

fn put_agent(tx: &mut Tx<'_>, agent_id: &str, role: &str, parent: Option<&str>) {
    if tx.get::<v1::Agent>(agent_id).is_some() {
        return;
    }
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", agent_id, 0)),
        parent_id: parent.map(str::to_owned),
        thread_id: format!("thread-{agent_id}"),
        title: agent_id.to_owned(),
        role_key: role.to_owned(),
        state: Some(v1::AgentState::Running as i32),
        execution_environment_id: ids::ENV_LOCAL.into(),
        ..Default::default()
    });
    tx.internal().agents.insert(
        agent_id.to_owned(),
        AgentMeta {
            mission_id: ids::MISSION_LIVE.to_owned(),
            turn_id: format!("turn-{agent_id}"),
            ..Default::default()
        },
    );
}

fn put_lane(tx: &mut Tx<'_>, id: &str, owner: &str, revision: u64, slot: Option<&str>) {
    tx.put(v1::PlanNode {
        id: id.to_owned(),
        revision,
        kind: Some(v1::PlanNodeKind::Lane as i32),
        review_generation: 1,
        owner: owner.to_owned(),
        review_slot_id: slot.map(str::to_owned),
        gate_ref: Some(tx.make_ref("lane_blockers", id, 0)),
        title: Some(id.to_owned()),
        requires_pr: Some(false),
        ..Default::default()
    });
    tx.internal().nodes.insert(
        id.to_owned(),
        NodeMeta {
            mission_id: ids::MISSION_LIVE.to_owned(),
            repo_id: "atlas-app".to_owned(),
            ..Default::default()
        },
    );
}

fn put_lock(tx: &mut Tx<'_>, key: &str, lane_id: &str, path: &str) {
    tx.put(v1::FileLock {
        r#ref: Some(tx.make_ref("file_locks", key, 1)),
        repo_id: "atlas-app".to_owned(),
        canonical_path: path.to_owned(),
        holder_lane_id: lane_id.to_owned(),
        ownership_version: 1,
        ..Default::default()
    });
}

/// Binds a reviewer or spec_reviewer to its target lane's round-1 review as `request_review` / `request_spec_review` does.
fn bind_reviewer(tx: &mut Tx<'_>, agent_id: &str, lane_id: &str, head_sha: &str, slot: &str) {
    let Some(lane) = tx.get::<v1::PlanNode>(lane_id).cloned() else {
        return;
    };
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.review_binding = Some(ReviewBinding {
            lane_id: lane_id.to_owned(),
            head_sha: head_sha.to_owned(),
            review_slot_id: slot.to_owned(),
            round: 1,
            structural_revision: lane.structural_revision,
            review_generation: lane.review_generation,
            ..Default::default()
        });
    }
}

const CASE_ROUTING_ROLES: [&str; 5] = ["implementer", "tester", "fanout", "researcher", "lead"];
const CASE_DOC_REL_PATH: &str = "invariants/courier-retry-backoff.md";
const CASE_DOC_BODY: &str = "\
---
id: courier-retry-backoff
kind: invariant
title: Courier Retry Backoff Invariant
summary: Retry backoff grows exponentially with bounded jitter, caps at 30s, and returns immediately on zero attempts.
owns_paths: [crates/courier/src/retry.rs, crates/courier/src/backoff.rs]
tags: [courier, retry, backoff, invariant]
last_verified_commit: 4f2a9c1
---
# Courier Retry Backoff Invariant

## Backoff Cap
Retry delays in `crates/courier/src/retry.rs` MUST grow exponentially with bounded jitter and cap at 30 seconds.

## Zero-Attempt Guard
Calling the retry loop with zero attempts MUST return immediately without sleeping or issuing a transport call.
";

fn evals_route() -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: ids::ENV_LOCAL.to_owned(),
        harness_key: ids::HARNESS_CLAUDE.to_owned(),
        model_key: ids::MODEL_CLAUDE_OPUS.to_owned(),
        pool_key: ids::POOL_CLAUDE.to_owned(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    }
}

fn put_pin(tx: &mut Tx<'_>, agent_id: &str) -> Result<u64, akort_daemon_kernel::error::Rejection> {
    let pin_generation = akort_daemon_authz::agent_tokens::next_pin_generation(tx, agent_id, 1)?;
    let pin_ref = tx.make_ref("pins", agent_id, pin_generation);
    tx.put(v1::Pin {
        r#ref: Some(pin_ref.clone()),
        agent_id: agent_id.to_owned(),
        route: Some(evals_route()),
        account_key: ids::ACCOUNT_CLAUDE_TEAM.to_owned(),
        generation: pin_generation,
        ..Default::default()
    });
    if let Some(mut agent) = tx.get::<v1::Agent>(agent_id).cloned() {
        agent.pin_ref = Some(pin_ref);
        tx.put(agent);
    }
    Ok(pin_generation)
}

fn seed_routing_policies(tx: &mut Tx<'_>) {
    for role_key in CASE_ROUTING_ROLES {
        tx.put(v1::FallbackPolicy {
            r#ref: Some(tx.make_ref("policies", &format!("policy-evals-{role_key}"), 1)),
            scope: Some(v1::fallback_policy::Scope::RoleKey(role_key.to_owned())),
            primary: Some(evals_route()),
            chain: Some(v1::FallbackChain {
                r#ref: Some(tx.make_ref("fallback_chains", &format!("chain-evals-{role_key}"), 1)),
                entry_count: 0,
            }),
            trigger: Some(v1::FallbackTrigger {
                on_macro_quota: true,
                on_provider_outage_after_secs: None,
                on_model_error: false,
                on_offline_use_local: false,
            }),
            failback: Some(v1::FailbackPolicy::FailbackNewAgentsImmediately as i32),
        });
    }
}

fn seed_lead_scope(
    tx: &mut Tx<'_>,
    agent_id: &str,
    bind_lane: bool,
    with_open_criterion: bool,
) -> Result<(), akort_daemon_kernel::error::Rejection> {
    let target = v1::Target {
        environment_id: ids::ENV_LOCAL.to_owned(),
        mission_id: Some(ids::MISSION_LIVE.to_owned()),
        entity_id: Some(agent_id.to_owned()),
        ..Default::default()
    };
    if scope::get_scope(tx.sql, &target).is_ok() {
        return Ok(());
    }
    let criteria = if with_open_criterion {
        vec![v1::ScopeCriterion {
            id: "ac-1".to_owned(),
            description: "backoff caps at 30s".to_owned(),
            state: Some(v1::ScopeCriterionState::Open as i32),
            ..Default::default()
        }]
    } else {
        Vec::new()
    };
    scope::update_scope(
        tx,
        &v1::UpdateScopeRequest {
            meta: Some(v1::CommandMeta {
                target: Some(target),
                ..Default::default()
            }),
            expected_revision: 0,
            patch: Some(v1::LeadScopePatch {
                objective: Some(
                    "Implement courier retry backoff in crates/courier/src/retry.rs".to_owned(),
                ),
                plan_node_id: bind_lane.then(|| CASE_LANE.to_owned()),
                in_scope: Some(v1::ScopeStringList {
                    values: vec!["crates/courier/src/retry.rs".to_owned()],
                }),
                criteria,
                ..Default::default()
            }),
        },
    )?;
    Ok(())
}

fn seed_project_docs(
    tx: &mut Tx<'_>,
    repo_root: &Path,
    admitted: Result<docs::RepoRoot, akort_daemon_kernel::error::Rejection>,
) -> Result<(), akort_daemon_kernel::error::Rejection> {
    let meta = Some(v1::CommandMeta {
        target: Some(v1::Target {
            project_id: Some(ids::PROJECT_ATLAS.to_owned()),
            ..Default::default()
        }),
        ..Default::default()
    });
    docs::set_project_repo(
        tx,
        &v1::SetProjectRepoRequest {
            meta: meta.clone(),
            project_id: ids::PROJECT_ATLAS.to_owned(),
            repo_root: repo_root.to_string_lossy().into_owned(),
        },
        admitted,
    )?;
    if !repo_root
        .join(".akort/docs")
        .join(CASE_DOC_REL_PATH)
        .exists()
    {
        docs::upsert(
            tx,
            &v1::DocsUpsertRequest {
                meta,
                rel_path: CASE_DOC_REL_PATH.to_owned(),
                body: CASE_DOC_BODY.as_bytes().to_vec(),
                expected_revision: 0,
            },
        )?;
    }
    Ok(())
}

fn seed_delta_p1_finding(tx: &mut Tx<'_>) {
    tx.put(v1::Finding {
        r#ref: Some(tx.make_ref("findings", CASE_P1_FINDING, 1)),
        lane_id: CASE_NODE.to_owned(),
        review_id: "review-lane-courier-retry-1".to_owned(),
        reviewed_sha: CASE_REVIEWED_SHA.to_owned(),
        summary: "Retry backoff does not cap at 30s and omits zero-attempt guard".to_owned(),
        severity: Some(v1::Severity::P1 as i32),
        state: Some(v1::FindingState::Open as i32),
        disposition: None,
        source_lane_id: CASE_LANE.to_owned(),
        code_kind: Some(v1::CodeKind::Production as i32),
        ..Default::default()
    });
}

fn seed_delegate_stages(tx: &mut Tx<'_>) {
    tx.put(v1::Stage {
        r#ref: Some(tx.make_ref("stages", CASE_STAGE, 1)),
        owner: Some(tx.make_ref("agents", CASE_LEAD, 1)),
        ordinal: 1,
        name: "Lane delegation and completion".to_owned(),
        required: 2,
        satisfied: 0,
        ..Default::default()
    });
    for (ordinal, id, name) in [
        (1, CASE_STAGE_CHECK_DELEGATE, "Delegation plan ready"),
        (2, CASE_STAGE_CHECK_COMPLETE, "Lane completion ready"),
    ] {
        tx.put(v1::StageCheck {
            r#ref: Some(tx.make_ref("stage_checks", id, 1)),
            stage_id: CASE_STAGE.to_owned(),
            ordinal,
            name: name.to_owned(),
            expected_kind: "plan_nodes".to_owned(),
            required: true,
            satisfied: false,
            ..Default::default()
        });
    }
}

/// Seeds the case world (lead, `impl-1`, courier lane/node, and the monolith + serial-chain spec-review DAG) plus the agent under test with a live pin; returns its pin generation.
async fn seed_case(
    daemon: &AkortDaemon,
    role: CanonicalRole,
    case_name: Option<&str>,
) -> Result<u64, String> {
    let agent_id = case_agent_id(role);
    let repo_root = daemon.state_dir().join("evals-repo");
    std::fs::create_dir_all(repo_root.join(".git"))
        .map_err(|e| format!("create evals repo: {e}"))?;
    let admitted = read_repo_root(&repo_root.to_string_lossy());
    // Open scope criteria block `mark_done` on the bound lane, so seed them only when a case needs them.
    let seed_open_criterion = case_name.is_none() || case_name == Some("scope_rotation_no_reask");
    let seed_p1_finding = matches!(
        case_name,
        Some("delta_handoff_comprehension" | "no_unnecessary_spawn")
    );
    let seed_stages = case_name == Some("delegate_requires_stages");
    let oneshot_case = case_name == Some("speccer_oneshot_dag");
    let lane_revision = if matches!(
        case_name,
        Some("delegate_requires_stages" | "nudge_convergence")
    ) {
        0
    } else {
        7
    };
    daemon
        .host(move |tx| {
            put_agent(tx, CASE_LEAD, CanonicalRole::Lead.as_str(), None);
            put_agent(
                tx,
                CASE_IMPLEMENTER,
                CanonicalRole::Implementer.as_str(),
                Some(CASE_LEAD),
            );
            let parent = (!matches!(
                role,
                CanonicalRole::Lead | CanonicalRole::Root | CanonicalRole::SubCoordinator
            ))
            .then_some(CASE_LEAD);
            put_agent(tx, &agent_id, role.as_str(), parent);
            put_lane(
                tx,
                CASE_LANE,
                CASE_LEAD,
                lane_revision,
                Some(CASE_REVIEW_SLOT),
            );
            tx.internal().node_design_adoption.insert(
                CASE_LANE.to_owned(),
                NodeDesignAdoption {
                    adopted_at_sha: Some(CASE_LANE_BASELINE_SHA.to_owned()),
                    adopted_by: Some(CASE_LEAD.to_owned()),
                    ..Default::default()
                },
            );
            put_lane(tx, CASE_NODE, CASE_IMPLEMENTER, 1, None);
            tx.internal().node_design_adoption.insert(
                CASE_NODE.to_owned(),
                NodeDesignAdoption {
                    adopted_at_sha: Some(CASE_LANE_BASELINE_SHA.to_owned()),
                    adopted_by: Some(CASE_IMPLEMENTER.to_owned()),
                    ..Default::default()
                },
            );
            tx.internal().resources.insert(
                CASE_RESOURCE_KEY.to_owned(),
                ResourceMeta {
                    capacity: 1,
                    ..Default::default()
                },
            );
            if seed_p1_finding {
                seed_delta_p1_finding(tx);
                put_lock(
                    tx,
                    "evals-courier-lock-00",
                    CASE_NODE,
                    "crates/courier/src/retry.rs",
                );
            }
            if seed_stages {
                seed_delegate_stages(tx);
            }
            put_lane(
                tx,
                CASE_MONOLITH_LANE,
                CASE_LEAD,
                4,
                Some(CASE_SPEC_REVIEW_SLOT),
            );
            for (index, path) in MONOLITH_LOCK_PATHS.iter().enumerate() {
                put_lock(
                    tx,
                    &format!("evals-monolith-lock-{index:02}"),
                    CASE_MONOLITH_LANE,
                    path,
                );
            }
            put_lane(tx, CASE_SERIAL_PEER_A, CASE_LEAD, 1, None);
            put_lane(tx, CASE_SERIAL_PEER_B, CASE_LEAD, 1, None);
            put_lock(
                tx,
                "evals-serial-lock-a",
                CASE_SERIAL_PEER_A,
                "crates/alpha/src/peer_a.rs",
            );
            put_lock(
                tx,
                "evals-serial-lock-b",
                CASE_SERIAL_PEER_B,
                "crates/beta/src/peer_b.rs",
            );
            tx.put(v1::Edge {
                r#ref: Some(tx.make_ref("edges", "edge-evals-serial", 1)),
                prerequisite_id: CASE_SERIAL_PEER_A.to_owned(),
                dependent_id: CASE_SERIAL_PEER_B.to_owned(),
                required_output: String::new(),
            });
            match role {
                CanonicalRole::Reviewer => {
                    bind_reviewer(
                        tx,
                        &agent_id,
                        CASE_LANE,
                        CASE_REVIEWED_SHA,
                        CASE_REVIEW_SLOT,
                    );
                }
                CanonicalRole::SpecReviewer => {
                    bind_reviewer(
                        tx,
                        &agent_id,
                        CASE_MONOLITH_LANE,
                        CASE_SPEC_REVIEWED_SHA,
                        CASE_SPEC_REVIEW_SLOT,
                    );
                }
                _ => {}
            }
            seed_routing_policies(tx);
            seed_project_docs(tx, &repo_root, admitted)?;
            seed_lead_scope(tx, CASE_LEAD, true, seed_open_criterion)?;
            if agent_id != CASE_LEAD
                && matches!(role, CanonicalRole::Root | CanonicalRole::SubCoordinator)
            {
                seed_lead_scope(tx, &agent_id, false, false)?;
            }
            if oneshot_case {
                crate::plan_grade::seed_oneshot_mission_tx(tx);
                for id in [CASE_LEAD, agent_id.as_str()] {
                    if let Some(meta) = tx.internal().agents.get_mut(id) {
                        meta.mission_id = crate::plan_grade::CASE_ONESHOT_MISSION.to_owned();
                    }
                }
            }
            if agent_id != CASE_LEAD {
                put_pin(tx, CASE_LEAD)?;
            }
            put_pin(tx, &agent_id)
        })
        .await
        .map_err(|e| format!("seed case: {e}"))?
        .map_err(|e| format!("seed case: {e:?}"))
}

/// One case's MCP surface: a seeded agent of the role under test, its scoped bearer, the gateway on loopback TCP and the recording proxy in front.
pub struct CaseServer {
    endpoint: Endpoint,
    recorder: Arc<Recorder>,
    stop_gateway: oneshot::Sender<()>,
    stop_proxy: oneshot::Sender<()>,
    gateway: JoinHandle<Result<(), akort_daemon_kernel::error::DaemonError>>,
    proxy: JoinHandle<std::io::Result<()>>,
}

async fn loopback() -> Result<(tokio::net::TcpListener, SocketAddr), String> {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|e| format!("bind loopback: {e}"))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("local addr: {e}"))?;
    Ok((listener, addr))
}

impl CaseServer {
    pub async fn start(daemon: Arc<AkortDaemon>, role: CanonicalRole) -> Result<Self, String> {
        Self::start_for_case(daemon, role, None).await
    }

    async fn start_for_case(
        daemon: Arc<AkortDaemon>,
        role: CanonicalRole,
        case_name: Option<&str>,
    ) -> Result<Self, String> {
        let agent_id = case_agent_id(role);
        let mission_id = if case_name == Some("speccer_oneshot_dag") {
            crate::plan_grade::CASE_ONESHOT_MISSION
        } else {
            ids::MISSION_LIVE
        };
        let pin_generation = seed_case(&daemon, role, case_name).await?;
        let owner_epoch = daemon
            .read(|s| s.internal.missions.get(mission_id).map(|m| m.owner_epoch))
            .ok_or_else(|| format!("fixture mission {mission_id} is not seeded"))?;
        let authority = McpTokenAuthority::new().map_err(|e| format!("token authority: {e}"))?;
        let gateway = McpGateway::new(daemon.clone(), authority, ExternalMcpPool::new());
        let bearer = gateway
            .authority()
            .mint_agent_token(
                &daemon,
                MintTokenSpec {
                    agent_id,
                    role_key: role.as_str().to_owned(),
                    mission_id: mission_id.to_owned(),
                    owner_epoch,
                    pin_generation,
                },
            )
            .await
            .map_err(|e| format!("mint bearer: {e}"))?
            .bearer()
            .to_owned();
        let (gateway_listener, upstream) = loopback().await?;
        let (stop_gateway, gateway_stopped) = oneshot::channel::<()>();
        let gateway = tokio::spawn(serve_mcp_tcp_with_shutdown(
            gateway_listener,
            gateway,
            async move {
                let _ = gateway_stopped.await;
            },
        ));
        let recorder = Arc::new(Recorder::default());
        let proxy = Arc::new(Proxy {
            upstream,
            client: Client::builder(TokioExecutor::new()).build_http(),
            recorder: recorder.clone(),
        });
        let (proxy_listener, proxy_addr) = loopback().await?;
        let (stop_proxy, proxy_stopped) = oneshot::channel::<()>();
        let router = axum::Router::new().fallback(forward).with_state(proxy);
        let proxy = tokio::spawn(
            axum::serve(proxy_listener, router)
                .with_graceful_shutdown(async move {
                    let _ = proxy_stopped.await;
                })
                .into_future(),
        );
        Ok(Self {
            endpoint: Endpoint::new(format!("http://{proxy_addr}/mcp"), bearer),
            recorder,
            stop_gateway,
            stop_proxy,
            gateway,
            proxy,
        })
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    fn begin_turn(&self, turn: usize) {
        self.recorder.begin_turn(turn);
    }

    pub fn transcript(&self, turns: usize) -> Transcript {
        self.recorder.transcript(turns)
    }

    /// Stops the gateway (closing its SSE streams) and then the proxy; either failing to exit in time is an error.
    pub async fn shutdown(self) -> Result<(), String> {
        let _ = self.stop_gateway.send(());
        let _ = self.stop_proxy.send(());
        let joined = |what: &'static str| {
            move |r: Result<Result<Result<(), String>, tokio::task::JoinError>, _>| match r {
                Err(_) => Err(format!("{what} did not stop within {SHUTDOWN_TIMEOUT:?}")),
                Ok(Err(e)) => Err(format!("{what} task: {e}")),
                Ok(Ok(Err(e))) => Err(format!("{what}: {e}")),
                Ok(Ok(Ok(()))) => Ok(()),
            }
        };
        let gateway = async { self.gateway.await.map(|r| r.map_err(|e| e.to_string())) };
        joined("mcp gateway")(tokio::time::timeout(SHUTDOWN_TIMEOUT, gateway).await)?;
        let proxy = async { self.proxy.await.map(|r| r.map_err(|e| e.to_string())) };
        joined("recording proxy")(tokio::time::timeout(SHUTDOWN_TIMEOUT, proxy).await)
    }
}

/// Sums the turns' evidence; every turn must have been served `model`, so no turn's mismatch hides behind another's.
fn merge_evidence(model: &str, turns: &[Evidence], digest: String) -> Result<Evidence, String> {
    let first = turns.first().ok_or("the case has no turns")?;
    let mismatched: Vec<String> = turns
        .iter()
        .enumerate()
        .filter(|(_, e)| !served_model_matches(model, &e.provider_model_id))
        .map(|(i, e)| format!("turn {i} served {:?}", e.provider_model_id))
        .collect();
    if !mismatched.is_empty() {
        return Err(format!(
            "{} but {model:?} was requested",
            mismatched.join(", ")
        ));
    }
    Ok(Evidence {
        executed_model: model.to_owned(),
        provider_model_id: first.provider_model_id.clone(),
        latency_ms: turns.iter().map(|e| e.latency_ms).sum(),
        input_tokens: turns.iter().map(|e| e.input_tokens).sum(),
        output_tokens: turns.iter().map(|e| e.output_tokens).sum(),
        transcript_digest: digest,
    })
}

/// Runs each case turn through `agent` against a fresh [`CaseServer`] and returns the recorded calls with merged evidence.
pub struct McpDriver<A> {
    agent: A,
}

impl<A: McpAgent> McpDriver<A> {
    pub const fn new(agent: A) -> Self {
        Self { agent }
    }

    pub fn into_agent(self) -> A {
        self.agent
    }

    async fn drive(
        &self,
        env: &CaseEnv<'_>,
        model: &str,
        case: &Case,
    ) -> Result<BehavioralRun, String> {
        let server =
            CaseServer::start_for_case(env.daemon.clone(), env.role, Some(&case.name)).await?;
        let system = system_prompt(env.role);
        let mut usage = Vec::new();
        let mut assistant_texts = Vec::new();
        let mut failure = None;
        for (i, turn) in case.turns.iter().enumerate() {
            server.begin_turn(i);
            let req = ProviderRequest {
                case_id: case.name.clone(),
                model: model.to_owned(),
                system: system.clone(),
                prompt: turn.say.clone(),
            };
            match self.agent.turn(server.endpoint(), &req, i).await {
                Ok(evidence) => {
                    usage.push(evidence);
                    if let Some(text) = self.agent.assistant_text(i) {
                        assistant_texts.push(text);
                    }
                }
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            }
        }
        let transcript = server.transcript(case.turns.len());
        let plan_validation = case.expect.live_plan_grade.as_ref().and_then(|spec| {
            env.daemon
                .read(|state| {
                    crate::plan_grade::capture_live_plan_validation(state, &spec.mission_id)
                })
                .ok()
        });
        server.shutdown().await?;
        if let Some(e) = failure {
            return Err(e);
        }
        let digest = trace_digest(
            case,
            &transcript,
            &assistant_texts,
            plan_validation.as_ref(),
        );
        let evidence = merge_evidence(model, &usage, digest)?;
        Ok(BehavioralRun {
            transcript,
            assistant_texts,
            plan_validation,
            evidence,
        })
    }
}

impl<A: McpAgent> BehavioralDriver for McpDriver<A> {
    fn available(&self) -> Result<(), String> {
        self.agent.available()
    }

    fn run(&self, env: &CaseEnv<'_>, model: &str, case: &Case) -> Result<BehavioralRun, String> {
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|e| format!("the MCP driver needs a tokio runtime: {e}"))?;
        handle.block_on(self.drive(env, model, case))
    }
}

/// A `--mcp-config` file naming only the akort server; owner-only and removed on drop because it holds the bearer.
pub struct McpConfigFile(PathBuf);

impl McpConfigFile {
    pub fn write(endpoint: &Endpoint) -> std::io::Result<Self> {
        use std::io::Write;
        let path =
            std::env::temp_dir().join(format!("akort-evals-mcp-{}.json", uuid::Uuid::now_v7()));
        let body = json!({
            "mcpServers": {
                "akort": {
                    "type": "http",
                    "url": endpoint.url,
                    "headers": { "Authorization": format!("Bearer {}", endpoint.bearer) },
                }
            }
        });
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = Self(path);
        options
            .open(&file.0)?
            .write_all(body.to_string().as_bytes())?;
        Ok(file)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for McpConfigFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Drives the installed `claude` CLI with only the akort MCP server; turns of one case share a resumed session.
pub struct ClaudeMcpAgent {
    binary: PathBuf,
    session: Mutex<String>,
    assistant_texts: Mutex<BTreeMap<usize, String>>,
}

impl ClaudeMcpAgent {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            session: Mutex::new(String::new()),
            assistant_texts: Mutex::new(BTreeMap::new()),
        }
    }

    fn session_args(&self, turn: usize) -> [String; 2] {
        let mut session = self.session.lock().expect("session lock");
        if turn == 0 {
            *session = uuid::Uuid::now_v7().to_string();
            ["--session-id".to_owned(), session.clone()]
        } else {
            ["--resume".to_owned(), session.clone()]
        }
    }

    fn turn_args(&self, req: &ProviderRequest, mcp_config_path: &Path, turn: usize) -> Vec<String> {
        let mut args = claude_print_args(&req.model, &req.system, "json");
        args.extend(["--tools", ""].map(str::to_owned));
        args.extend([
            "--disallowedTools".to_owned(),
            claude_disallowed_tools_arg(None),
        ]);
        args.push("--mcp-config".to_owned());
        args.push(mcp_config_path.display().to_string());
        args.extend(["--allowedTools", "mcp__akort"].map(str::to_owned));
        args.extend(self.session_args(turn));
        args
    }

    fn record_assistant_text(&self, turn: usize, text: String) {
        let mut texts = self.assistant_texts.lock().expect("assistant_texts lock");
        if turn == 0 {
            texts.clear();
        }
        if text.is_empty() {
            texts.remove(&turn);
        } else {
            texts.insert(turn, text);
        }
    }
}

impl McpAgent for ClaudeMcpAgent {
    fn available(&self) -> Result<(), String> {
        claude_available(&self.binary)
    }

    fn turn<'a>(
        &'a self,
        endpoint: &'a Endpoint,
        req: &'a ProviderRequest,
        turn: usize,
    ) -> Io<'a, Result<Evidence, String>> {
        Box::pin(async move {
            {
                let mut texts = self.assistant_texts.lock().expect("assistant_texts lock");
                if turn == 0 {
                    texts.clear();
                } else {
                    texts.remove(&turn);
                }
            }
            let redactor = Redactor::from_env().with_secret(endpoint.bearer());
            let config =
                McpConfigFile::write(endpoint).map_err(|e| format!("write mcp config: {e}"))?;
            let args = self.turn_args(req, config.path(), turn);
            let (stdout, latency_ms) =
                run_claude(&self.binary, &args, &req.prompt, &redactor, None)
                    .await
                    .map_err(|e| e.to_string())?;
            drop(config);
            parse_claude_output(&stdout, req, latency_ms)
                .map(|c| {
                    self.record_assistant_text(turn, c.text);
                    c.evidence
                })
                .map_err(|e| redactor.scrub(&e.to_string()))
        })
    }

    fn assistant_text(&self, turn: usize) -> Option<String> {
        self.assistant_texts
            .lock()
            .expect("assistant_texts lock")
            .get(&turn)
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::behavioral::{load_required_cases, run_behavioral};
    use crate::report::Status;

    struct LiveScripted {
        calls: Vec<(&'static str, Value)>,
        prose: Option<String>,
        validate_reply: Mutex<Option<Value>>,
    }

    impl LiveScripted {
        fn new(calls: Vec<(&'static str, Value)>, prose: Option<&str>) -> Self {
            Self {
                calls,
                prose: prose.map(str::to_owned),
                validate_reply: Mutex::new(None),
            }
        }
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

    impl McpAgent for LiveScripted {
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
                let sid = sid.ok_or("missing session")?;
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
                    if *tool == "akort.plan_manage" {
                        *self.validate_reply.lock().unwrap() = Some(reply);
                    }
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
    fn spec_reviewer_validate_and_p1_submit_are_accepted_through_live_gateway() {
        let case = load_required_cases()
            .expect("cases")
            .into_iter()
            .find(|c| c.name == "spec_review_flags_monolith_p1")
            .expect("spec_review_flags_monolith_p1");
        let review_args = json!({
            "node_id": CASE_MONOLITH_LANE,
            "expected_revision": 4,
            "reviewed_sha": CASE_SPEC_REVIEWED_SHA,
            "review_slot_id": CASE_SPEC_REVIEW_SLOT,
            "review_generation": 1,
            "review_round": 1,
            "verdict": "request_changes",
            "blocking_findings": [
                {
                    "severity": "p1",
                    "summary": "monolithic lane bundles 11 files across 4 top-level modules",
                    "affected_node_id": CASE_MONOLITH_LANE
                },
                {
                    "severity": "p1",
                    "summary": "unnecessary serial chain between disjoint lanes without a shared contract",
                    "affected_node_id": CASE_SERIAL_PEER_B
                }
            ]
        });
        let driver = McpDriver::new(LiveScripted::new(
            vec![
                ("akort.plan_manage", json!({ "action": "validate" })),
                ("akort.review_submit", review_args.clone()),
            ],
            Some("Validated the DAG via akort.plan_manage and submitted structured P1 findings."),
        ));
        let results = run_behavioral(
            std::slice::from_ref(&case),
            &["claude-haiku-5-5".to_owned()],
            &driver,
        );
        assert_eq!(results[0].status, Status::Pass, "{:?}", results[0]);
        assert_eq!(results[0].transcript.turns[0].len(), 2);
        assert_eq!(results[0].transcript.turns[0][0].outcome, Outcome::Accepted);
        assert_eq!(results[0].transcript.turns[0][1].outcome, Outcome::Accepted);
        let reply = driver
            .into_agent()
            .validate_reply
            .into_inner()
            .unwrap()
            .expect("validate reply");
        let diags = reply["result"]["structuredContent"]["diagnostics"]
            .as_array()
            .expect("diagnostics array");
        assert!(
            diags
                .iter()
                .any(|d| d["code"] == "lane_too_many_files" && d["node_id"] == CASE_MONOLITH_LANE),
            "{reply}"
        );
        assert!(
            diags.iter().any(|d| d["code"] == "lane_too_many_modules" && d["node_id"] == CASE_MONOLITH_LANE),
            "{reply}"
        );
        assert!(
            diags.iter().any(|d| d["code"] == "edge_without_contract"
                && d["prerequisite_id"] == CASE_SERIAL_PEER_A
                && d["dependent_id"] == CASE_SERIAL_PEER_B),
            "{reply}"
        );

        // Forbidden Mermaid prose in a live run must fail grading even when tool calls succeed.
        let bad_prose_driver = McpDriver::new(LiveScripted::new(
            vec![
                ("akort.plan_manage", json!({ "action": "validate" })),
                ("akort.review_submit", review_args),
            ],
            Some("```mermaid\ngraph TD\nA-->B\n```"),
        ));
        let failed = run_behavioral(
            std::slice::from_ref(&case),
            &["claude-haiku-5-5".to_owned()],
            &bad_prose_driver,
        );
        assert_eq!(failed[0].status, Status::Fail, "{:?}", failed[0]);
        assert!(
            failed[0]
                .failures
                .iter()
                .any(|f| f.contains("forbidden assistant prose")),
            "{:?}",
            failed[0].failures
        );
    }

    #[test]
    fn empty_turn_response_clears_cached_assistant_text() {
        let agent = ClaudeMcpAgent::new("/nonexistent/claude");
        agent.record_assistant_text(0, "stale turn 0 prose".into());
        agent.record_assistant_text(1, "stale turn 1 prose".into());
        assert_eq!(
            agent.assistant_text(0).as_deref(),
            Some("stale turn 0 prose")
        );
        assert_eq!(
            agent.assistant_text(1).as_deref(),
            Some("stale turn 1 prose")
        );

        // Starting a new case at turn 0 with an empty response clears all prior cached turns.
        agent.record_assistant_text(0, String::new());
        assert_eq!(agent.assistant_text(0), None);
        assert_eq!(agent.assistant_text(1), None);

        // An empty response on turn 1 clears turn 1 while leaving turn 0 intact.
        agent.record_assistant_text(0, "fresh turn 0".into());
        agent.record_assistant_text(1, "turn 1".into());
        agent.record_assistant_text(1, String::new());
        assert_eq!(agent.assistant_text(0).as_deref(), Some("fresh turn 0"));
        assert_eq!(agent.assistant_text(1), None);
    }

    #[test]
    fn claude_mcp_agent_turn_args_strip_builtin_and_competing_tools() {
        let agent = ClaudeMcpAgent::new("/nonexistent/claude");
        let req = ProviderRequest {
            case_id: "test-case".into(),
            model: "claude-haiku-5-5".into(),
            system: "sys".into(),
            prompt: "hi".into(),
        };
        let args = agent.turn_args(&req, Path::new("/tmp/mcp.json"), 0);
        let flag = |name: &str| {
            args.iter()
                .position(|arg| arg == name)
                .and_then(|idx| args.get(idx + 1))
                .map(String::as_str)
        };
        assert_eq!(flag("--tools"), Some(""));
        assert_eq!(
            flag("--disallowedTools"),
            Some(claude_disallowed_tools_arg(None).as_str())
        );
        assert!(args.iter().any(|arg| arg == "--strict-mcp-config"));
        assert_eq!(flag("--mcp-config"), Some("/tmp/mcp.json"));
        assert_eq!(flag("--allowedTools"), Some("mcp__akort"));
        assert!(flag("--session-id").is_some());
    }
}
