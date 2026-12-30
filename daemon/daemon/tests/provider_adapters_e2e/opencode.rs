//! A local axum stand-in for `opencode serve` v2 hosts; hosts keep running while adapters are dropped and rebuilt, simulating an akortd restart.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::time::Duration;

use akort_daemon_containment::process::{Liveness, ProcfsHost};
use akort_daemon_harness::adapters::opencode::{
    HostPid, OpenCodeConfig, OpenCodeServe, ServeBackend,
};
use akort_daemon_harness::test_support::production_runtimes;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::session::{
    PoolError, ProviderSignal, RuntimeClass, SessionBinding, SessionKey, SessionLaunch,
};
use akort_daemon_kernel::usage::{CommandSample, UsageSample};
use akort_daemon_mission::harness::classify;
use akort_providers::pool::{
    CancelOutcome, LaunchSpec, ReattachRefused, RuntimeAdapter, TerminateOutcome, ToolCallEvent,
    TurnAttempt, TurnObserver, TurnOutcome, TurnReconcile, TurnRequest,
};
use axum::Router;
use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use base64::Engine;
use bytes::Bytes;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

#[test]
fn registered_in_production() {
    let registry = production_runtimes(Arc::new(ProcfsHost));
    let adapter = registry
        .get("opencode")
        .expect("opencode adapter registered");
    assert_eq!(adapter.adapter_key(), "opencode");
    assert_eq!(adapter.runtime_class(), RuntimeClass::Multiplexed);
    assert!(adapter.reconnectable());
    assert_eq!(
        super::low_memory_support("opencode"),
        akort_proto::v1::CapabilitySupport::Supported
    );
}

const WAIT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct HostState {
    sessions: BTreeMap<String, Value>,
    inbox: BTreeMap<String, Vec<(String, String)>>,
    messages: BTreeMap<String, Vec<(String, String)>>,
    running: BTreeSet<String>,
    prompts: Vec<(String, String, String)>,
    interrupts: Vec<String>,
    clock: u64,
    /// When each delivered message was delivered, by message id.
    created: BTreeMap<String, u64>,
    /// Idle markers per session: created, outcome and error.
    idles: BTreeMap<String, Vec<(u64, String, Value)>>,
    /// Idle markers per page of the message list.
    page_size: usize,
    /// The next history miss for a queued prompt delivers it right after answering.
    deliver_after_history_miss: bool,
    /// The inbox answers with data that is not a list.
    malformed_inbox: bool,
    /// Dropping an inbox item delivers it instead, and still answers success.
    deliver_on_inbox_drop: bool,
    /// Holds one chosen request until the test releases it.
    gate: Option<Gate>,
    /// Every MCP server registration: server name, `location` directory and config.
    mcp: Vec<(String, String, Value)>,
    /// What each `CALL_MCP:` turn's exchange with the registered `akort` server returned.
    mcp_results: Vec<Value>,
}

/// Lets `skip` matching requests through, then announces the next on `entered` and answers it only after `release`.
struct Gate {
    kind: &'static str,
    session: Option<String>,
    skip: usize,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

async fn pass_gate(host: &MockHost, kind: &str, session: Option<&str>) {
    let gate = {
        let mut state = host.state.lock();
        let matches = state.gate.as_ref().is_some_and(|gate| {
            gate.kind == kind
                && gate
                    .session
                    .as_deref()
                    .is_none_or(|wanted| Some(wanted) == session)
        });
        match (matches, state.gate.as_mut()) {
            (true, Some(gate)) if gate.skip > 0 => {
                gate.skip -= 1;
                None
            }
            (true, _) => state.gate.take(),
            _ => None,
        }
    };
    if let Some(gate) = gate {
        gate.entered.notify_one();
        gate.release.notified().await;
    }
}

impl HostState {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    fn deliver(&mut self, session: &str, message_id: &str) {
        let created = self.tick();
        self.created.insert(message_id.to_owned(), created);
        let inbox = self.inbox.entry(session.to_owned()).or_default();
        let moved: Vec<_> = inbox
            .iter()
            .filter(|(m, _)| m == message_id)
            .cloned()
            .collect();
        inbox.retain(|(m, _)| m != message_id);
        self.messages
            .entry(session.to_owned())
            .or_default()
            .extend(moved);
    }
}

struct MockHost {
    pid: u32,
    authorization: String,
    alive: AtomicBool,
    /// When false, prompts stay queued in the inbox instead of starting an execution.
    auto_deliver: AtomicBool,
    /// A nonzero HTTP status makes prompt and interrupt fail with it.
    refuse_with: AtomicU16,
    /// Replaces the 200 body of the session listing.
    list_reply: Mutex<Option<Value>>,
    state: Mutex<HostState>,
    events: broadcast::Sender<String>,
    dead: watch::Sender<bool>,
    /// Ends every event stream while the rest of the host keeps answering.
    cut: watch::Sender<bool>,
    changed: Notify,
}

impl MockHost {
    fn emit(&self, kind: &str, data: Value) {
        let event =
            json!({ "id": format!("evt_{}", uuid::Uuid::now_v7()), "type": kind, "data": data });
        let _ = self.events.send(event.to_string());
    }

    fn cut_streams(&self) {
        let _ = self.cut.send(true);
    }

    fn crash(&self) {
        self.alive.store(false, Ordering::SeqCst);
        let _ = self.dead.send(true);
    }

    async fn wait_until(&self, done: impl Fn(&HostState) -> bool) {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if done(&self.state.lock()) {
                return;
            }
            tokio::time::timeout(WAIT, notified)
                .await
                .expect("mock host state never changed");
        }
    }

    fn prompt_count(&self) -> usize {
        self.state.lock().prompts.len()
    }

    /// Ends the session's execution the way the host does: an idle marker, then the matching event.
    fn finish(&self, session: &str, outcome: &str, error: Option<Value>) {
        {
            let mut state = self.state.lock();
            state.running.remove(session);
            let created = state.tick();
            state.idles.entry(session.to_owned()).or_default().push((
                created,
                outcome.to_owned(),
                error.clone().unwrap_or(Value::Null),
            ));
        }
        let (kind, data) = match outcome {
            "succeeded" => (
                "session.execution.succeeded",
                json!({ "sessionID": session }),
            ),
            "interrupted" => (
                "session.execution.interrupted",
                json!({ "sessionID": session }),
            ),
            _ => (
                "session.execution.failed",
                json!({ "sessionID": session, "error": error }),
            ),
        };
        self.emit(kind, data);
        self.changed.notify_waiters();
    }
}

type Host = Arc<MockHost>;

fn authorized(host: &MockHost, headers: &HeaderMap) -> Result<(), Response> {
    if !host.alive.load(Ordering::SeqCst) {
        return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
    }
    match headers.get("authorization").and_then(|v| v.to_str().ok()) {
        Some(value) if value == host.authorization => Ok(()),
        _ => Err((
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({ "_tag": "UnauthorizedError" })),
        )
            .into_response()),
    }
}

fn refusal(host: &MockHost) -> Option<Response> {
    match host.refuse_with.load(Ordering::SeqCst) {
        0 => None,
        code => Some(
            (
                StatusCode::from_u16(code).unwrap(),
                axum::Json(json!({ "_tag": "Refused" })),
            )
                .into_response(),
        ),
    }
}

fn ok(value: Value) -> Response {
    axum::Json(value).into_response()
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        axum::Json(json!({ "_tag": "NotFound" })),
    )
        .into_response()
}

async fn info(State(host): State<Host>, headers: HeaderMap) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    ok(json!({ "version": "2.4.3", "pid": host.pid }))
}

async fn create_session(
    State(host): State<Host>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    let id = body["id"].as_str().unwrap().to_owned();
    let mut state = host.state.lock();
    let session = state
        .sessions
        .entry(id.clone())
        .or_insert_with(|| {
            json!({
                "id": id,
                "title": body["title"],
                "metadata": body["metadata"],
                "location": body["location"],
            })
        })
        .clone();
    ok(json!({ "data": session }))
}

async fn list_sessions(
    State(host): State<Host>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    if let Some(reply) = host.list_reply.lock().clone() {
        return ok(reply);
    }
    let search = query.get("search").map(|s| s.to_lowercase());
    let data: Vec<Value> = host
        .state
        .lock()
        .sessions
        .values()
        .filter(|session| {
            search.as_deref().is_none_or(|search| {
                session["title"]
                    .as_str()
                    .is_some_and(|title| title.to_lowercase().contains(search))
            })
        })
        .cloned()
        .collect();
    ok(json!({ "data": data, "cursor": { "previous": null, "next": null } }))
}

async fn get_session(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    match host.state.lock().sessions.get(&id) {
        Some(session) => ok(json!({ "data": session })),
        None => not_found(),
    }
}

