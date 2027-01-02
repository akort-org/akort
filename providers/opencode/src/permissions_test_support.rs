//! A scripted broker and an `opencode serve` stand-in driven by hand, for the permission, tool result and model tests.

use std::collections::BTreeSet;

use akort_daemon_kernel::test_support::{self as ts, TempDir};
use akort_daemon_kernel::usage::CommandSample;
use akort_providers::permission::{
    AskKey, OutstandingAsk, PermissionAsk, PermissionTicket, Recorded, Verdict,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, watch};

use super::home_tests::read_http_req;
use super::*;

pub(super) const LIMIT: Duration = Duration::from_secs(10);
const HOST_PID: u32 = 700_001;

pub(super) async fn in_time<T>(what: &str, work: impl Future<Output = T>) -> T {
    match tokio::time::timeout(LIMIT, work).await {
        Ok(done) => done,
        Err(_) => panic!("timed out: {what}"),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Seen {
    /// `record` was entered.
    Asked(String),
    Cancelled(String),
    Delivered(String),
    Text(String),
    Call(String),
    Result(ToolResultEvent),
    Settled(TurnOutcome),
}

/// What the broker and the observer were told, in one order.
#[derive(Clone)]
pub(super) struct Log(Arc<watch::Sender<Vec<Seen>>>);

impl Log {
    fn new() -> Self {
        Self(Arc::new(watch::Sender::new(Vec::new())))
    }

    fn push(&self, seen: Seen) {
        self.0.send_modify(|log| log.push(seen));
    }

    pub(super) fn all(&self) -> Vec<Seen> {
        self.0.borrow().clone()
    }

    pub(super) async fn until(&self, wanted: impl Fn(&Seen) -> bool) {
        let mut log = self.0.subscribe();
        in_time(
            "an expected call",
            log.wait_for(|log| log.iter().any(&wanted)),
        )
        .await
        .unwrap();
    }

    pub(super) fn count(&self, wanted: impl Fn(&Seen) -> bool) -> usize {
        self.0.borrow().iter().filter(|seen| wanted(seen)).count()
    }

    pub(super) fn delivered(&self) -> usize {
        self.count(|seen| matches!(seen, Seen::Delivered(_)))
    }
}

impl TurnObserver for Log {
    fn on_usage<'a>(&'a self, _: &'a str, _: UsageSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _: &'a str, _: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_text<'a>(&'a self, _: &'a str, _: &'a TurnAttempt, text: &'a str) -> Io<'a, ()> {
        self.push(Seen::Text(text.to_owned()));
        Box::pin(async {})
    }

    fn on_tool_call<'a>(
        &'a self,
        _: &'a str,
        _: &'a TurnAttempt,
        call: ToolCallEvent,
    ) -> Io<'a, ()> {
        self.push(Seen::Call(call.id));
        Box::pin(async {})
    }

    fn on_tool_result<'a>(
        &'a self,
        _: &'a str,
        _: &'a TurnAttempt,
        result: ToolResultEvent,
    ) -> Io<'a, ()> {
        self.push(Seen::Result(result));
        Box::pin(async {})
    }

    fn on_turn_settled<'a>(
        &'a self,
        _: &'a str,
        _: &'a TurnAttempt,
        outcome: TurnOutcome,
    ) -> Io<'a, ()> {
        self.push(Seen::Settled(outcome));
        Box::pin(async {})
    }
}

struct Card {
    key: AskKey,
    decision: watch::Sender<Option<Verdict>>,
    delivered: bool,
}

struct Ticket(watch::Receiver<Option<Verdict>>);

impl PermissionTicket for Ticket {
    fn verdict(mut self: Box<Self>) -> Io<'static, Verdict> {
        Box::pin(async move {
            match self.0.wait_for(Option::is_some).await {
                Ok(decision) => decision.clone().unwrap(),
                Err(_) => Verdict::Withdrawn,
            }
        })
    }
}

/// Keeps its cards as the daemon's broker does, and outlives an adapter as the daemon's store does.
pub(super) struct ScriptedBroker {
    pub(super) log: Log,
    cards: Mutex<BTreeMap<String, Card>>,
    asks: Mutex<Vec<PermissionAsk>>,
    /// While `false`, `record` does not return.
    commits: watch::Sender<bool>,
}

