//! A local axum stand-in for `opencode serve` v2 hosts; hosts keep running while adapters are dropped and rebuilt, simulating an akortd restart.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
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
    ToolResultEvent, TurnAttempt, TurnObserver, TurnOutcome, TurnReconcile, TurnRequest,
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

mod handlers;
/// A real daemon, MCP gateway and per-agent `mcp.sock` behind the opencode adapter, with the real `akort-mcp-bridge`.
#[cfg(target_os = "linux")]
mod mcp;
mod reopen;
mod sessions;
use handlers::*;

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

const ANSWERS: &str = include_str!("fixtures/opencode/answers-2.6.7.json");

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
    /// The folders whose agents were listed.
    asked_rules: Vec<String>,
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
    /// A nonzero HTTP status makes prompt, interrupt and the registration of tools fail with it.
    refuse_with: AtomicU16,
    /// Replaces the 200 body of the session listing.
    list_reply: Mutex<Option<Value>>,
    /// The rules of the agent `build` in the settings the host was started with.
    rules: Mutex<Vec<Value>>,
    /// Answers as ever, but leaves the agent and the rules of every conversation as they are.
    stubborn: AtomicBool,
    /// What `/api/info` answers first, one per request.
    first_info: Mutex<VecDeque<(u16, String)>>,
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

    /// Takes over the agent and the rules that `body` names.
    fn take_rules(&self, session: &mut Value, body: &Value) {
        for field in ["agent", "permissions"] {
            if let Some(given) = body.get(field)
                && !self.stubborn.load(Ordering::SeqCst)
            {
                session[field] = given.clone();
            }
        }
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

/// Every mock host ever started, by pid; hosts outlive the adapters that started them.
#[derive(Default)]
struct World {
    hosts: Mutex<BTreeMap<u32, Host>>,
    next_pid: AtomicU32,
    /// The `first_info` of the next host.
    first_info: Mutex<VecDeque<(u16, String)>>,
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
        env: &'a BTreeMap<String, String>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .map_err(|err| PoolError::Launch(err.to_string()))?;
            let pid = 900_000 + self.0.next_pid.fetch_add(1, Ordering::SeqCst);
            let credentials =
                base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}"));
            let settings: Value = env
                .get("OPENCODE_CONFIG_CONTENT")
                .map_or(Value::Null, |text| serde_json::from_str(text).unwrap());
            let rules = settings["agents"]["build"]["permissions"].as_array();
            let host = Arc::new(MockHost {
                pid,
                authorization: format!("Basic {credentials}"),
                alive: AtomicBool::new(true),
                auto_deliver: AtomicBool::new(true),
                refuse_with: AtomicU16::new(0),
                list_reply: Mutex::new(None),
                stubborn: AtomicBool::new(false),
                rules: Mutex::new(rules.cloned().unwrap_or_default()),
                first_info: Mutex::new(std::mem::take(&mut *self.0.first_info.lock())),
                state: Mutex::default(),
                events: broadcast::channel(1024).0,
                dead: watch::channel(false).0,
                cut: watch::channel(false).0,
                changed: Notify::new(),
            });
            let app = Router::new()
                .route("/api/info", get(info))
                .route("/api/agent", get(agents))
                .route("/api/session", post(create_session).get(list_sessions))
                .route("/api/session/active", get(active))
                .route("/api/session/{id}", get(get_session).patch(patch_session))
                .route("/api/session/{id}/agent", post(set_agent))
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
    Result(String, ToolResultEvent),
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

    fn on_tool_result<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        result: ToolResultEvent,
    ) -> Io<'a, ()> {
        Box::pin(async move { self.push(agent_id, Seen::Result(attempt.turn_id.clone(), result)) })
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