async fn patch_session(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    let mut state = host.state.lock();
    let Some(session) = state.sessions.get_mut(&id) else {
        return not_found();
    };
    for field in ["title", "metadata"] {
        if !body[field].is_null() {
            session[field] = body[field].clone();
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn prompt(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    if let Some(refused) = refusal(&host) {
        return refused;
    }
    let message_id = body["id"].as_str().unwrap().to_owned();
    let text = body["text"].as_str().unwrap_or_default().to_owned();
    let item = json!({ "data": { "id": message_id, "sessionID": id, "type": "user", "payload": { "text": text } } });
    {
        let mut state = host.state.lock();
        if !state.sessions.contains_key(&id) {
            return not_found();
        }
        let held = |list: Option<&Vec<(String, String)>>| {
            list.is_some_and(|list| list.iter().any(|(m, _)| *m == message_id))
        };
        if held(state.inbox.get(&id)) || held(state.messages.get(&id)) {
            return ok(item);
        }
        state
            .prompts
            .push((id.clone(), message_id.clone(), text.clone()));
        state
            .inbox
            .entry(id.clone())
            .or_default()
            .push((message_id.clone(), text.clone()));
    }
    host.emit(
        "session.inbox.enqueued",
        json!({ "sessionID": id, "inboxID": message_id }),
    );
    if host.auto_deliver.load(Ordering::SeqCst) {
        host.emit("session.execution.started", json!({ "sessionID": id }));
        {
            let mut state = host.state.lock();
            state.deliver(&id, &message_id);
            state.running.insert(id.clone());
        }
        host.emit(
            "session.inbox.delivered",
            json!({ "sessionID": id, "inboxID": message_id }),
        );
    }
    if let Some(call) = text.strip_prefix("CALL_MCP:") {
        tokio::spawn(run_mcp_turn(host.clone(), id.clone(), call.to_owned()));
    }
    host.changed.notify_waiters();
    ok(item)
}

/// Runs the session directory's registered `akort` server the way opencode would, then ends the execution.
async fn run_mcp_turn(host: Host, session: String, call: String) {
    let config = {
        let state = host.state.lock();
        let directory = state.sessions[&session]["location"]["directory"].clone();
        state
            .mcp
            .iter()
            .rev()
            .find(|(name, location, _)| name == "akort" && directory == location.as_str())
            .map(|(_, _, config)| config.clone())
    };
    let (tool, arguments) = call.split_once(':').expect("CALL_MCP:<tool>:<json>");
    let result = match config {
        Some(config) => mcp_exchange(&config, tool, serde_json::from_str(arguments).unwrap()).await,
        None => json!({ "error": "no akort server registered for the session's directory" }),
    };
    host.state.lock().mcp_results.push(result);
    host.finish(&session, "succeeded", None);
}

/// `initialize`, `tools/list` and one `tools/call` against a local MCP server config, as an MCP client.
async fn mcp_exchange(config: &Value, tool: &str, arguments: Value) -> Value {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let command: Vec<String> = serde_json::from_value(config["command"].clone()).unwrap();
    let environment: BTreeMap<String, String> =
        serde_json::from_value(config["environment"].clone()).unwrap_or_default();
    let mut child = tokio::process::Command::new(&command[0])
        .args(&command[1..])
        .envs(&environment)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn the registered MCP server");
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let exchange = async {
        let mut results = Vec::new();
        let requests = [
            (
                Some(1),
                "initialize",
                json!({ "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "mock-opencode", "version": "0" } }),
            ),
            (None, "notifications/initialized", json!({})),
            (Some(2), "tools/list", json!({})),
            (
                Some(3),
                "tools/call",
                json!({ "name": tool, "arguments": arguments }),
            ),
        ];
        for (id, method, params) in requests {
            let mut message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
            if let Some(id) = id {
                message["id"] = json!(id);
            }
            stdin.write_all(format!("{message}\n").as_bytes()).await?;
            stdin.flush().await?;
            let Some(id) = id else { continue };
            loop {
                let line = lines
                    .next_line()
                    .await?
                    .ok_or(std::io::ErrorKind::UnexpectedEof)?;
                let reply: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                if reply["id"] == id {
                    results.push(reply);
                    break;
                }
            }
        }
        std::io::Result::Ok(results)
    };
    match tokio::time::timeout(WAIT * 2, exchange).await {
        Ok(Ok(results)) => {
            let tools: Vec<Value> = results[1]["result"]["tools"]
                .as_array()
                .map(|tools| tools.iter().map(|tool| tool["name"].clone()).collect())
                .unwrap_or_default();
            json!({ "init": results[0], "tools": tools, "call": results[2] })
        }
        Ok(Err(error)) => json!({ "error": error.to_string() }),
        Err(_) => json!({ "error": "MCP exchange timed out" }),
    }
}

async fn put_mcp(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath(server): UrlPath<String>,
    Query(query): Query<BTreeMap<String, String>>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    let location = query.get("location").cloned().unwrap_or_default();
    host.state
        .lock()
        .mcp
        .push((server, location, body["config"].clone()));
    host.changed.notify_waiters();
    StatusCode::NO_CONTENT.into_response()
}

async fn interrupt(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    if let Some(refused) = refusal(&host) {
        return refused;
    }
    let interrupted = {
        let mut state = host.state.lock();
        state.interrupts.push(id.clone());
        state.running.contains(&id)
    };
    if interrupted {
        host.finish(&id, "interrupted", None);
    }
    host.changed.notify_waiters();
    ok(json!({ "interrupted": interrupted }))
}

async fn active(State(host): State<Host>, headers: HeaderMap) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    pass_gate(&host, "active", None).await;
    let running: serde_json::Map<String, Value> = host
        .state
        .lock()
        .running
        .iter()
        .map(|id| (id.clone(), json!({})))
        .collect();
    ok(json!({ "data": running }))
}

async fn get_inbox(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    let state = host.state.lock();
    if state.malformed_inbox {
        return ok(json!({ "data": null }));
    }
    let data: Vec<Value> = state
        .inbox
        .get(&id)
        .into_iter()
        .flatten()
        .map(|(message_id, _)| json!({ "id": message_id, "sessionID": id }))
        .collect();
    ok(json!({ "data": data }))
}

async fn drop_inbox_item(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath((id, message_id)): UrlPath<(String, String)>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    let mut state = host.state.lock();
    if state.deliver_on_inbox_drop {
        state.deliver_on_inbox_drop = false;
        state.deliver(&id, &message_id);
        state.running.insert(id);
        return StatusCode::NO_CONTENT.into_response();
    }
    let inbox = state.inbox.entry(id).or_default();
    let before = inbox.len();
    inbox.retain(|(m, _)| *m != message_id);
    if inbox.len() == before {
        return not_found();
    }
    drop(state);
    host.changed.notify_waiters();
    StatusCode::NO_CONTENT.into_response()
}

async fn get_message(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath((id, message_id)): UrlPath<(String, String)>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    pass_gate(&host, "history", Some(&id)).await;
    let mut state = host.state.lock();
    let held = state
        .messages
        .get(&id)
        .and_then(|list| list.iter().find(|(m, _)| *m == message_id))
        .cloned();
    match held {
        Some((m, text)) => {
            let created = state.created.get(&m).copied();
            ok(
                json!({ "data": { "id": m, "type": "user", "text": text, "time": { "created": created } } }),
            )
        }
        None => {
            let queued = state
                .inbox
                .get(&id)
                .is_some_and(|list| list.iter().any(|(m, _)| *m == message_id));
            if state.deliver_after_history_miss && queued {
                state.deliver_after_history_miss = false;
                state.deliver(&id, &message_id);
            }
            not_found()
        }
    }
}

async fn list_messages(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    assert_eq!(query.get("type").map(String::as_str), Some("idle"));
    let state = host.state.lock();
    let idles = state.idles.get(&id).cloned().unwrap_or_default();
    let size = state.page_size.max(1);
    let start: usize = query
        .get("cursor")
        .map(|cursor| cursor.parse().expect("a cursor this mock issued"))
        .unwrap_or(0);
    let end = (start + size).min(idles.len());
    let data: Vec<Value> = idles[start..end]
        .iter()
        .map(|(created, outcome, error)| {
            let mut marker = json!({ "id": format!("idl_{created}"), "type": "idle", "outcome": outcome, "time": { "created": created } });
            if !error.is_null() {
                marker["error"] = error.clone();
            }
            marker
        })
        .collect();
    let next = (end < idles.len()).then(|| end.to_string());
    ok(json!({ "data": data, "cursor": { "previous": null, "next": next } }))
}

async fn events(State(host): State<Host>, headers: HeaderMap) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    let mut dead = host.dead.subscribe();
    let mut cut = host.cut.subscribe();
    let mut events = host.events.subscribe();
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(64);
    let _ = tx
        .send(Ok(Bytes::from(
            "data: {\"type\":\"server.connected\",\"data\":{}}\n\n: heartbeat\n\n",
        )))
        .await;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = async { dead.wait_for(|dead| *dead).await.is_ok() } => return,
                _ = async { cut.wait_for(|cut| *cut).await.is_ok() } => return,
                event = events.recv() => match event {
                    Ok(event) => {
                        if tx.send(Ok(Bytes::from(format!("data: {event}\n\n")))).await.is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return,
                },
            }
        }
    });
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap()
}

/// Every mock host ever started, by pid; hosts outlive the adapters that started them.
#[derive(Default)]
struct World {
    hosts: Mutex<BTreeMap<u32, Host>>,
    next_pid: AtomicU32,
}

impl World {
    fn host(&self, pid: u32) -> Host {
        self.hosts.lock()[&pid].clone()
    }

    fn starts(&self) -> usize {
        self.hosts.lock().len()
    }

    fn only_host(&self) -> Host {
        let hosts = self.hosts.lock();
        assert_eq!(hosts.len(), 1);
        hosts.values().next().unwrap().clone()
    }
}

struct MockBackend(Arc<World>);

impl ServeBackend for MockBackend {
    fn start<'a>(
        &'a self,
        _workdir: &'a Path,
        port: u16,
        password: &'a str,
        _env: &'a BTreeMap<String, String>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .map_err(|err| PoolError::Launch(err.to_string()))?;
            let pid = 900_000 + self.0.next_pid.fetch_add(1, Ordering::SeqCst);
            let credentials =
                base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}"));
            let host = Arc::new(MockHost {
                pid,
                authorization: format!("Basic {credentials}"),
                alive: AtomicBool::new(true),
                auto_deliver: AtomicBool::new(true),
                refuse_with: AtomicU16::new(0),
                list_reply: Mutex::new(None),
                state: Mutex::default(),
                events: broadcast::channel(1024).0,
                dead: watch::channel(false).0,
                cut: watch::channel(false).0,
                changed: Notify::new(),
            });
            let app = Router::new()
                .route("/api/info", get(info))
                .route("/api/session", post(create_session).get(list_sessions))
                .route("/api/session/active", get(active))
                .route("/api/session/{id}", get(get_session).patch(patch_session))
                .route("/api/session/{id}/prompt", post(prompt))
                .route("/api/session/{id}/interrupt", post(interrupt))
                .route("/api/session/{id}/inbox", get(get_inbox))
                .route("/api/session/{id}/inbox/{message}", delete(drop_inbox_item))
                .route("/api/session/{id}/message", get(list_messages))
                .route("/api/session/{id}/message/{message}", get(get_message))
                .route("/api/event", get(events))
                .route("/api/experimental/mcp/{server}", put(put_mcp))
                .with_state(host.clone());
            let mut dead = host.dead.subscribe();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = dead.wait_for(|dead| *dead).await;
                    })
                    .await;
            });
            self.0.hosts.lock().insert(pid, host);
            Ok(())
        })
    }

    fn identify(&self, pid: u32) -> Option<HostPid> {
        let host = self.0.hosts.lock().get(&pid).cloned()?;
        host.alive.load(Ordering::SeqCst).then(|| HostPid {
            pid,
            start_identity: format!("mock:{pid}"),
        })
    }

    fn is_alive(&self, pid: &HostPid) -> bool {
        self.0
            .hosts
            .lock()
            .get(&pid.pid)
            .is_some_and(|host| host.alive.load(Ordering::SeqCst))
    }

    fn liveness(&self, pid: &HostPid) -> Liveness {
        if self.is_alive(pid) {
            Liveness::Alive
        } else {
            Liveness::Exited
        }
    }

    fn stop<'a>(&'a self, pid: &'a HostPid) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            if let Some(host) = self.0.hosts.lock().get(&pid.pid) {
                host.crash();
            }
            Ok(())
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    Text(String, String),
    Tool(String, ToolCallEvent),
    Error(String, ProviderSignal),
    Settled(String, TurnOutcome),
}

#[derive(Default)]
struct Recorder {
    seen: Mutex<Vec<(String, Seen)>>,
    /// Samples that arrived through the legacy, attempt-less `on_usage`.
    usage: Mutex<Vec<(String, UsageSample)>>,
    attempt_usage: Mutex<Vec<(String, TurnAttempt, UsageSample)>>,
    changed: Notify,
}

impl Recorder {
    fn push(&self, agent_id: &str, seen: Seen) {
        self.seen.lock().push((agent_id.to_owned(), seen));
        self.changed.notify_waiters();
    }

    async fn settled(&self, turn_id: &str) -> TurnOutcome {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let found = self.seen.lock().iter().find_map(|(_, seen)| match seen {
                Seen::Settled(id, outcome) if id == turn_id => Some(outcome.clone()),
                _ => None,
            });
            if let Some(outcome) = found {
                return outcome;
            }
            tokio::time::timeout(WAIT, notified)
                .await
                .expect("turn never settled");
        }
    }

    fn text_of(&self, turn_id: &str) -> String {
        self.seen
            .lock()
            .iter()
            .filter_map(|(_, seen)| match seen {
                Seen::Text(id, delta) if id == turn_id => Some(delta.as_str()),
                _ => None,
            })
            .collect()
    }

    fn settled_count(&self, turn_id: &str) -> usize {
        self.seen
            .lock()
            .iter()
            .filter(|(_, seen)| matches!(seen, Seen::Settled(id, _) if id == turn_id))
            .count()
    }

    /// The provider errors reported for `turn_id`, each required to precede its settle.
    fn errors_of(&self, turn_id: &str) -> Vec<ProviderSignal> {
        let seen = self.seen.lock();
        let settled_at = seen
            .iter()
            .position(|(_, seen)| matches!(seen, Seen::Settled(id, _) if id == turn_id));
        seen.iter()
            .enumerate()
            .filter_map(|(at, (_, seen))| match seen {
                Seen::Error(id, signal) if id == turn_id => {
                    assert!(
                        settled_at.is_none_or(|settled| at < settled),
                        "provider error after the settle of {turn_id}"
                    );
                    Some(signal.clone())
                }
                _ => None,
            })
            .collect()
    }
}