impl ScriptedBroker {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            log: Log::new(),
            cards: Mutex::default(),
            asks: Mutex::default(),
            commits: watch::Sender::new(true),
        })
    }

    pub(super) fn let_commit(&self, commits: bool) {
        self.commits.send_replace(commits);
    }

    /// A card an earlier daemon process committed for the turn `intent`.
    pub(super) fn add_card(&self, id: &str, intent: &str, decision: Option<Verdict>) {
        let card = Card {
            key: AskKey {
                agent_id: "a1".into(),
                session_gen: 1,
                attempt: attempt(intent),
                provider_request_ref: ask_ref(id),
            },
            decision: watch::Sender::new(decision),
            delivered: false,
        };
        self.cards.lock().insert(ask_ref(id), card);
    }

    pub(super) fn answer(&self, id: &str, verdict: Verdict) {
        let cards = self.cards.lock();
        cards[&ask_ref(id)].decision.send_replace(Some(verdict));
    }

    pub(super) fn asks(&self) -> Vec<PermissionAsk> {
        self.asks.lock().clone()
    }
}

impl PermissionBroker for ScriptedBroker {
    fn record<'a>(&'a self, ask: PermissionAsk) -> Io<'a, Recorded> {
        Box::pin(async move {
            let ask_ref = ask.key.provider_request_ref.clone();
            self.asks.lock().push(ask.clone());
            self.log.push(Seen::Asked(ask_ref.clone()));
            self.commits.subscribe().wait_for(|on| *on).await.unwrap();
            let mut cards = self.cards.lock();
            let card = cards.entry(ask_ref).or_insert_with(|| Card {
                key: ask.key,
                decision: watch::Sender::new(None),
                delivered: false,
            });
            Recorded::Waiting(Box::new(Ticket(card.decision.subscribe())))
        })
    }

    fn cancel<'a>(&'a self, key: &'a AskKey) -> Io<'a, ()> {
        Box::pin(async move {
            if let Some(card) = self.cards.lock().get(&key.provider_request_ref) {
                card.decision.send_if_modified(|decision| {
                    let open = decision.is_none();
                    if open {
                        *decision = Some(Verdict::Withdrawn);
                    }
                    open
                });
            }
            self.log
                .push(Seen::Cancelled(key.provider_request_ref.clone()));
        })
    }

    fn delivered<'a>(&'a self, key: &'a AskKey) -> Io<'a, ()> {
        Box::pin(async move {
            if let Some(card) = self.cards.lock().get_mut(&key.provider_request_ref) {
                card.delivered = true;
            }
            self.log
                .push(Seen::Delivered(key.provider_request_ref.clone()));
        })
    }

    fn outstanding<'a>(
        &'a self,
        agent_id: &'a str,
        session_gen: i64,
    ) -> Io<'a, Vec<OutstandingAsk>> {
        Box::pin(async move {
            let cards = self.cards.lock();
            cards
                .values()
                .filter(|card| card.key.agent_id == agent_id)
                .filter(|card| card.key.session_gen == session_gen && !card.delivered)
                .map(|card| OutstandingAsk {
                    key: card.key.clone(),
                    stream_seq: None,
                    decision: card.decision.borrow().clone(),
                })
                .collect()
        })
    }
}

pub(super) struct HostState {
    session: Value,
    /// Child sessions on this host, keyed by session id.
    pub(super) child_sessions: BTreeMap<String, Value>,
    /// The body of each session creation and of each model change.
    pub(super) created: Vec<Value>,
    pub(super) models: Vec<Value>,
    /// The permission requests the host holds open.
    pub(super) open: Vec<Value>,
    pub(super) lists: usize,
    /// Every reply it received, by request, whatever it answered.
    pub(super) replies: Vec<(String, Value)>,
    /// Every reply with the session id from its URL path.
    pub(super) reply_sessions: Vec<(String, String, Value)>,
    pub(super) interrupts: usize,
    /// The statuses of the next replies; an accepted one is the default.
    pub(super) reply_script: VecDeque<u16>,
    pub(super) list_status: u16,
    /// Overrides `list_status` for `GET /api/permission/request` when set.
    pub(super) host_list_status: Option<u16>,
    /// Overrides `list_status` for `GET /api/session/{child}/permission` when set.
    pub(super) child_list_status: Option<u16>,
    /// Scripted statuses for `GET /api/session/{id}` lookups.
    pub(super) session_get_script: VecDeque<u16>,
    /// Session ids requested via `GET /api/session/{id}`.
    pub(super) session_gets: Vec<String>,
    /// While set, `GET /api/session/{id}` blocks until cleared.
    pub(super) hold_session_get: bool,
    /// While set, a reply is received but not answered.
    pub(super) hold_replies: bool,
    /// Whether a prompt starts at once; otherwise it stays in the inbox.
    pub(super) deliver: bool,
    delivered: BTreeSet<String>,
    queued: BTreeSet<String>,
}

