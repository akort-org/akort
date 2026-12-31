//! One session with a running turn, whose agent is the test, and a permission broker that follows a script.

use akort_daemon_kernel::usage::CommandSample;
use akort_providers::permission::{
    AskKey, OutstandingAsk, PermissionAsk, PermissionTicket, Recorded, Verdict,
};
use akort_providers::pool::ToolResultEvent;
use tokio::io::Lines;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use super::*;
use crate::runtime::{CancelStep, request_cancel};
use crate::test_support::key;

const LIMIT: Duration = Duration::from_secs(10);

pub(crate) async fn within<T>(what: &str, wait: impl Future<Output = T>) -> T {
    let ended = tokio::time::timeout(LIMIT, wait).await;
    ended.unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// What the broker was told, by the request id as JSON text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Told {
    Recorded(String),
    Cancelled(String),
    Delivered(String),
}

#[derive(Clone)]
pub(crate) enum Script {
    Decide(Verdict),
    Card,
}

pub(crate) struct ScriptedBroker {
    pub(crate) script: Mutex<Script>,
    pub(crate) asks: Mutex<Vec<PermissionAsk>>,
    pub(crate) outstanding: Mutex<Vec<OutstandingAsk>>,
    /// Holds the next `record` back until its sender is used.
    pub(crate) gate: Mutex<Option<oneshot::Receiver<()>>>,
    cards: Mutex<HashMap<String, oneshot::Sender<Verdict>>>,
    told: UnboundedSender<Told>,
}

struct Ticket(oneshot::Receiver<Verdict>);

impl PermissionTicket for Ticket {
    fn verdict(self: Box<Self>) -> Io<'static, Verdict> {
        Box::pin(async move { self.0.await.unwrap_or(Verdict::Withdrawn) })
    }
}

impl ScriptedBroker {
    pub(crate) fn new(script: Script) -> (Arc<Self>, UnboundedReceiver<Told>) {
        let (told, seen) = mpsc::unbounded_channel();
        let broker = Self {
            script: Mutex::new(script),
            asks: Mutex::default(),
            outstanding: Mutex::default(),
            gate: Mutex::default(),
            cards: Mutex::default(),
            told,
        };
        (Arc::new(broker), seen)
    }

    /// The owner answers; `false` when no card is open for this ask.
    pub(crate) fn owner_says(&self, ask_ref: &str, verdict: Verdict) -> bool {
        let card = self.cards.lock().remove(ask_ref);
        card.is_some_and(|card| card.send(verdict).is_ok())
    }

    pub(crate) fn open_cards(&self) -> usize {
        self.cards.lock().len()
    }

    fn tell(&self, told: Told) {
        let _ = self.told.send(told);
    }
}

impl PermissionBroker for ScriptedBroker {
    fn record<'a>(&'a self, ask: PermissionAsk) -> Io<'a, Recorded> {
        Box::pin(async move {
            let ask_ref = ask.key.provider_request_ref.clone();
            self.asks.lock().push(ask);
            self.tell(Told::Recorded(ask_ref.clone()));
            let gate = self.gate.lock().take();
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            match self.script.lock().clone() {
                Script::Decide(verdict) => Recorded::Decided(verdict),
                Script::Card => {
                    let (card, owner) = oneshot::channel();
                    self.cards.lock().insert(ask_ref, card);
                    Recorded::Waiting(Box::new(Ticket(owner)))
                }
            }
        })
    }

    fn cancel<'a>(&'a self, key: &'a AskKey) -> Io<'a, ()> {
        Box::pin(async move {
            self.owner_says(&key.provider_request_ref, Verdict::Withdrawn);
            self.tell(Told::Cancelled(key.provider_request_ref.clone()));
        })
    }

    fn delivered<'a>(&'a self, key: &'a AskKey) -> Io<'a, ()> {
        Box::pin(async move { self.tell(Told::Delivered(key.provider_request_ref.clone())) })
    }

    fn outstanding<'a>(
        &'a self,
        agent_id: &'a str,
        session_gen: i64,
    ) -> Io<'a, Vec<OutstandingAsk>> {
        Box::pin(async move {
            let cards = self.outstanding.lock();
            cards
                .iter()
                .filter(|card| card.key.agent_id == agent_id && card.key.session_gen == session_gen)
                .cloned()
                .collect()
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Seen {
    Call(String, String),
    Result(ToolResultEvent),
    Settled(TurnOutcome),
}

pub(crate) struct Recorder(pub(crate) UnboundedSender<Seen>);

impl Recorder {
    fn push(&self, seen: Seen) -> Io<'_, ()> {
        let _ = self.0.send(seen);
        Box::pin(async {})
    }
}

impl TurnObserver for Recorder {
    fn on_usage<'a>(&'a self, _: &'a str, _: UsageSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _: &'a str, _: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_tool_call<'a>(
        &'a self,
        _: &'a str,
        _: &'a TurnAttempt,
        call: ToolCallEvent,
    ) -> Io<'a, ()> {
        self.push(Seen::Call(call.id, call.name))
    }

    fn on_tool_result<'a>(
        &'a self,
        _: &'a str,
        _: &'a TurnAttempt,
        result: ToolResultEvent,
    ) -> Io<'a, ()> {
        self.push(Seen::Result(result))
    }

    fn on_turn_settled<'a>(
        &'a self,
        _: &'a str,
        _: &'a TurnAttempt,
        outcome: TurnOutcome,
    ) -> Io<'a, ()> {
        self.push(Seen::Settled(outcome))
    }
}