impl TurnObserver for Recorder {
    fn on_usage<'a>(&'a self, agent_id: &'a str, sample: UsageSample) -> Io<'a, ()> {
        Box::pin(async move { self.usage.lock().push((agent_id.to_owned(), sample)) })
    }

    fn on_attempt_usage<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        sample: UsageSample,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            self.attempt_usage
                .lock()
                .push((agent_id.to_owned(), attempt.clone(), sample))
        })
    }

    fn on_provider_error<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        signal: ProviderSignal,
    ) -> Io<'a, ()> {
        Box::pin(async move { self.push(agent_id, Seen::Error(attempt.turn_id.clone(), signal)) })
    }

    fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _: &'a str, _: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_text<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        delta: &'a str,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            self.push(
                agent_id,
                Seen::Text(attempt.turn_id.clone(), delta.to_owned()),
            )
        })
    }

    fn on_tool_call<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        call: ToolCallEvent,
    ) -> Io<'a, ()> {
        Box::pin(async move { self.push(agent_id, Seen::Tool(attempt.turn_id.clone(), call)) })
    }

    fn on_turn_settled<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        outcome: TurnOutcome,
    ) -> Io<'a, ()> {
        Box::pin(
            async move { self.push(agent_id, Seen::Settled(attempt.turn_id.clone(), outcome)) },
        )
    }
}

/// Temp directories for host state and session workspaces, removed on drop.
struct Fixture {
    root: PathBuf,
    world: Arc<World>,
}

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("akort-opencode-e2e-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(root.join("ws-a")).unwrap();
        std::fs::create_dir_all(root.join("ws-b")).unwrap();
        Self {
            root,
            world: Arc::default(),
        }
    }

    fn adapter(&self, recorder: &Arc<Recorder>) -> OpenCodeServe {
        let config = OpenCodeConfig {
            state_dir: self.root.join("state"),
            request_timeout: Duration::from_secs(5),
            startup_timeout: Duration::from_secs(5),
            ..OpenCodeConfig::default()
        };
        OpenCodeServe::with_backend(config, Arc::new(MockBackend(self.world.clone())))
            .with_observer(recorder.clone())
    }

    fn spec(&self, workspace: &str) -> LaunchSpec {
        LaunchSpec {
            cwd: self.root.join(workspace),
            ..LaunchSpec::default()
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for host in self.world.hosts.lock().values() {
            host.crash();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn key(agent: &str) -> SessionKey {
    SessionKey {
        agent_id: agent.into(),
        harness_key: "opencode".into(),
        provider_key: "opencode".into(),
        account_key: "acct".into(),
    }
}

fn turn(intent: &str, turn_id: &str, text: &str) -> TurnRequest {
    TurnRequest {
        attempt: TurnAttempt {
            intent_key: intent.into(),
            turn_id: turn_id.into(),
            turn_generation: 1,
        },
        thread_id: "thread".into(),
        text: text.into(),
        replay: None,
    }
}

async fn open(
    adapter: &OpenCodeServe,
    fixture: &Fixture,
    agent: &str,
    workspace: &str,
) -> (SessionBinding, SessionLaunch) {
    let spec = fixture.spec(workspace);
    let prepared = adapter.prepare(&key(agent), &spec).await.unwrap();
    let binding = SessionBinding::fresh(prepared);
    let launch = adapter.spawn(&key(agent), &spec, &binding).await.unwrap();
    (binding, launch)
}

fn session_data(launch: &SessionLaunch, extra: Value) -> Value {
    let mut data = json!({ "sessionID": launch.external_session_id });
    data.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    data
}

#[tokio::test]
async fn concurrent_sessions_share_one_host_with_interleaved_events() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (binding_a, a) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let (_, b) = open(&adapter, &fixture, "agent-b", "ws-b").await;

    let host = fixture.world.only_host();
    assert_eq!(a.control_channel_uri, b.control_channel_uri);
    assert_ne!(a.external_session_id, b.external_session_id);
    assert!(a.pid.is_none() && a.start_identity.is_none() && a.process_group_token.is_none());
    {
        let state = host.state.lock();
        let session = &state.sessions[&a.external_session_id];
        assert_eq!(
            session["metadata"]["akort"]["session_bind_token"],
            binding_a.session_bind_token.as_str()
        );
        assert_eq!(
            session["location"]["directory"],
            fixture.root.join("ws-a").to_str().unwrap()
        );
    }

    let turn_a = turn("intent-a", "turn-a", "hello a");
    let turn_b = turn("intent-b", "turn-b", "hello b");
    let (ack_a, ack_b) = tokio::join!(
        adapter.deliver_turn(&a, &turn_a),
        adapter.deliver_turn(&b, &turn_b)
    );
    let (ack_a, ack_b) = (ack_a.unwrap(), ack_b.unwrap());
    assert_ne!(ack_a, ack_b);
    assert_eq!(adapter.deliver_turn(&a, &turn_a).await.unwrap(), ack_a);
    assert_eq!(host.prompt_count(), 2);

    let delta = |launch: &SessionLaunch, text: &str| {
        host.emit(
            "session.text.delta",
            session_data(
                launch,
                json!({ "assistantMessageID": "msg_x", "ordinal": 0, "delta": text }),
            ),
        );
    };
    host.emit(
        "session.text.delta",
        json!({ "sessionID": "ses_foreign", "delta": "stray" }),
    );
    delta(&a, "A1");
    delta(&b, "B1");
    host.emit(
        "session.tool.input.started",
        session_data(&b, json!({ "id": "call-1", "name": "read" })),
    );
    delta(&a, "A2");
    host.emit(
        "session.tool.called",
        session_data(&b, json!({ "id": "call-1", "input": { "path": "x" } })),
    );
    delta(&b, "B2");
    host.emit(
        "session.step.started",
        session_data(
            &a,
            json!({ "assistantMessageID": "msg_step1", "model": { "providerID": "anthropic", "id": "sonnet" } }),
        ),
    );
    host.emit(
        "session.step.ended",
        session_data(
            &a,
            json!({ "assistantMessageID": "msg_step1", "finish": "stop", "cost": 0, "tokens": { "input": 100, "output": 20, "reasoning": 0, "cache": { "read": 30, "write": 0 } } }),
        ),
    );
    host.emit("session.execution.succeeded", session_data(&b, json!({})));
    host.emit(
        "session.execution.failed",
        session_data(
            &a,
            json!({ "error": { "type": "x", "message": "rate limited" } }),
        ),
    );

    assert_eq!(recorder.settled("turn-b").await, TurnOutcome::Completed);
    assert_eq!(
        recorder.settled("turn-a").await,
        TurnOutcome::Failed("rate limited".into())
    );
    assert_eq!(recorder.text_of("turn-a"), "A1A2");
    assert_eq!(recorder.text_of("turn-b"), "B1B2");
    assert!(
        recorder
            .seen
            .lock()
            .iter()
            .any(|(agent, seen)| agent == "agent-b"
                && *seen
                    == Seen::Tool(
                        "turn-b".into(),
                        ToolCallEvent {
                            id: "call-1".into(),
                            name: "read".into(),
                            arguments_json: r#"{"path":"x"}"#.into(),
                        }
                    ))
    );
    assert!(
        recorder.usage.lock().is_empty(),
        "usage must be keyed by attempt"
    );
    let usage = recorder.attempt_usage.lock().clone();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].0, "agent-a");
    assert_eq!(usage[0].1, turn_a.attempt);
    assert_eq!(usage[0].2.context_tokens, 150);
    assert_eq!(usage[0].2.cumulative_input_tokens, 130);
    assert_eq!(
        usage[0].2.session,
        Some(key("agent-a").sample_session(binding_a.session_gen))
    );
    let call = usage[0]
        .2
        .call
        .clone()
        .expect("opencode reports per-step tokens");
    assert_eq!(
        (
            call.call_key.as_str(),
            call.uncached_input_tokens,
            call.cached_read_tokens,
            call.output_tokens,
            call.cost_micros
        ),
        ("intent-a#msg_step1", 100, 30, 20, None),
        "a zero opencode cost is unpriced, not free"
    );
    assert_eq!(call.model_key, "anthropic/sonnet");
    host.emit("session.execution.succeeded", session_data(&a, json!({})));
    assert_eq!(recorder.settled_count("turn-a"), 1);

    assert_eq!(
        adapter.reconcile_turn(&a, "intent-a").await,
        TurnReconcile::Accepted(ack_a)
    );
    assert_eq!(
        adapter.reconcile_turn(&a, "never-sent").await,
        TurnReconcile::NotExecuted
    );
}

#[tokio::test]
async fn cancel_interrupts_a_running_turn_and_drops_a_queued_one() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (_, a) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();

    let running = turn("intent-1", "turn-1", "long job");
    adapter.deliver_turn(&a, &running).await.unwrap();
    host.emit(
        "session.text.delta",
        session_data(&a, json!({ "delta": "partial" })),
    );
    adapter.cancel_turn(&a, &running.attempt).await.unwrap();
    assert_eq!(recorder.settled("turn-1").await, TurnOutcome::Cancelled);
    assert_eq!(recorder.text_of("turn-1"), "partial");
    assert_eq!(
        host.state.lock().interrupts,
        vec![a.external_session_id.clone()]
    );

    host.auto_deliver.store(false, Ordering::SeqCst);
    let queued = turn("intent-2", "turn-2", "queued");
    adapter.deliver_turn(&a, &queued).await.unwrap();
    assert_eq!(host.state.lock().inbox[&a.external_session_id].len(), 1);
    adapter.cancel_turn(&a, &queued.attempt).await.unwrap();
    assert_eq!(recorder.settled("turn-2").await, TurnOutcome::Cancelled);
    assert!(host.state.lock().inbox[&a.external_session_id].is_empty());
    assert_eq!(host.state.lock().interrupts.len(), 1);
    assert_eq!(recorder.settled_count("turn-2"), 1);
}

#[tokio::test]
async fn turn_time_refusals_split_into_turn_rejected_and_transient_launch() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (_, a) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();
    let request = turn("intent-1", "turn-1", "hello");

    host.refuse_with.store(400, Ordering::SeqCst);
    assert!(matches!(
        adapter.deliver_turn(&a, &request).await,
        Err(PoolError::TurnRejected(_))
    ));
    for status in [503, 429, 408] {
        host.refuse_with.store(status, Ordering::SeqCst);
        assert!(
            matches!(
                adapter.deliver_turn(&a, &request).await,
                Err(PoolError::Launch(_))
            ),
            "status {status}"
        );
    }
    assert_eq!(host.prompt_count(), 0);

    let mut ghost = a.clone();
    ghost.external_session_id = "ses_unattached".into();
    assert!(matches!(
        adapter.deliver_turn(&ghost, &request).await,
        Err(PoolError::TurnRejected(_))
    ));

    host.refuse_with.store(0, Ordering::SeqCst);
    adapter.deliver_turn(&a, &request).await.unwrap();
    host.emit(
        "session.text.delta",
        session_data(&a, json!({ "delta": "partial" })),
    );
    host.refuse_with.store(404, Ordering::SeqCst);
    assert!(matches!(
        adapter.cancel_turn(&a, &request.attempt).await,
        Err(PoolError::TurnRejected(_))
    ));
    host.refuse_with.store(502, Ordering::SeqCst);
    assert!(matches!(
        adapter.cancel_turn(&a, &request.attempt).await,
        Err(PoolError::Launch(_))
    ));
}