/// The server's side. It outlives the adapters, as a host outlives akortd.
pub(super) struct FakeHost {
    pub(super) state: watch::Sender<HostState>,
    events: broadcast::Sender<String>,
    cuts: broadcast::Sender<()>,
}

impl FakeHost {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: watch::Sender::new(HostState {
                session: Value::Null,
                child_sessions: BTreeMap::new(),
                created: Vec::new(),
                models: Vec::new(),
                open: Vec::new(),
                lists: 0,
                replies: Vec::new(),
                reply_sessions: Vec::new(),
                interrupts: 0,
                reply_script: VecDeque::new(),
                list_status: 200,
                host_list_status: None,
                child_list_status: None,
                session_get_script: VecDeque::new(),
                session_gets: Vec::new(),
                hold_session_get: false,
                hold_replies: false,
                deliver: true,
                delivered: BTreeSet::new(),
                queued: BTreeSet::new(),
            }),
            events: broadcast::channel(256).0,
            cuts: broadcast::channel(4).0,
        })
    }

    pub(super) fn set(&self, change: impl FnOnce(&mut HostState)) {
        self.state.send_modify(change);
    }

    pub(super) async fn until(&self, what: &str, wanted: impl FnMut(&HostState) -> bool) {
        let mut state = self.state.subscribe();
        in_time(what, state.wait_for(wanted)).await.unwrap();
    }

    pub(super) fn replies(&self) -> Vec<(String, Value)> {
        self.state.borrow().replies.clone()
    }

    /// Ends every event stream; the host itself goes on.
    pub(super) fn cut_streams(&self) {
        let _ = self.cuts.send(());
    }

    pub(super) fn emit_for(&self, session_id: &str, kind: &str, mut data: Value) {
        data["sessionID"] = json!(session_id);
        let _ = self
            .events
            .send(json!({ "type": kind, "data": data }).to_string());
    }

    pub(super) fn emit(&self, kind: &str, mut data: Value) {
        data["sessionID"] = self.state.borrow().session["id"].clone();
        let _ = self
            .events
            .send(json!({ "type": kind, "data": data }).to_string());
    }

    pub(super) fn root_session_id(&self) -> String {
        self.state.borrow().session["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    pub(super) fn add_child_session(&self, child_id: &str, parent_id: Option<&str>) {
        let mut child = json!({ "id": child_id });
        if let Some(parent_id) = parent_id {
            child["parentID"] = json!(parent_id);
        }
        self.set(|state| {
            state.child_sessions.insert(child_id.to_owned(), child);
        });
    }

    /// The host holds `ask` open for the session, without an event.
    pub(super) fn holds_for(&self, session_id: &str, ask: &Value) {
        let mut stored = ask.clone();
        stored["sessionID"] = json!(session_id);
        self.set(|state| state.open.push(stored));
    }

    pub(super) fn asks_for(&self, session_id: &str, ask: &Value) {
        self.holds_for(session_id, ask);
        self.emit_for(session_id, "permission.asked", ask.clone());
    }

    pub(super) fn closes_for(&self, session_id: &str, id: &str, reply: &str) {
        self.set(|state| state.open.retain(|ask| ask["id"] != id));
        self.emit_for(
            session_id,
            "permission.replied",
            json!({ "requestID": id, "reply": reply }),
        );
    }

    pub(super) fn asks(&self, ask: &Value) {
        self.asks_for(&self.root_session_id(), ask);
    }

    /// The host closes a request, as it does with the others of a message when one is rejected.
    pub(super) fn closes(&self, id: &str, reply: &str) {
        self.set(|state| state.open.retain(|ask| ask["id"] != id));
        self.emit(
            "permission.replied",
            json!({ "requestID": id, "reply": reply }),
        );
    }

    async fn reply(&self, session_id: &str, id: &str, body: Value) -> (u16, Value) {
        self.set(|state| {
            state.replies.push((id.to_owned(), body.clone()));
            state
                .reply_sessions
                .push((session_id.to_owned(), id.to_owned(), body.clone()));
        });
        self.until("the held reply", |state| !state.hold_replies)
            .await;
        let mut status = 204;
        self.set(|state| {
            if let Some(scripted) = state.reply_script.pop_front() {
                status = scripted;
            } else if !state.open.iter().any(|ask| ask["id"] == id) {
                status = 404;
            }
        });
        if status == 204 {
            self.closes_for(session_id, id, body["decision"].as_str().unwrap());
        }
        (status, json!({}))
    }

    async fn answer(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let (route, query) = path.split_once('?').unwrap_or((path, ""));
        let parts: Vec<&str> = route.trim_start_matches('/').split('/').collect();
        match (method, &parts[1..]) {
            ("GET", ["info"]) => (200, json!({ "version": "2.6.7", "pid": HOST_PID })),
            ("GET", ["agent"]) => {
                let build = json!({ "id": "build", "permissions": opencode_rules(None) });
                (200, json!({ "data": [build] }))
            }
            ("POST", ["session"]) => {
                self.set(|state| {
                    state.created.push(body.clone());
                    state.session = body.clone();
                });
                (200, json!({ "data": body }))
            }
            ("GET", ["session"]) => {
                let session = self.state.borrow().session.clone();
                (200, json!({ "data": [session] }))
            }
            ("GET", ["session", "active"]) => {
                let state = self.state.borrow();
                let id = state.session["id"].as_str().unwrap();
                match state.delivered.is_empty() {
                    true => (200, json!({ "data": {} })),
                    false => (200, json!({ "data": { (id): {} } })),
                }
            }
            ("GET", ["session", sid]) => {
                self.set(|state| state.session_gets.push((*sid).to_owned()));
                self.until("the held session get", |state| !state.hold_session_get)
                    .await;
                let mut scripted = None;
                self.set(|state| scripted = state.session_get_script.pop_front());
                if let Some(status) = scripted {
                    return (status, json!({}));
                }
                let state = self.state.borrow();
                if let Some(child) = state.child_sessions.get(*sid) {
                    (200, json!({ "data": child }))
                } else if state.session["id"].as_str() == Some(*sid) {
                    (200, json!({ "data": state.session }))
                } else {
                    (404, json!({}))
                }
            }
            ("PATCH", ["session", _]) => {
                self.set(|state| state.session["metadata"] = body["metadata"].clone());
                (204, Value::Null)
            }
            ("POST", ["session", _, "agent"]) => {
                self.set(|state| state.session["agent"] = body["agent"].clone());
                (204, Value::Null)
            }
            ("POST", ["session", _, "model"]) => {
                self.set(|state| {
                    state.models.push(body["model"].clone());
                    state.session["model"] = body["model"].clone();
                });
                (204, Value::Null)
            }
            ("POST", ["session", _, "prompt"]) => {
                let id = body["id"].as_str().unwrap().to_owned();
                let mut deliver = false;
                self.set(|state| {
                    deliver = state.deliver;
                    match deliver {
                        true => state.delivered.insert(id.clone()),
                        false => state.queued.insert(id.clone()),
                    };
                });
                if deliver {
                    self.emit("session.inbox.delivered", json!({ "inboxID": id }));
                }
                (200, json!({ "data": { "id": id } }))
            }
            ("POST", ["session", _, "interrupt"]) => {
                self.set(|state| state.interrupts += 1);
                (204, Value::Null)
            }
            ("GET", ["session", _, "inbox"]) => {
                let state = self.state.borrow();
                let queued: Vec<_> = state.queued.iter().map(|id| json!({ "id": id })).collect();
                (200, json!({ "data": queued }))
            }
            ("GET", ["session", _, "message"]) => {
                assert_eq!(query, "type=idle");
                (200, json!({ "data": [], "cursor": { "next": null } }))
            }
            ("GET", ["session", _, "message", id]) => {
                match self.state.borrow().delivered.contains(*id) {
                    true => (
                        200,
                        json!({ "data": { "id": id, "time": { "created": 1 } } }),
                    ),
                    false => (404, json!({})),
                }
            }
            ("GET", ["session", sid, "permission"]) => {
                self.set(|state| state.lists += 1);
                let state = self.state.borrow();
                let root_id = state.session["id"].as_str();
                let status = if root_id != Some(*sid) {
                    state.child_list_status.unwrap_or(state.list_status)
                } else {
                    state.list_status
                };
                let open: Vec<Value> = state
                    .open
                    .iter()
                    .filter(|ask| ask["sessionID"] == *sid)
                    .cloned()
                    .collect();
                (status, json!({ "data": open }))
            }
            ("GET", ["permission", "request"]) => {
                let state = self.state.borrow();
                let status = state.host_list_status.unwrap_or(state.list_status);
                (status, json!({ "data": state.open }))
            }
            ("POST", ["session", sid, "permission", id, "reply"]) => {
                self.reply(sid, id, body).await
            }
            _ => panic!("the fake host has no {method} {path}"),
        }
    }

    async fn serve(self: Arc<Self>, mut socket: TcpStream) {
        let Some((line, body)) = read_http_req(&mut socket).await else {
            return;
        };
        let mut words = line.split_whitespace();
        let (method, path) = (words.next().unwrap(), words.next().unwrap());
        if path == "/api/event" {
            return self.stream(socket).await;
        }
        let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let (status, answer) = self.answer(method, path, body).await;
        let answer = match status {
            204 => String::new(),
            _ => answer.to_string(),
        };
        let head = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            answer.len()
        );
        // A 204 may not carry a length.
        let head = match status {
            204 => "HTTP/1.1 204 X\r\nConnection: close\r\n\r\n".to_owned(),
            _ => head,
        };
        let _ = socket.write_all((head + &answer).as_bytes()).await;
    }

    async fn stream(&self, mut socket: TcpStream) {
        // Subscribed before the answer, so nothing emitted after the adapter is connected is missed.
        let (mut events, mut cuts) = (self.events.subscribe(), self.cuts.subscribe());
        let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
        socket.write_all(head).await.unwrap();
        let mut sink = [0_u8; 64];
        loop {
            tokio::select! {
                _ = cuts.recv() => return,
                read = socket.read(&mut sink) => if read.unwrap_or(0) == 0 { return },
                event = events.recv() => {
                    let line = format!("data: {}\n\n", event.unwrap());
                    if socket.write_all(line.as_bytes()).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

struct FakeBackend(Arc<FakeHost>);

impl ServeBackend for FakeBackend {
    fn start<'a>(
        &'a self,
        _: &'a Path,
        port: u16,
        _: &'a str,
        _: &'a BTreeMap<String, String>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .map_err(|err| PoolError::Launch(err.to_string()))?;
            let host = self.0.clone();
            tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    tokio::spawn(host.clone().serve(socket));
                }
            });
            Ok(())
        })
    }

    fn identify(&self, pid: u32) -> Option<HostPid> {
        Some(HostPid {
            pid,
            start_identity: "fake:1".into(),
        })
    }

    fn is_alive(&self, _: &HostPid) -> bool {
        true
    }

    fn liveness(&self, _: &HostPid) -> Liveness {
        Liveness::Alive
    }

    fn stop<'a>(&'a self, _: &'a HostPid) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async { Ok(()) })
    }
}

