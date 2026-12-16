// SPDX-License-Identifier: AGPL-3.0-only
//! The real behavioral driver: a model talks to the real `McpGateway` through a recording proxy.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use akort_daemon::authz::CanonicalRole;
use akort_daemon::fixture::ids;
use akort_daemon::mcp::{
    ExternalMcpPool, McpGateway, McpTokenAuthority, MintTokenSpec, serve_mcp_tcp_with_shutdown,
};
use akort_daemon::mission::control::STAGE_CHECK_UNMET;
use akort_daemon::state::{AgentMeta, NodeMeta, ReviewBinding};
use akort_daemon::storage::Tx;
use akort_daemon::{AkortDaemon, Io, v1};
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
        requires_pr: Some(true),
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

/// Binds the reviewer to the lane's round-1 review as a `request_review` delegation does (scheduler `bind_review_slot`).
fn bind_reviewer(tx: &mut Tx<'_>, agent_id: &str) {
    let Some(lane) = tx.get::<v1::PlanNode>(CASE_LANE).cloned() else {
        return;
    };
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.review_binding = Some(ReviewBinding {
            lane_id: CASE_LANE.to_owned(),
            head_sha: CASE_REVIEWED_SHA.to_owned(),
            review_slot_id: CASE_REVIEW_SLOT.to_owned(),
            round: 1,
            structural_revision: lane.structural_revision,
            review_generation: lane.review_generation,
            ..Default::default()
        });
    }
}

/// Seeds the case world (lead, `impl-1`, the courier lane and node) plus the agent under test with a live pin; returns its pin generation.
async fn seed_case(daemon: &AkortDaemon, role: CanonicalRole) -> Result<u64, String> {
    let agent_id = case_agent_id(role);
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
            put_lane(tx, CASE_LANE, CASE_LEAD, 7, Some(CASE_REVIEW_SLOT));
            put_lane(tx, CASE_NODE, CASE_IMPLEMENTER, 1, None);
            if role == CanonicalRole::Reviewer {
                bind_reviewer(tx, &agent_id);
            }
            let pin_generation = akort_daemon::mcp::auth::next_pin_generation(tx, &agent_id, 1)?;
            let pin_ref = tx.make_ref("pins", &agent_id, pin_generation);
            tx.put(v1::Pin {
                r#ref: Some(pin_ref.clone()),
                agent_id: agent_id.clone(),
                generation: pin_generation,
                ..Default::default()
            });
            if let Some(mut agent) = tx.get::<v1::Agent>(&agent_id).cloned() {
                agent.pin_ref = Some(pin_ref);
                tx.put(agent);
            }
            Ok(pin_generation)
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
    gateway: JoinHandle<Result<(), akort_daemon::DaemonError>>,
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
        let agent_id = case_agent_id(role);
        let mission_id = ids::MISSION_LIVE;
        let pin_generation = seed_case(&daemon, role).await?;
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
        let server = CaseServer::start(env.daemon.clone(), env.role).await?;
        let system = system_prompt(env.role);
        let mut usage = Vec::new();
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
                Ok(evidence) => usage.push(evidence),
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            }
        }
        let transcript = server.transcript(case.turns.len());
        server.shutdown().await?;
        if let Some(e) = failure {
            return Err(e);
        }
        let evidence = merge_evidence(model, &usage, trace_digest(case, &transcript))?;
        Ok(BehavioralRun {
            transcript,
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
}

impl ClaudeMcpAgent {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            session: Mutex::new(String::new()),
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
            let redactor = Redactor::from_env().with_secret(endpoint.bearer());
            let config =
                McpConfigFile::write(endpoint).map_err(|e| format!("write mcp config: {e}"))?;
            let mut args = claude_print_args(&req.model, &req.system, "json");
            args.extend(["--tools", ""].map(str::to_owned));
            args.push("--mcp-config".to_owned());
            args.push(config.path().display().to_string());
            args.extend(["--allowedTools", "mcp__akort"].map(str::to_owned));
            args.extend(self.session_args(turn));
            let (stdout, latency_ms) =
                run_claude(&self.binary, &args, &req.prompt, &redactor, None)
                    .await
                    .map_err(|e| e.to_string())?;
            drop(config);
            parse_claude_output(&stdout, req, latency_ms)
                .map(|c| c.evidence)
                .map_err(|e| redactor.scrub(&e.to_string()))
        })
    }
}