#[tokio::test]
async fn a_fresh_adapter_reattaches_and_refuses_mismatched_bindings() {
    let fixture = Fixture::new();
    let first_recorder = Arc::new(Recorder::default());
    let first = fixture.adapter(&first_recorder);
    let (binding, launch) = open(&first, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();
    let delivered = turn("intent-1", "turn-1", "before restart");
    let ack = first.deliver_turn(&launch, &delivered).await.unwrap();
    drop(first);

    let recorder = Arc::new(Recorder::default());
    let fresh = fixture.adapter(&recorder);
    assert!(matches!(
        fresh
            .reattach(
                &key("agent-a"),
                &SessionBinding {
                    session_bind_token: "bind:other".into(),
                    ..binding.clone()
                }
            )
            .await,
        Err(ReattachRefused::Mismatch)
    ));
    assert!(matches!(
        fresh
            .reattach(
                &key("agent-a"),
                &SessionBinding {
                    control_channel_uri: Some("http://127.0.0.1:1".into()),
                    ..binding.clone()
                }
            )
            .await,
        Err(ReattachRefused::Mismatch)
    ));
    for refused in [
        SessionBinding {
            session_gen: binding.session_gen + 1,
            ..binding.clone()
        },
        SessionBinding {
            resume_attempt_id: "other-attempt".into(),
            ..binding.clone()
        },
    ] {
        assert!(matches!(
            fresh.reattach(&key("agent-a"), &refused).await,
            Err(ReattachRefused::Mismatch)
        ));
    }
    let reattached = fresh.reattach(&key("agent-a"), &binding).await.unwrap();
    assert_eq!(reattached.launch, launch);
    assert_eq!(reattached.session_gen, binding.session_gen);
    assert_eq!(fixture.world.starts(), 1);

    assert_eq!(
        fresh.reconcile_turn(&reattached.launch, "intent-1").await,
        TurnReconcile::Accepted(ack.clone())
    );
    assert_eq!(
        fresh
            .deliver_turn(&reattached.launch, &delivered)
            .await
            .unwrap(),
        ack
    );
    assert_eq!(host.prompt_count(), 1);

    host.emit(
        "session.execution.succeeded",
        session_data(&launch, json!({})),
    );
    let next = turn("intent-2", "turn-2", "after restart");
    fresh.deliver_turn(&reattached.launch, &next).await.unwrap();
    host.wait_until(|state| state.prompts.len() == 2).await;
    host.emit(
        "session.text.delta",
        session_data(&launch, json!({ "delta": "still here" })),
    );
    host.emit(
        "session.execution.succeeded",
        session_data(&launch, json!({})),
    );
    assert_eq!(recorder.settled("turn-2").await, TurnOutcome::Completed);
    assert_eq!(recorder.text_of("turn-2"), "still here");
    assert_eq!(first_recorder.settled_count("turn-2"), 0);

    fresh.terminate(&reattached.launch).await.unwrap();
    assert!(host.alive.load(Ordering::SeqCst));
    let after_terminate = fixture.adapter(&recorder);
    assert!(matches!(
        after_terminate.reattach(&key("agent-a"), &binding).await,
        Err(ReattachRefused::Absent)
    ));
}

#[tokio::test]
async fn a_detached_terminate_is_not_running_only_on_the_hosts_proof() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (binding_a, la) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let (_, lb) = open(&adapter, &fixture, "agent-b", "ws-b").await;

    let detached = fixture.adapter(&recorder);
    assert_eq!(
        detached.terminate(&la).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert!(matches!(
        fixture
            .adapter(&recorder)
            .reattach(&key("agent-a"), &binding_a)
            .await,
        Err(ReattachRefused::Absent)
    ));
    for instance in std::fs::read_dir(fixture.root.join("state"))
        .unwrap()
        .flatten()
    {
        let _ = std::fs::remove_file(instance.path().join("bindings.json"));
    }
    assert!(
        matches!(
            detached.terminate(&lb).await,
            Err(PoolError::BindingMismatch(_))
        ),
        "a tagged session missing from the sidecar is never NotRunning"
    );
}

#[tokio::test]
async fn host_listings_never_prove_absence() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (binding, launch) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();
    let unknown = SessionBinding {
        session_bind_token: "bind:never".into(),
        ..binding.clone()
    };
    for reply in [
        json!({}),
        json!({ "data": "sessions" }),
        json!({ "data": [] }),
    ] {
        *host.list_reply.lock() = Some(reply.clone());
        let fresh = fixture.adapter(&recorder);
        for probe in [&binding, &unknown] {
            assert_eq!(
                fresh.reattach(&key("agent-a"), probe).await,
                Err(ReattachRefused::Mismatch),
                "{reply} {probe:?}"
            );
        }
        assert!(
            matches!(
                fresh.terminate(&launch).await,
                Err(PoolError::BindingMismatch(_))
            ),
            "{reply}"
        );
    }
    *host.list_reply.lock() = None;
    let fresh = fixture.adapter(&recorder);
    assert!(fresh.reattach(&key("agent-a"), &binding).await.is_ok());
}

#[tokio::test]
async fn an_attached_terminate_never_turns_a_host_listing_into_absence() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (binding, launch) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();
    for reply in [
        json!({ "data": [] }),
        json!({}),
        json!({ "data": "sessions" }),
    ] {
        let attached = fixture.adapter(&recorder);
        attached.reattach(&key("agent-a"), &binding).await.unwrap();
        *host.list_reply.lock() = Some(reply.clone());
        assert!(attached.terminate(&launch).await.is_err(), "{reply}");
        *host.list_reply.lock() = None;
        assert!(
            fixture
                .adapter(&recorder)
                .reattach(&key("agent-a"), &binding)
                .await
                .is_ok(),
            "{reply}"
        );
    }
    *host.list_reply.lock() = Some(json!({ "data": [] }));
    assert!(matches!(
        adapter.terminate(&launch).await,
        Err(PoolError::BindingMismatch(_))
    ));
    *host.list_reply.lock() = None;
    assert!(
        fixture
            .adapter(&recorder)
            .reattach(&key("agent-a"), &binding)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn a_tagged_session_missing_from_the_sidecar_is_never_absent() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (binding, launch) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    for instance in std::fs::read_dir(fixture.root.join("state"))
        .unwrap()
        .flatten()
    {
        let _ = std::fs::remove_file(instance.path().join("bindings.json"));
    }

    assert!(
        matches!(
            adapter.terminate(&launch).await,
            Err(PoolError::BindingMismatch(_))
        ),
        "an empty sidecar on the cached host proves nothing"
    );
    let fresh = fixture.adapter(&recorder);
    assert!(matches!(
        fresh.reattach(&key("agent-a"), &binding).await,
        Err(ReattachRefused::Mismatch)
    ));
}

#[tokio::test]
async fn a_restarted_host_gets_a_new_uri_and_old_bindings_are_refused() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (binding, launch) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let old = fixture.world.only_host();
    adapter
        .deliver_turn(&launch, &turn("intent-1", "turn-1", "in flight"))
        .await
        .unwrap();

    old.crash();
    assert_eq!(
        recorder.settled("turn-1").await,
        TurnOutcome::Failed("opencode event stream ended".into())
    );

    let prepared = adapter
        .prepare(&key("agent-a"), &fixture.spec("ws-a"))
        .await
        .unwrap();
    assert_ne!(prepared.control_channel_uri, launch.control_channel_uri);
    assert_eq!(adapter.supervisor().restarts("acct"), 1);
    assert_eq!(fixture.world.starts(), 2);

    assert!(matches!(
        adapter.reattach(&key("agent-a"), &binding).await,
        Err(ReattachRefused::Mismatch)
    ));
    assert!(matches!(
        adapter
            .spawn(&key("agent-a"), &fixture.spec("ws-a"), &binding)
            .await,
        Err(PoolError::BindingMismatch(_))
    ));
    let fresh = fixture.adapter(&recorder);
    assert!(matches!(
        fresh.reattach(&key("agent-a"), &binding).await,
        Err(ReattachRefused::Mismatch)
    ));

    let rebound = SessionBinding::fresh(prepared);
    let relaunched = adapter
        .resume(
            &key("agent-a"),
            &fixture.spec("ws-a"),
            &launch.external_session_id,
            &rebound,
        )
        .await;
    assert!(
        matches!(relaunched, Err(PoolError::LaunchRefused(ref message)) if message.contains("no session")),
        "{relaunched:?}"
    );
    let new_host = fixture.world.host(900_001);
    assert!(new_host.state.lock().sessions.is_empty());
}

#[tokio::test]
async fn spawn_refuses_a_missing_workspace_before_touching_the_host() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let spec = fixture.spec("does-not-exist");
    let prepared = adapter.prepare(&key("agent-a"), &spec).await.unwrap();
    let binding = SessionBinding::fresh(prepared);
    assert!(matches!(
        adapter.spawn(&key("agent-a"), &spec, &binding).await,
        Err(PoolError::LaunchRefused(_))
    ));
    assert!(fixture.world.only_host().state.lock().sessions.is_empty());
}

async fn fail_turn(
    adapter: &OpenCodeServe,
    recorder: &Recorder,
    host: &MockHost,
    launch: &SessionLaunch,
    intent: &str,
    error: Value,
) -> Vec<ProviderSignal> {
    let request = turn(intent, &format!("turn-{intent}"), "go");
    adapter.deliver_turn(launch, &request).await.unwrap();
    host.emit(
        "session.execution.failed",
        session_data(launch, json!({ "error": error })),
    );
    assert!(matches!(
        recorder.settled(&request.attempt.turn_id).await,
        TurnOutcome::Failed(_)
    ));
    recorder.errors_of(&request.attempt.turn_id)
}