/// One session of one agent on a [`FakeHost`].
pub(super) struct Rig {
    pub(super) adapter: OpenCodeServe,
    pub(super) host: Arc<FakeHost>,
    pub(super) log: Log,
    pub(super) launch: SessionLaunch,
    pub(super) binding: SessionBinding,
    broker: Option<Arc<ScriptedBroker>>,
    root: TempDir,
}

impl Rig {
    pub(super) fn key() -> SessionKey {
        ts::key("a1", "opencode", "acct")
    }

    fn connect(
        root: &Path,
        host: &Arc<FakeHost>,
        log: &Log,
        broker: Option<Arc<ScriptedBroker>>,
    ) -> OpenCodeServe {
        let config = OpenCodeConfig {
            state_dir: root.join("state"),
            request_timeout: Duration::from_secs(5),
            startup_timeout: Duration::from_secs(5),
            ..OpenCodeConfig::default()
        };
        let adapter = OpenCodeServe::with_backend(config, Arc::new(FakeBackend(host.clone())))
            .with_observer(Arc::new(log.clone()));
        match broker {
            Some(broker) => adapter.with_permissions(broker),
            None => adapter,
        }
    }

    pub(super) fn spec(&self) -> LaunchSpec {
        LaunchSpec {
            cwd: self.root.0.join("ws"),
            ..LaunchSpec::default()
        }
    }