pub(crate) fn attempt(intent_key: &str) -> TurnAttempt {
    TurnAttempt {
        intent_key: intent_key.into(),
        turn_id: format!("turn-of-{intent_key}"),
        turn_generation: 1,
    }
}

pub(crate) struct Rig {
    pub(crate) conn: Arc<Conn>,
    pub(crate) session: Arc<AcpSession>,
    pub(crate) seen: UnboundedReceiver<Seen>,
    agent: Lines<BufReader<fifo::Receiver>>,
    pump: JoinHandle<()>,
    dir: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.pump.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Rig {
    /// Session `s` of agent `a`, with no turn yet.
    pub(crate) fn idle(permissions: Option<Arc<dyn PermissionBroker>>) -> Self {
        let dir = std::env::temp_dir().join(format!("akort-acp-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        fifo::create(&dir.join(STDIN_FIFO)).unwrap();
        let agent = fifo::open_receiver(&dir.join(STDIN_FIFO)).unwrap();
        let writer = fifo::open_sender(&dir.join(STDIN_FIFO)).unwrap();
        let (told, seen) = mpsc::unbounded_channel();
        let wiring = Wiring {
            observer: Some(Arc::new(Recorder(told))),
            permissions,
        };
        let conn = Arc::new(Conn::new(&dir, writer, wiring));
        let (session, queue) = AcpSession::new("a", "s", 7, key("a").sample_session(7));
        conn.sessions.lock().insert("s".into(), session.clone());
        let pump = tokio::spawn(pump(conn.clone(), session.clone(), queue));
        Self {
            conn,
            session,
            seen,
            agent: BufReader::new(agent).lines(),
            pump,
            dir,
        }
    }

    /// The same, with the turn `one` running under the prompt id `prompt-one`.
    pub(crate) async fn running(permissions: Option<Arc<dyn PermissionBroker>>) -> Self {
        let mut rig = Self::idle(permissions);
        rig.start("one").await;
        rig
    }

    pub(crate) async fn start(&mut self, intent_key: &str) {
        self.session.book.lock().queue.push_back(Queued {
            attempt: attempt(intent_key),
            cancel_requested: false,
        });
        let prompt = Prompt {
            attempt: attempt(intent_key),
            id: format!("prompt-{intent_key}"),
            blocks: Vec::new(),
        };
        assert!(self.session.prompts.send(prompt).is_ok());
        assert_eq!(self.agent_reads().await["method"], "session/prompt");
    }

    pub(crate) async fn agent_says(&self, message: Value) {
        within("the reader", handle_message(&self.conn, message)).await;
    }

    pub(crate) async fn agent_ends(&self, intent_key: &str, stop_reason: &str) {
        let id = format!("prompt-{intent_key}");
        self.agent_says(json!({ "id": id, "result": { "stopReason": stop_reason } }))
            .await;
    }

    /// The next message on the agent's stdin.
    pub(crate) async fn agent_reads(&mut self) -> Value {
        let line = within("the agent's stdin", self.agent.next_line()).await;
        serde_json::from_str(&line.unwrap().unwrap()).unwrap()
    }

    /// Fails if anything was written that the agent has not read.
    pub(crate) async fn agent_has_read_all(&mut self) {
        let marker = json!({ "marker": uuid::Uuid::now_v7().to_string() });
        self.conn.send(&marker).await.unwrap();
        assert_eq!(self.agent_reads().await, marker);
    }

    pub(crate) async fn next_seen(&mut self) -> Seen {
        within("the observer", self.seen.recv()).await.unwrap()
    }

    pub(crate) async fn cancel(&self) -> CancelStep {
        let deadline = Instant::now() + LIMIT;
        request_cancel(&self.conn, &self.session, &attempt("one"), deadline)
            .await
            .unwrap()
    }
}