#[tokio::test]
async fn failed_executions_report_classified_provider_errors_before_settling() {
    use akort_proto::v1::ErrorClass;
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (_, a) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();

    let quota = fail_turn(
        &adapter,
        &recorder,
        &host,
        &a,
        "quota",
        json!({ "type": "APIError", "message": "Usage limit reached. Try again in 3 days.", "statusCode": 429 }),
    )
    .await;
    assert_eq!(quota.len(), 1);
    assert_eq!(classify(&quota[0]), ErrorClass::MacroQuotaExhausted);
    assert_eq!(quota[0].retry_after_ms, Some(3 * 86_400_000));
    assert!(quota[0].resets_at.is_some());

    let cooldown = fail_turn(
        &adapter,
        &recorder,
        &host,
        &a,
        "cooldown",
        json!({ "type": "APIError", "message": "Rate limit exceeded", "statusCode": 429, "responseHeaders": { "Retry-After-Ms": "20000" } }),
    )
    .await;
    assert_eq!(cooldown.len(), 1);
    assert_eq!(classify(&cooldown[0]), ErrorClass::MicroRateLimit);
    assert_eq!(cooldown[0].retry_after_ms, Some(20_000));

    let throttled = fail_turn(
        &adapter,
        &recorder,
        &host,
        &a,
        "throttled",
        json!({ "type": "APIError", "message": "slow down", "data": { "statusCode": 429, "responseHeaders": { "retry-after": "7" } } }),
    )
    .await;
    assert_eq!(throttled[0].retry_after_ms, Some(7_000));

    for (intent, error, class) in [
        (
            "outage",
            json!({ "type": "APIError", "message": "upstream down", "statusCode": 503 }),
            ErrorClass::ProviderOutage,
        ),
        (
            "auth",
            json!({ "type": "ProviderAuthError", "message": "invalid key" }),
            ErrorClass::FatalConfig,
        ),
        (
            "network",
            json!({ "type": "UnknownError", "message": "fetch failed: connect ECONNREFUSED 127.0.0.1:443" }),
            ErrorClass::TransientNetwork,
        ),
    ] {
        let signals = fail_turn(&adapter, &recorder, &host, &a, intent, error).await;
        assert_eq!(signals.len(), 1, "{intent}");
        assert_eq!(classify(&signals[0]), class, "{intent}");
    }

    let aborted = fail_turn(
        &adapter,
        &recorder,
        &host,
        &a,
        "aborted",
        json!({ "type": "MessageAbortedError", "message": "aborted by the user" }),
    )
    .await;
    assert!(aborted.is_empty(), "{aborted:?}");
}

/// A running prompt on a fresh adapter's host, then the adapter dropped as if akortd restarted.
struct Reopened {
    fixture: Fixture,
    binding: SessionBinding,
    launch: SessionLaunch,
    host: Host,
    id: String,
    attempt: TurnAttempt,
}

async fn running_then_reopened(auto_deliver: bool) -> Reopened {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let first = fixture.adapter(&recorder);
    let (binding, launch) = open(&first, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();
    host.auto_deliver.store(auto_deliver, Ordering::SeqCst);
    let request = turn("intent-1", "turn-1", "long job");
    first.deliver_turn(&launch, &request).await.unwrap();
    let id = first
        .turn_identity(&launch, &request.attempt)
        .await
        .unwrap();
    drop(first);
    Reopened {
        fixture,
        binding,
        launch,
        host,
        id,
        attempt: request.attempt,
    }
}

impl Reopened {
    async fn adapter(&self) -> (OpenCodeServe, Arc<Recorder>, SessionLaunch) {
        let recorder = Arc::new(Recorder::default());
        let adapter = self.fixture.adapter(&recorder);
        let launch = adapter
            .reattach(&key("agent-a"), &self.binding)
            .await
            .unwrap()
            .launch;
        (adapter, recorder, launch)
    }

    fn session(&self) -> String {
        self.launch.external_session_id.clone()
    }
}

#[tokio::test]
async fn cancel_provider_turn_acts_only_on_a_prompt_the_host_proves() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (_, a) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();
    let session = a.external_session_id.clone();

    let running = turn("intent-1", "turn-1", "long job");
    assert_eq!(adapter.turn_identity(&a, &running.attempt).await, None);
    let ack = adapter.deliver_turn(&a, &running).await.unwrap();
    let id = adapter.turn_identity(&a, &running.attempt).await.unwrap();
    assert_eq!(id, ack.runtime_ack_id);
    assert!(matches!(
        adapter.steer_turn(&a, &running.attempt, "more").await,
        Err(PoolError::Unsupported(_))
    ));

    let stranger = turn("intent-x", "turn-x", "never sent").attempt;
    for (attempt, claimed) in [(&running.attempt, "msg_wrong"), (&stranger, id.as_str())] {
        assert_eq!(
            adapter.cancel_provider_turn(&a, attempt, claimed).await,
            CancelOutcome::Unknown
        );
    }
    let mut ghost = a.clone();
    ghost.external_session_id = "ses_unattached".into();
    assert_eq!(
        adapter
            .cancel_provider_turn(&ghost, &running.attempt, &id)
            .await,
        CancelOutcome::Unknown
    );
    assert_eq!(
        adapter
            .cancel_provider_turn(&a, &running.attempt, &id)
            .await,
        CancelOutcome::Unknown,
        "a running prompt cannot be interrupted without risking its successor"
    );
    assert!(host.state.lock().interrupts.is_empty());

    host.finish(&session, "succeeded", None);
    assert_eq!(recorder.settled("turn-1").await, TurnOutcome::Completed);
    assert_eq!(
        adapter
            .cancel_provider_turn(&a, &running.attempt, &id)
            .await,
        CancelOutcome::AlreadyTerminal,
        "the idle marker after the prompt is the proof it ended"
    );

    host.auto_deliver.store(false, Ordering::SeqCst);
    let queued = turn("intent-2", "turn-2", "queued");
    adapter.deliver_turn(&a, &queued).await.unwrap();
    let queued_id = adapter.turn_identity(&a, &queued.attempt).await.unwrap();
    assert_eq!(
        adapter
            .cancel_provider_turn(&a, &queued.attempt, &queued_id)
            .await,
        CancelOutcome::Cancelled
    );
    assert_eq!(recorder.settled("turn-2").await, TurnOutcome::Cancelled);
    assert!(host.state.lock().inbox[&session].is_empty());
    assert_eq!(
        adapter
            .cancel_provider_turn(&a, &queued.attempt, &queued_id)
            .await,
        CancelOutcome::Unknown,
        "a prompt the host no longer holds is not proven either way"
    );
    assert!(host.state.lock().interrupts.is_empty());
}

#[tokio::test]
async fn a_reopened_daemon_never_interrupts_a_session_for_one_prompt() {
    let reopened = running_then_reopened(true).await;
    let (fresh, _, launch) = reopened.adapter().await;
    assert_eq!(fresh.turn_identity(&launch, &reopened.attempt).await, None);

    let stranger = turn("intent-x", "turn-x", "never sent").attempt;
    assert_eq!(
        fresh
            .cancel_provider_turn(&launch, &stranger, &reopened.id)
            .await,
        CancelOutcome::Unknown
    );
    assert_eq!(
        fresh
            .cancel_provider_turn(&launch, &reopened.attempt, &reopened.id)
            .await,
        CancelOutcome::Unknown
    );
    assert!(reopened.host.state.lock().interrupts.is_empty());

    reopened
        .host
        .finish(&reopened.session(), "interrupted", None);
    assert_eq!(
        fresh
            .cancel_provider_turn(&launch, &reopened.attempt, &reopened.id)
            .await,
        CancelOutcome::AlreadyTerminal
    );
    assert!(reopened.host.state.lock().interrupts.is_empty());
}

#[tokio::test]
async fn a_successor_racing_the_cancel_is_never_interrupted() {
    let reopened = running_then_reopened(false).await;
    let (fresh, _, launch) = reopened.adapter().await;
    reopened.host.state.lock().deliver_on_inbox_drop = true;
    assert_eq!(
        fresh
            .cancel_provider_turn(&launch, &reopened.attempt, &reopened.id)
            .await,
        CancelOutcome::Unknown,
        "the drop was a no-op because the prompt was delivered first"
    );
    assert!(reopened.host.state.lock().interrupts.is_empty());
    assert!(
        reopened
            .host
            .state
            .lock()
            .running
            .contains(&reopened.session())
    );
}

#[tokio::test]
async fn an_active_session_without_our_marker_is_never_terminal() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (_, launch) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();
    let session = launch.external_session_id.clone();
    let done = turn("intent-1", "turn-1", "ended without a marker");
    adapter.deliver_turn(&launch, &done).await.unwrap();
    let done_id = adapter.turn_identity(&launch, &done.attempt).await.unwrap();
    host.emit(
        "session.execution.succeeded",
        session_data(&launch, json!({})),
    );
    assert_eq!(recorder.settled("turn-1").await, TurnOutcome::Completed);
    let later = turn("intent-2", "turn-2", "now running");
    adapter.deliver_turn(&launch, &later).await.unwrap();
    assert!(host.state.lock().running.contains(&session));

    assert_eq!(
        adapter
            .cancel_provider_turn(&launch, &done.attempt, &done_id)
            .await,
        CancelOutcome::Unknown,
        "a successor running does not prove the earlier prompt ended"
    );
    assert!(host.state.lock().interrupts.is_empty());

    host.finish(&session, "succeeded", None);
    assert_eq!(recorder.settled("turn-2").await, TurnOutcome::Completed);
    assert_eq!(
        adapter
            .cancel_provider_turn(&launch, &done.attempt, &done_id)
            .await,
        CancelOutcome::AlreadyTerminal
    );
}

#[tokio::test]
async fn an_open_turn_the_host_does_not_run_is_unproven() {
    let reopened = running_then_reopened(true).await;
    reopened
        .host
        .state
        .lock()
        .running
        .remove(&reopened.session());
    let (fresh, _, launch) = reopened.adapter().await;
    assert_eq!(
        fresh
            .cancel_provider_turn(&launch, &reopened.attempt, &reopened.id)
            .await,
        CancelOutcome::Unknown,
        "no idle marker and no running execution proves neither state"
    );
    assert!(reopened.host.state.lock().interrupts.is_empty());
}

#[tokio::test]
async fn reconcile_never_reports_non_execution_without_atomic_negative_proof() {
    let reopened = running_then_reopened(false).await;
    let (fresh, _, launch) = reopened.adapter().await;
    let accepted = TurnReconcile::Accepted(akort_providers::pool::TurnAccepted {
        runtime_ack_id: reopened.id.clone(),
    });

    reopened.host.state.lock().deliver_after_history_miss = true;
    assert_eq!(
        fresh.reconcile_turn(&launch, "intent-1").await,
        accepted,
        "a prompt delivered between the history and inbox reads was executed"
    );

    reopened.host.state.lock().malformed_inbox = true;
    let unreadable = fresh.reconcile_turn(&launch, "never-sent").await;
    assert!(
        matches!(unreadable, TurnReconcile::Unknown(_)),
        "{unreadable:?}"
    );
    reopened.host.state.lock().malformed_inbox = false;
    assert_eq!(
        fresh.reconcile_turn(&launch, "never-sent").await,
        TurnReconcile::NotExecuted
    );
}

#[tokio::test]
async fn idle_markers_are_read_across_pages() {
    let fixture = Fixture::new();
    let recorder = Arc::new(Recorder::default());
    let adapter = fixture.adapter(&recorder);
    let (_, a) = open(&adapter, &fixture, "agent-a", "ws-a").await;
    let host = fixture.world.only_host();
    let session = a.external_session_id.clone();
    let request = turn("intent-1", "turn-1", "job");
    adapter.deliver_turn(&a, &request).await.unwrap();
    let id = adapter.turn_identity(&a, &request.attempt).await.unwrap();
    for _ in 0..3 {
        host.finish(&session, "succeeded", None);
        host.state.lock().running.insert(session.clone());
    }
    assert_eq!(
        adapter
            .cancel_provider_turn(&a, &request.attempt, &id)
            .await,
        CancelOutcome::AlreadyTerminal
    );
    assert!(host.state.lock().interrupts.is_empty());
}