    pub(super) async fn new(broker: Option<Arc<ScriptedBroker>>) -> Self {
        Self::with_spec(broker, |_| {}).await
    }

    pub(super) async fn with_spec(
        broker: Option<Arc<ScriptedBroker>>,
        shape: impl FnOnce(&mut LaunchSpec),
    ) -> Self {
        let root = TempDir::new("opencode-permission");
        std::fs::create_dir_all(root.0.join("ws")).unwrap();
        let host = FakeHost::new();
        let log = broker
            .as_ref()
            .map_or_else(Log::new, |broker| broker.log.clone());
        let adapter = Self::connect(&root.0, &host, &log, broker.clone());
        let mut spec = LaunchSpec {
            cwd: root.0.join("ws"),
            ..LaunchSpec::default()
        };
        shape(&mut spec);
        let key = Self::key();
        let (binding, launch) = in_time("the launch", async {
            let prepared = adapter.prepare(&key, &spec).await.unwrap();
            let binding = SessionBinding {
                session_gen: 1,
                ..SessionBinding::fresh(prepared)
            };
            let launch = adapter.spawn(&key, &spec, &binding).await.unwrap();
            (binding, launch)
        })
        .await;
        Self {
            adapter,
            host,
            log,
            launch,
            binding,
            broker,
            root,
        }
    }