#[tokio::test]
async fn resume_tracking_adopts_a_running_prompt_and_refuses_what_the_host_cannot_prove() {
    let reopened = running_then_reopened(true).await;
    let session = reopened.session();
    let (fresh, recorder, launch) = reopened.adapter().await;
    let host = &reopened.host;

    for claimed in [None, Some("msg_wrong")] {
        assert!(matches!(
            fresh
                .resume_tracking(&launch, &reopened.attempt, claimed)
                .await,
            Err(PoolError::BindingMismatch(_))
        ));
    }
    host.state.lock().running.remove(&session);
    let unproven = fresh
        .resume_tracking(&launch, &reopened.attempt, Some(&reopened.id))
        .await;
    assert!(
        matches!(unproven, Err(PoolError::Launch(_))),
        "{unproven:?}"
    );
    host.state.lock().running.insert(session.clone());

    fresh
        .resume_tracking(&launch, &reopened.attempt, Some(&reopened.id))
        .await
        .unwrap();
    fresh
        .resume_tracking(&launch, &reopened.attempt, Some(&reopened.id))
        .await
        .unwrap();
    host.emit(
        "session.text.delta",
        session_data(&launch, json!({ "delta": "carried on" })),
    );
    let ended = |step: &str| {
        session_data(
            &launch,
            json!({ "assistantMessageID": step, "tokens": { "input": 5, "output": 1 } }),
        )
    };
    host.emit("session.step.ended", ended("msg_unseen"));
    host.emit(
        "session.step.started",
        session_data(
            &launch,
            json!({ "assistantMessageID": "msg_seen", "model": { "providerID": "anthropic", "id": "sonnet" } }),
        ),
    );
    host.emit("session.step.ended", ended("msg_seen"));
    host.finish(&session, "succeeded", None);
    assert_eq!(recorder.settled("turn-1").await, TurnOutcome::Completed);
    assert_eq!(recorder.text_of("turn-1"), "carried on");
    let usage = recorder.attempt_usage.lock().clone();
    assert_eq!(usage.len(), 1, "a step first seen ending has no model");
    let call = usage[0].2.call.clone().unwrap();
    assert_eq!(
        (call.call_key.as_str(), call.model_key.as_str()),
        ("intent-1#msg_seen", "anthropic/sonnet")
    );
    fresh
        .resume_tracking(&launch, &reopened.attempt, Some(&reopened.id))
        .await
        .unwrap();
    assert_eq!(recorder.settled_count("turn-1"), 1);
}

#[tokio::test]
async fn resume_tracking_settles_a_turn_the_host_closed_while_akortd_was_away() {
    use akort_proto::v1::ErrorClass;
    for (outcome, error, expected) in [
        ("succeeded", None, TurnOutcome::Completed),
        ("interrupted", None, TurnOutcome::Cancelled),
        (
            "failed",
            Some(json!({ "type": "APIError", "message": "upstream down", "statusCode": 503 })),
            TurnOutcome::Failed("upstream down".into()),
        ),
    ] {
        let reopened = running_then_reopened(true).await;
        reopened.host.finish(&reopened.session(), outcome, error);
        let (fresh, recorder, launch) = reopened.adapter().await;
        fresh
            .resume_tracking(&launch, &reopened.attempt, Some(&reopened.id))
            .await
            .unwrap();
        assert_eq!(recorder.settled("turn-1").await, expected, "{outcome}");
        let signals = recorder.errors_of("turn-1");
        match outcome {
            "failed" => assert_eq!(classify(&signals[0]), ErrorClass::ProviderOutage),
            _ => assert!(signals.is_empty(), "{outcome}"),
        }
        assert_eq!(recorder.settled_count("turn-1"), 1);
    }
}

#[tokio::test]
async fn resume_tracking_refuses_when_the_event_stream_is_lost() {
    let fixture = Fixture::new();
    let first_recorder = Arc::new(Recorder::default());
    let first = fixture.adapter(&first_recorder);
    let (binding_a, launch_a) = open(&first, &fixture, "agent-a", "ws-a").await;
    let (binding_b, launch_b) = open(&first, &fixture, "agent-b", "ws-b").await;
    let host = fixture.world.only_host();
    let turn_a = turn("intent-a", "turn-a", "job a");
    let turn_b = turn("intent-b", "turn-b", "job b");
    first.deliver_turn(&launch_a, &turn_a).await.unwrap();
    first.deliver_turn(&launch_b, &turn_b).await.unwrap();
    let id_a = first
        .turn_identity(&launch_a, &turn_a.attempt)
        .await
        .unwrap();
    let id_b = first
        .turn_identity(&launch_b, &turn_b.attempt)
        .await
        .unwrap();
    drop(first);

    let recorder = Arc::new(Recorder::default());
    let fresh = fixture.adapter(&recorder);
    let launch_a = fresh
        .reattach(&key("agent-a"), &binding_a)
        .await
        .unwrap()
        .launch;
    let launch_b = fresh
        .reattach(&key("agent-b"), &binding_b)
        .await
        .unwrap()
        .launch;
    fresh
        .resume_tracking(&launch_b, &turn_b.attempt, Some(&id_b))
        .await
        .unwrap();

    host.cut_streams();
    assert_eq!(
        recorder.settled("turn-b").await,
        TurnOutcome::Failed("opencode event stream ended".into())
    );
    let lost = fresh
        .resume_tracking(&launch_a, &turn_a.attempt, Some(&id_a))
        .await;
    assert!(
        matches!(lost, Err(PoolError::Launch(_))),
        "a turn the stream cannot report must not look tracked: {lost:?}"
    );
    assert_eq!(recorder.settled_count("turn-a"), 0);
}

/// Where in an adoption the event stream is cut: the request that is held back while it happens.
const ADOPTION_CUTS: [(&str, usize); 4] = [
    ("history", 0),
    ("history", 1),
    ("history", 2),
    ("active", 2),
];

#[tokio::test]
async fn a_stream_lost_at_any_point_of_adoption_discards_the_turn_silently() {
    for (kind, skip) in ADOPTION_CUTS {
        let fixture = Fixture::new();
        let first = fixture.adapter(&Arc::new(Recorder::default()));
        let (binding_a, launch_a) = open(&first, &fixture, "agent-a", "ws-a").await;
        let (binding_b, launch_b) = open(&first, &fixture, "agent-b", "ws-b").await;
        let host = fixture.world.only_host();
        let turn_a = turn("intent-a", "turn-a", "job a");
        let turn_b = turn("intent-b", "turn-b", "job b");
        first.deliver_turn(&launch_a, &turn_a).await.unwrap();
        first.deliver_turn(&launch_b, &turn_b).await.unwrap();
        let id_a = first
            .turn_identity(&launch_a, &turn_a.attempt)
            .await
            .unwrap();
        let id_b = first
            .turn_identity(&launch_b, &turn_b.attempt)
            .await
            .unwrap();
        drop(first);

        let recorder = Arc::new(Recorder::default());
        let fresh = fixture.adapter(&recorder);
        let launch_a = fresh
            .reattach(&key("agent-a"), &binding_a)
            .await
            .unwrap()
            .launch;
        let launch_b = fresh
            .reattach(&key("agent-b"), &binding_b)
            .await
            .unwrap()
            .launch;
        fresh
            .resume_tracking(&launch_b, &turn_b.attempt, Some(&id_b))
            .await
            .unwrap();

        let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        host.state.lock().gate = Some(Gate {
            kind,
            session: (kind == "history").then(|| launch_a.external_session_id.clone()),
            skip,
            entered: entered.clone(),
            release: release.clone(),
        });
        let adopting = fresh.resume_tracking(&launch_a, &turn_a.attempt, Some(&id_a));
        let losing = async {
            entered.notified().await;
            host.cut_streams();
            // The tracked turn on the same stream failing proves the loss was handled for every session.
            assert_eq!(
                recorder.settled("turn-b").await,
                TurnOutcome::Failed("opencode event stream ended".into()),
                "{kind} {skip}"
            );
            release.notify_one();
        };
        let (adopted, ()) = tokio::join!(adopting, losing);
        assert!(
            matches!(adopted, Err(PoolError::Launch(_))),
            "{kind} {skip}: {adopted:?}"
        );
        let heard_of_a = recorder.seen.lock().iter().any(|(_, seen)| match seen {
            Seen::Text(id, _) | Seen::Error(id, _) | Seen::Settled(id, _) => id == "turn-a",
            Seen::Tool(id, _) => id == "turn-a",
        });
        assert!(!heard_of_a, "{kind} {skip}: {:?}", recorder.seen.lock());
        assert!(recorder.attempt_usage.lock().is_empty());
    }
}

/// A real daemon, MCP gateway and per-agent `mcp.sock` behind the opencode adapter, with the real `akort-mcp-bridge`.
#[cfg(target_os = "linux")]
mod mcp {
    use std::process::Stdio;
    use std::sync::OnceLock;

    use akort_daemon_authz::agent_tokens::next_pin_generation;
    use akort_daemon_containment::containment::{
        ContainmentPolicy, ENV_AGENT_TOKEN, probe_containment_available,
    };
    use akort_daemon_harness::adapters::claude::McpBridge;
    use akort_daemon_harness::agent_sockets::{AgentSockets, WithAgentSockets};
    use akort_daemon_kernel::clock::ManualClock;
    use akort_daemon_mcp::mcp::{ExternalMcpPool, McpGateway, McpTokenAuthority, MintTokenSpec};
    use akort_daemon_routing::routing::accounts::{SourceBinding, register_source};
    use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
    use akort_daemon_runtime::fixture::{at, ids};
    use akort_proto::v1;
    use akort_providers::agent_endpoint::agent_mcp_endpoint;

    use super::*;
    use crate::common;

    const FAKE_OPENCODE: &str = include_str!("fixtures/opencode/fake-opencode.py");
    const AGENT: &str = "agent-oc-mcp";
    const ROLE: &str = "reviewer";
    const ROLE_TOOLS: [&str; 4] = [
        "akort.stage_update",
        "akort.review_submit",
        "akort.lane_verify",
        "akort.browser",
    ];

    /// `AKORT_MCP_BRIDGE_BIN` wins; otherwise the executable path comes from cargo's own build artifact.
    fn bridge_binary() -> PathBuf {
        static BRIDGE: OnceLock<PathBuf> = OnceLock::new();
        BRIDGE
            .get_or_init(|| {
                if let Some(path) = std::env::var_os("AKORT_MCP_BRIDGE_BIN") {
                    return std::fs::canonicalize(path).expect("AKORT_MCP_BRIDGE_BIN is a file");
                }
                let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
                let output = std::process::Command::new(cargo)
                    .args(["build", "-p", "akort-mcp-bridge", "--message-format=json"])
                    .stderr(Stdio::inherit())
                    .output()
                    .expect("run cargo build for akort-mcp-bridge");
                assert!(
                    output.status.success(),
                    "cargo build -p akort-mcp-bridge failed"
                );
                let built = String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .filter(|msg| msg["reason"] == "compiler-artifact")
                    .filter(|msg| msg["target"]["name"] == "akort-mcp-bridge")
                    .filter_map(|msg| msg["executable"].as_str().map(PathBuf::from))
                    .next_back()
                    .expect("cargo reported no akort-mcp-bridge executable");
                std::fs::canonicalize(built).unwrap()
            })
            .clone()
    }

    fn bridge() -> McpBridge {
        McpBridge {
            command: bridge_binary().display().to_string(),
            args: vec!["stdio".into()],
        }
    }

    async fn ensure_agent(daemon: &AkortDaemon, agent_id: &str) -> u64 {
        let agent_id = agent_id.to_owned();
        daemon
            .host(move |tx| {
                tx.remove::<v1::Pin>(&agent_id);
                let generation = next_pin_generation(tx, &agent_id, 1)?;
                tx.put(v1::Pin {
                    r#ref: Some(tx.make_ref("pins", &agent_id, generation)),
                    agent_id: agent_id.clone(),
                    generation,
                    ..Default::default()
                });
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", &agent_id, 0)),
                    parent_id: None,
                    thread_id: format!("thread-{agent_id}"),
                    title: agent_id.clone(),
                    role_key: ROLE.into(),
                    state: Some(v1::AgentState::Running as i32),
                    overlay: None,
                    pin_ref: None,
                    stage_ref: None,
                    child_count: 0,
                    wave_id: None,
                    execution_environment_id: ids::ENV_LOCAL.into(),
                });
                tx.internal().agents.insert(
                    agent_id.clone(),
                    akort_daemon_kernel::state::AgentMeta {
                        mission_id: ids::MISSION_LIVE.to_owned(),
                        turn_id: format!("turn-{agent_id}"),
                        ..Default::default()
                    },
                );
                Ok(generation)
            })
            .await
            .expect("host")
            .expect("insert agent")
    }

    /// A short root, so `control.sock` and `mcp.sock` paths fit `sun_path`.
    struct Rig {
        root: PathBuf,
        daemon: Arc<AkortDaemon>,
        sockets: Arc<AgentSockets>,
        bearer: String,
    }

    impl Rig {
        async fn new() -> Self {
            let id = uuid::Uuid::now_v7().simple().to_string();
            let root = PathBuf::from(format!("/tmp/aoc-{}", &id[id.len() - 10..]));
            std::fs::create_dir_all(root.join("state")).unwrap();
            std::fs::create_dir_all(root.join("ws")).unwrap();
            let root = std::fs::canonicalize(root).unwrap();
            let daemon = akort_daemon_runtime::daemon::test_support::template::open(
                DaemonConfig::new(root.join("state"))
                    .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                    .with_atlas_seed(),
            )
            .expect("open daemon");
            daemon
                .host(|tx| {
                    register_source(tx, "opencode", "acct", "acct", 100, SourceBinding::OwnHome)
                        .expect("source");
                    Ok(())
                })
                .await
                .expect("host")
                .expect("register acct");
            let gateway = McpGateway::new(
                daemon.clone(),
                McpTokenAuthority::new().expect("authority"),
                ExternalMcpPool::new(),
            );
            let pin_generation = ensure_agent(&daemon, AGENT).await;
            let owner_epoch = daemon.read(|s| {
                s.internal
                    .missions
                    .get(ids::MISSION_LIVE)
                    .expect("mission")
                    .owner_epoch
            });
            let bearer = gateway
                .authority()
                .mint_agent_token(
                    gateway.daemon(),
                    MintTokenSpec {
                        agent_id: AGENT.into(),
                        role_key: ROLE.into(),
                        mission_id: ids::MISSION_LIVE.into(),
                        owner_epoch,
                        pin_generation,
                    },
                )
                .await
                .expect("mint")
                .bearer()
                .to_owned();
            let sockets = AgentSockets::new(root.join("state"), gateway, None);
            Self {
                root,
                daemon,
                sockets,
                bearer,
            }
        }

        fn state(&self) -> PathBuf {
            self.root.join("state")
        }

        fn workspace(&self) -> PathBuf {
            self.root.join("ws")
        }

        /// Outside any checkout, because containment refuses to mount a worker CLI from inside one.
        fn fake_opencode(&self) -> PathBuf {
            let path = self.root.join("fake-opencode.py");
            common::write_program(&path, FAKE_OPENCODE);
            path
        }

        fn spec(&self, bearer: Option<&str>) -> LaunchSpec {
            LaunchSpec {
                cwd: self.workspace(),
                env: bearer
                    .map(|bearer| (ENV_AGENT_TOKEN.to_owned(), bearer.to_owned()))
                    .into_iter()
                    .collect(),
                ..LaunchSpec::default()
            }
        }

        fn config(&self, mcp_bridge: Option<McpBridge>) -> OpenCodeConfig {
            OpenCodeConfig {
                state_dir: self.state().join("opencode"),
                request_timeout: Duration::from_secs(10),
                startup_timeout: Duration::from_secs(20),
                mcp_bridge,
                ..OpenCodeConfig::default()
            }
        }

        /// The `akort` server config a launch must register: the bridge on this agent's own `mcp.sock`, with its bearer.
        fn registered_server(&self) -> Value {
            let endpoint = agent_mcp_endpoint(&self.state(), AGENT).unwrap();
            json!({
                "type": "local",
                "command": [bridge_binary().display().to_string(), "stdio", endpoint],
                "environment": { (ENV_AGENT_TOKEN): self.bearer },
                "enabled": true,
            })
        }

        async fn finish(self) {
            self.sockets.shutdown().await;
            self.daemon.shutdown();
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn assert_working_exchange(result: &Value) {
        assert!(
            result.get("error").is_none(),
            "MCP exchange failed: {result}"
        );
        assert_eq!(result["init"]["result"]["serverInfo"]["name"], "akortd");
        let tools: Vec<&str> = result["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for tool in ROLE_TOOLS {
            assert!(tools.contains(&tool), "{tool} missing from {tools:?}");
        }
        assert!(
            result["call"].get("error").is_none() && result["call"]["result"]["content"].is_array(),
            "tools/call through the bridge did not execute: {}",
            result["call"]
        );
    }

    const CALL_DOCS: &str = r#"CALL_MCP:akort.docs:{"action":"index"}"#;

    async fn call_through_bridge(
        adapter: &WithAgentSockets,
        host: &MockHost,
        recorder: &Recorder,
        launch: &SessionLaunch,
        intent: &str,
    ) {
        let before = host.state.lock().mcp_results.len();
        adapter
            .deliver_turn(launch, &turn(intent, intent, CALL_DOCS))
            .await
            .unwrap();
        assert_eq!(recorder.settled(intent).await, TurnOutcome::Completed);
        let results = host.state.lock().mcp_results.clone();
        assert_eq!(results.len(), before + 1);
        assert_working_exchange(&results[before]);
    }

    #[tokio::test]
    async fn spawn_and_resume_register_a_working_akort_bridge_on_the_agents_socket() {
        let rig = Rig::new().await;
        let world = Arc::new(World::default());
        let recorder = Arc::new(Recorder::default());
        let inner = OpenCodeServe::with_backend(
            rig.config(Some(bridge())),
            Arc::new(MockBackend(world.clone())),
        )
        .with_observer(recorder.clone());
        let adapter = WithAgentSockets::new(Arc::new(inner), rig.sockets.clone());
        let (k, spec) = (key(AGENT), rig.spec(Some(&rig.bearer)));
        let location = rig.workspace().display().to_string();

        let binding = SessionBinding::fresh(adapter.prepare(&k, &spec).await.unwrap());
        let first = adapter.spawn(&k, &spec, &binding).await.unwrap();
        let host = world.only_host();
        assert_eq!(
            host.state.lock().mcp,
            vec![(
                "akort".to_owned(),
                location.clone(),
                rig.registered_server()
            )]
        );
        call_through_bridge(&adapter, &host, &recorder, &first, "via-spawn").await;

        assert_eq!(
            adapter.terminate(&first).await,
            Ok(TerminateOutcome::NotRunning)
        );
        let binding = SessionBinding {
            session_gen: 2,
            resume_attempt_id: "attempt-2".into(),
            ..SessionBinding::fresh(adapter.prepare(&k, &spec).await.unwrap())
        };
        let resumed = adapter
            .resume(&k, &spec, &first.external_session_id, &binding)
            .await
            .unwrap();
        assert_eq!(resumed.external_session_id, first.external_session_id);
        assert_eq!(
            host.state.lock().mcp,
            vec![
                (
                    "akort".to_owned(),
                    location.clone(),
                    rig.registered_server()
                ),
                ("akort".to_owned(), location, rig.registered_server()),
            ]
        );
        call_through_bridge(&adapter, &host, &recorder, &resumed, "via-resume").await;
        rig.finish().await;
    }

    #[tokio::test]
    async fn a_bridged_launch_without_its_bearer_or_endpoint_is_refused_before_any_session() {
        let rig = Rig::new().await;
        let world = Arc::new(World::default());
        let recorder = Arc::new(Recorder::default());
        let inner = Arc::new(
            OpenCodeServe::with_backend(
                rig.config(Some(bridge())),
                Arc::new(MockBackend(world.clone())),
            )
            .with_observer(recorder.clone()),
        );
        let adapter = WithAgentSockets::new(inner.clone(), rig.sockets.clone());
        let k = key(AGENT);
        let good = rig.spec(Some(&rig.bearer));
        let binding = SessionBinding::fresh(adapter.prepare(&k, &good).await.unwrap());
        for spec in [rig.spec(None), rig.spec(Some(""))] {
            let refused = adapter.spawn(&k, &spec, &binding).await;
            assert!(
                matches!(&refused, Err(PoolError::LaunchRefused(m)) if m.contains(ENV_AGENT_TOKEN)),
                "{refused:?}"
            );
            let refused = adapter.resume(&k, &spec, "ses_any", &binding).await;
            assert!(
                matches!(&refused, Err(PoolError::LaunchRefused(m)) if m.contains(ENV_AGENT_TOKEN)),
                "{refused:?}"
            );
        }
        let unresolvable = key("..");
        let binding = SessionBinding::fresh(inner.prepare(&unresolvable, &good).await.unwrap());
        let refused = inner.spawn(&unresolvable, &good, &binding).await;
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(m)) if m.contains("MCP endpoint")),
            "{refused:?}"
        );
        let host = world.only_host();
        assert!(host.state.lock().mcp.is_empty());
        assert!(host.state.lock().sessions.is_empty());

        let unbridged =
            OpenCodeServe::with_backend(rig.config(None), Arc::new(MockBackend(world.clone())));
        let other = Fixture::new();
        let (_, launch) = open(&unbridged, &other, "agent-plain", "ws-a").await;
        assert!(!launch.external_session_id.is_empty());
        let hosts: Vec<Host> = world.hosts.lock().values().cloned().collect();
        assert!(hosts.iter().all(|host| host.state.lock().mcp.is_empty()));
        rig.finish().await;
    }

    #[tokio::test]
    async fn a_contained_host_fails_closed_without_bubblewrap() {
        let rig = Rig::new().await;
        let adapter = OpenCodeServe::new(
            Arc::new(ProcfsHost),
            OpenCodeConfig {
                binary: rig.fake_opencode(),
                containment: ContainmentPolicy::new().with_bwrap_binary("/nonexistent/bwrap"),
                ..rig.config(None)
            },
        );
        let refused = adapter.prepare(&key(AGENT), &rig.spec(None)).await;
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(m)) if m.contains("bwrap")),
            "{refused:?}"
        );
        assert!(
            !rig.workspace().join(".fake-opencode.jsonl").exists(),
            "opencode ran uncontained"
        );
        rig.finish().await;
    }

    fn fake_log(rig: &Rig) -> Vec<Value> {
        std::fs::read_to_string(rig.workspace().join(".fake-opencode.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn a_contained_host_serves_sessions_and_the_agents_mcp_over_its_control_socket() {
        let rig = Rig::new().await;
        let contained = probe_containment_available(&ContainmentPolicy::new()).is_ok();
        eprintln!(
            "opencode containment mode: {}",
            if contained {
                "bwrap + ingress-exec"
            } else {
                "uncontained override"
            }
        );
        let recorder = Arc::new(Recorder::default());
        let inner = Arc::new(
            OpenCodeServe::new(
                Arc::new(ProcfsHost),
                OpenCodeConfig {
                    binary: rig.fake_opencode(),
                    containment: ContainmentPolicy::new()
                        .with_allow_uncontained_local_workers(!contained),
                    bridge_path: Some(bridge_binary()),
                    env: [(
                        "FAKE_PROBE_PATH".to_owned(),
                        rig.state().join("session.token").display().to_string(),
                    )]
                    .into(),
                    ..rig.config(Some(bridge()))
                },
            )
            .with_observer(recorder.clone()),
        );
        let adapter = WithAgentSockets::new(inner.clone(), rig.sockets.clone());
        let (k, spec) = (key(AGENT), rig.spec(Some(&rig.bearer)));

        let prepared = adapter.prepare(&k, &spec).await.unwrap();
        let uri = prepared.control_channel_uri.clone().unwrap();
        assert!(
            uri.starts_with(if contained {
                "unix:///"
            } else {
                "http://127.0.0.1:"
            }),
            "{uri}"
        );
        let binding = SessionBinding::fresh(prepared);
        let launch = adapter.spawn(&k, &spec, &binding).await.unwrap();
        adapter
            .deliver_turn(&launch, &turn("contained", "contained", CALL_DOCS))
            .await
            .unwrap();
        assert_eq!(recorder.settled("contained").await, TurnOutcome::Completed);
        assert_eq!(recorder.text_of("contained"), "done");
        assert_eq!(
            adapter.terminate(&launch).await,
            Ok(TerminateOutcome::NotRunning)
        );

        let log = fake_log(&rig);
        let started = log
            .iter()
            .find(|entry| entry["started"] == true)
            .expect("host started");
        let mut host_server = rig.registered_server();
        host_server.as_object_mut().unwrap().remove("environment");
        assert_eq!(started["config"]["mcp"]["akort"], host_server);
        assert_eq!(
            started["env_has_agent_token"], false,
            "the bearer reached the host env"
        );
        assert_eq!(started["password_in_env"], true);
        assert_eq!(
            started["probe_visible"], !contained,
            "session.token visibility"
        );
        let put = log
            .iter()
            .find(|entry| entry.get("mcp_put").is_some())
            .expect("registration");
        assert_eq!(put["config"], rig.registered_server());
        assert_eq!(put["location"], rig.workspace().display().to_string());
        let result = log
            .iter()
            .find_map(|entry| entry.get("mcp_result"))
            .expect("the host ran no MCP exchange");
        assert_working_exchange(result);

        let slot = format!("acct\u{0}{AGENT}");
        assert_eq!(inner.supervisor().remove(&slot).await, Ok(true));
        rig.finish().await;
    }

    fn uncontained(rig: &Rig, binary: PathBuf) -> OpenCodeConfig {
        OpenCodeConfig {
            binary,
            containment: ContainmentPolicy::new()
                .with_bwrap_binary("/nonexistent/bwrap")
                .with_allow_uncontained_local_workers(true),
            ..rig.config(None)
        }
    }

    fn files_under(root: &Path) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(root) else {
            return Vec::new();
        };
        entries
            .map(|entry| entry.unwrap().path())
            .flat_map(|path| match path.is_dir() {
                true => files_under(&path),
                false => vec![path],
            })
            .collect()
    }

    #[tokio::test]
    async fn an_uncontained_host_reattaches_only_for_its_own_agent_and_account() {
        let rig = Rig::new().await;
        let config = uncontained(&rig, rig.fake_opencode());
        let recorder = Arc::new(Recorder::default());
        let first = OpenCodeServe::new(Arc::new(ProcfsHost), config.clone())
            .with_observer(recorder.clone());
        let (k, spec) = (key(AGENT), rig.spec(None));
        let prepared = first.prepare(&k, &spec).await.unwrap();
        let uri = prepared.control_channel_uri.clone().unwrap();
        assert!(uri.starts_with("http://127.0.0.1:"), "{uri}");
        let binding = SessionBinding::fresh(prepared);
        let launch = first.spawn(&k, &spec, &binding).await.unwrap();
        first
            .deliver_turn(&launch, &turn("before", "before", "hello"))
            .await
            .unwrap();
        assert_eq!(recorder.settled("before").await, TurnOutcome::Completed);
        assert!(
            !rig.state()
                .join("agent-home")
                .join(AGENT)
                .join("oc")
                .exists(),
            "an uncontained host made a sandbox socket dir"
        );
        drop(first);

        let fresh = OpenCodeServe::new(Arc::new(ProcfsHost), config.clone())
            .with_observer(recorder.clone());
        let other_account = SessionKey {
            account_key: "other-acct".into(),
            ..key(AGENT)
        };
        for foreign in [key("agent-other"), other_account] {
            assert!(
                matches!(
                    fresh.reattach(&foreign, &binding).await,
                    Err(ReattachRefused::Mismatch)
                ),
                "reattached for {foreign:?}"
            );
        }
        let reattached = fresh.reattach(&k, &binding).await.unwrap();
        assert_eq!(reattached.launch, launch);
        fresh
            .deliver_turn(&reattached.launch, &turn("after", "after", "hello"))
            .await
            .unwrap();
        assert_eq!(recorder.settled("after").await, TurnOutcome::Completed);

        let slot = format!("acct\u{0}{AGENT}");
        assert_eq!(fresh.supervisor().remove(&slot).await, Ok(true));
        assert!(files_under(&rig.state().join("opencode")).is_empty());
        rig.finish().await;
    }

    #[tokio::test]
    async fn a_host_that_never_gets_ready_is_stopped_not_orphaned() {
        let rig = Rig::new().await;
        let hang = rig.root.join("hang-opencode");
        std::fs::write(
            &hang,
            "#!/bin/sh\necho $$ > \"$(pwd)/.hang.pid\"\nexec /bin/sleep 300\n",
        )
        .unwrap();
        std::fs::set_permissions(&hang, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let adapter = OpenCodeServe::new(
            Arc::new(ProcfsHost),
            OpenCodeConfig {
                startup_timeout: Duration::from_secs(1),
                ..uncontained(&rig, hang)
            },
        );
        let refused = adapter.prepare(&key(AGENT), &rig.spec(None)).await;
        assert!(
            matches!(&refused, Err(PoolError::Launch(m)) if m.contains("not ready")),
            "{refused:?}"
        );
        let pid = std::fs::read_to_string(rig.workspace().join(".hang.pid")).unwrap();
        let state = std::fs::read_to_string(format!("/proc/{}/stat", pid.trim()))
            .ok()
            .and_then(|stat| stat.rsplit_once(')')?.1.trim_start().chars().next());
        assert!(
            matches!(state, None | Some('Z')),
            "opencode serve {} outlived its failed startup in state {state:?}",
            pid.trim()
        );
        assert!(files_under(&rig.state().join("opencode")).is_empty());
        rig.finish().await;
    }

    const SANDBOX_PROBE: &str = r#"    home = os.environ["FAKE_HOME_OC"]
    log({
        "sandbox_probe": True,
        "oc_files": sorted(os.path.relpath(os.path.join(d, f), home) for d, _, fs in os.walk(home) for f in fs),
        "private_visible": os.path.exists(os.environ["FAKE_PRIVATE_DIR"]),
        "fd9_open": os.path.exists("/proc/self/fd/9"),
    })
"#;

    #[tokio::test]
    async fn a_sandboxed_host_sees_only_its_control_socket_and_never_its_password_file() {
        let rig = Rig::new().await;
        if probe_containment_available(&ContainmentPolicy::new()).is_err() {
            eprintln!("skipping: bubblewrap is unavailable");
            return rig.finish().await;
        }
        let serve_line = "    ThreadingHTTPServer((\"127.0.0.1\", port), Handler).serve_forever()";
        assert!(FAKE_OPENCODE.contains(serve_line));
        let probe = rig.root.join("probe-opencode.py");
        common::write_program(
            &probe,
            FAKE_OPENCODE.replace(serve_line, &format!("{SANDBOX_PROBE}{serve_line}")),
        );
        let private = rig.state().join("opencode");
        let homes = rig.state().join("agent-home");
        let recorder = Arc::new(Recorder::default());
        let adapter = OpenCodeServe::new(
            Arc::new(ProcfsHost),
            OpenCodeConfig {
                binary: probe,
                bridge_path: Some(bridge_binary()),
                env: [
                    (
                        "FAKE_HOME_OC".to_owned(),
                        homes.join(AGENT).join("oc").display().to_string(),
                    ),
                    ("FAKE_PRIVATE_DIR".to_owned(), private.display().to_string()),
                    (
                        "FAKE_PROBE_PATH".to_owned(),
                        rig.state().join("session.token").display().to_string(),
                    ),
                ]
                .into(),
                ..rig.config(None)
            },
        )
        .with_observer(recorder.clone());
        let (k, spec) = (key(AGENT), rig.spec(None));
        let prepared = adapter.prepare(&k, &spec).await.unwrap();
        let uri = prepared.control_channel_uri.clone().unwrap();
        let (sock, instance_id) = uri
            .strip_prefix("unix://")
            .and_then(|uri| uri.rsplit_once('#'))
            .expect("a contained host answers on a control socket");
        let launch = adapter
            .spawn(&k, &spec, &SessionBinding::fresh(prepared))
            .await
            .unwrap();
        adapter
            .deliver_turn(&launch, &turn("probe", "probe", "hello"))
            .await
            .unwrap();
        assert_eq!(recorder.settled("probe").await, TurnOutcome::Completed);

        let log = fake_log(&rig);
        let started = log.iter().find(|e| e["started"] == true).unwrap();
        assert_eq!(started["password_in_env"], true);
        assert_eq!(started["probe_visible"], false, "session.token is visible");
        let seen = log.iter().find(|e| e["sandbox_probe"] == true).unwrap();
        assert_eq!(
            seen["private_visible"], false,
            "the private state dir is visible"
        );
        assert_eq!(
            seen["fd9_open"], false,
            "the password pipe reached opencode"
        );
        let oc_files: Vec<&str> = seen["oc_files"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(oc_files.len(), 1, "{oc_files:?}");
        assert!(oc_files[0].ends_with("/control.sock"), "{oc_files:?}");

        let socket_dir = Path::new(sock).parent().unwrap().to_path_buf();
        assert!(socket_dir.starts_with(homes.join(AGENT)));
        assert_eq!(files_under(&socket_dir), vec![PathBuf::from(sock)]);
        let instance = private.join(instance_id);
        for name in ["password", "host.json", "bindings.json", "serve.log"] {
            assert!(instance.join(name).is_file(), "{name} missing");
            assert!(
                files_under(&homes).iter().all(|f| !f.ends_with(name)),
                "{name} is in a sandbox-mountable agent home"
            );
        }
        let password = std::fs::read_to_string(instance.join("password")).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(instance.join("password"))
                .unwrap()
                .permissions(),
        );
        assert_eq!(mode & 0o777, 0o600);
        let record: Value =
            serde_json::from_slice(&std::fs::read(instance.join("host.json")).unwrap()).unwrap();
        assert_eq!(record["agent_id"], AGENT);
        assert_eq!(record["account_key"], "acct");
        let launcher = record["launcher"]["pid"].as_u64().unwrap();
        let argv = std::fs::read(format!("/proc/{launcher}/cmdline")).unwrap();
        assert!(
            !String::from_utf8_lossy(&argv).contains(password.trim()),
            "the password is on the launcher's argv"
        );

        let slot = format!("acct\u{0}{AGENT}");
        assert_eq!(adapter.supervisor().remove(&slot).await, Ok(true));
        assert!(
            !instance.exists(),
            "the private instance dir outlived its host"
        );
        assert!(!socket_dir.exists(), "the socket dir outlived its host");
        rig.finish().await;
    }
}