    /// With the turn `intent` running.
    pub(super) async fn running(broker: Option<Arc<ScriptedBroker>>, intent: &str) -> Self {
        let rig = Self::new(broker).await;
        rig.deliver(intent).await;
        rig
    }

    pub(super) async fn deliver(&self, intent: &str) {
        let turn = TurnRequest {
            attempt: attempt(intent),
            thread_id: "thread".into(),
            text: "go".into(),
            replay: None,
        };
        let delivered = self.adapter.deliver_turn(&self.launch, &turn);
        in_time("the delivery", delivered).await.unwrap();
    }

    /// The daemon ends without a word; the host goes on.
    pub(super) fn stop_daemon(&mut self) {
        let next = Self::connect(&self.root.0, &self.host, &self.log, self.broker.clone());
        drop(std::mem::replace(&mut self.adapter, next));
    }

    pub(super) async fn reattach(&self) -> Result<(), ReattachRefused> {
        let key = Self::key();
        let reattached = self.adapter.reattach(&key, &self.binding);
        in_time("the reattach", reattached).await.map(drop)
    }

    pub(super) async fn adopt(&self, intent: &str) {
        let message_id = message_id_for(&self.launch.external_session_id, intent);
        let turn = attempt(intent);
        let adopted = self
            .adapter
            .resume_tracking(&self.launch, &turn, Some(&message_id));
        in_time("the adoption", adopted).await.unwrap();
    }

    /// Waits until the adapter handled every event sent so far.
    pub(super) async fn heard(&self, words: &str) {
        self.host
            .emit("session.text.delta", json!({ "delta": words }));
        self.log
            .until(|seen| *seen == Seen::Text(words.to_owned()))
            .await;
    }

    pub(super) async fn no_open_asks(&self) {
        let slot = self.adapter.slot(&self.launch.external_session_id).unwrap();
        in_time("the end of every ask", async {
            while slot.permissions.open_asks() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }
}

pub(super) fn attempt(intent: &str) -> TurnAttempt {
    TurnAttempt {
        intent_key: intent.into(),
        turn_id: format!("turn-{intent}"),
        turn_generation: 1,
    }
}

pub(super) fn ask_ref(id: &str) -> String {
    json!(id).to_string()
}

/// A request as OpenCode 2.6.7 sends it, in the event and in the list; the fake host adds its `sessionID`.
pub(super) fn ask(id: &str, action: &str, resources: &[&str]) -> Value {
    json!({
        "id": id,
        "action": action,
        "resources": resources,
        "source": { "type": "tool", "messageID": "msg_1", "id": "call_1" },
    })
}

pub(super) fn deny(reason: &str) -> Verdict {
    Verdict::Deny {
        reason: reason.into(),
    }
}

pub(super) fn once() -> Value {
    json!({ "decision": "once" })
}
