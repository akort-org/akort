//! A scripted broker and a shim driven by hand, for the permission and reattach tests.

use akort_daemon_kernel::test_support::{self as ts, TempDir};
use akort_daemon_kernel::usage::CommandSample;
use akort_providers::permission::{
    AskKey, OutstandingAsk, PermissionAsk, PermissionTicket, Recorded, Verdict,
};
use akort_shim::proto::{read_client_frame, write_shim_frame};
use akort_shim::{ClientFrame, ShimFrame, StdinFailure, StreamKind};
use tokio::net::UnixStream;

use super::permissions::REPLY_TAG_PREFIX;
use super::*;

pub(super) const LIMIT: Duration = Duration::from_secs(10);
/// The intent key, and so the stdin tag, of the turn every rig runs.
pub(super) const TURN: &str = "turn";
const TOKEN: &str = "bind:permission";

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

    pub(super) fn delivered(&self) -> usize {
        let log = self.0.borrow();
        log.iter()
            .filter(|seen| matches!(seen, Seen::Delivered(_)))
            .count()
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
    stream_seq: Option<u64>,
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

    /// A card an earlier daemon process committed.
    pub(super) fn with_card(
        self: Arc<Self>,
        ask: &Value,
        seq: u64,
        decision: Option<Verdict>,
    ) -> Arc<Self> {
        let card = Card {
            key: AskKey {
                agent_id: "a1".into(),
                session_gen: 1,
                attempt: attempt(),
                provider_request_ref: ask_ref(ask),
            },
            stream_seq: Some(seq),
            decision: watch::Sender::new(decision),
            delivered: false,
        };
        self.cards.lock().insert(ask_ref(ask), card);
        self
    }

    pub(super) fn answer(&self, ask: &Value, verdict: Verdict) {
        let cards = self.cards.lock();
        cards[&ask_ref(ask)].decision.send_replace(Some(verdict));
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
                stream_seq: ask.stream_seq,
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
        assert_eq!((agent_id, session_gen), ("a1", 1));
        Box::pin(async move {
            let cards = self.cards.lock();
            cards
                .values()
                .filter(|card| !card.delivered)
                .map(|card| OutstandingAsk {
                    key: card.key.clone(),
                    stream_seq: card.stream_seq,
                    decision: card.decision.borrow().clone(),
                })
                .collect()
        })
    }
}

/// The `Welcome` fields that differ between tests.
#[derive(Default)]
pub(super) struct Told {
    pub(super) acked_seq: u64,
    pub(super) written: Vec<String>,
    pub(super) queued: Vec<String>,
    pub(super) failed: Vec<StdinFailure>,
}

impl Told {
    /// The shim wrote the turn and acknowledged claude's output up to `acked_seq`.
    pub(super) fn running(acked_seq: u64) -> Self {
        Self {
            acked_seq,
            written: vec![TURN.into()],
            ..Self::default()
        }
    }
}

/// The shim's end of the socket.
pub(super) struct Shim {
    stream: UnixStream,
    /// The highest output position the adapter acknowledged.
    pub(super) acked: u64,
}

impl Shim {
    pub(super) async fn send(&mut self, frame: ShimFrame) {
        write_shim_frame(&mut self.stream, &frame).await.unwrap();
    }

    pub(super) async fn says(&mut self, seq: u64, event: &Value) {
        self.send(ShimFrame::Out {
            seq,
            stream: StreamKind::Stdout,
            more: false,
            bytes: format!("{event}\n").into_bytes(),
        })
        .await;
    }

    pub(super) async fn wrote(&mut self, tag: &str) {
        self.send(ShimFrame::StdinAck {
            tag: tag.into(),
            duplicate: false,
        })
        .await;
    }

    pub(super) async fn failed(&mut self, tag: &str, reason: &str) {
        self.send(failure(tag, reason).into()).await;
    }

    /// The next frame that is not an `Ack`; acks are noted in `acked`.
    pub(super) async fn next(&mut self) -> ClientFrame {
        loop {
            let read = read_client_frame(&mut self.stream);
            match in_time("a client frame", read).await.unwrap() {
                Some(ClientFrame::Ack { seq }) => self.acked = self.acked.max(seq),
                Some(frame) => return frame,
                None => panic!("the adapter hung up"),
            }
        }
    }

    pub(super) async fn next_stdin(&mut self) -> (String, Value) {
        match self.next().await {
            ClientFrame::Stdin { tag, bytes } => (tag, serde_json::from_slice(&bytes).unwrap()),
            other => panic!("expected stdin, got {other:?}"),
        }
    }

    pub(super) async fn acknowledged(&mut self, seq: u64) {
        while self.acked < seq {
            let read = read_client_frame(&mut self.stream);
            match in_time("an ack", read).await.unwrap() {
                Some(ClientFrame::Ack { seq }) => self.acked = self.acked.max(seq),
                other => panic!("expected an ack, got {other:?}"),
            }
        }
    }
}

/// An adapter reattached to a shim that runs under the test's control.
pub(super) struct Rig {
    pub(super) cli: ClaudeCli,
    pub(super) launch: SessionLaunch,
    pub(super) shim: Shim,
    pub(super) log: Log,
    _dir: TempDir,
}

impl Rig {
    pub(super) async fn attach(broker: Option<Arc<ScriptedBroker>>, told: Told) -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        // Short enough for a socket path.
        let dir = TempDir(PathBuf::from(format!("/tmp/akpm-{}", &id[id.len() - 8..])));
        std::fs::create_dir_all(dir.0.join(akort_shim::SHIMS_DIR)).unwrap();
        let shim_id = akort_shim::ShimId::new();
        let socket = akort_shim::socket_path(&dir.0, &shim_id).unwrap();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let serve = async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_client_frame(&mut stream).await.unwrap();
            let welcome = ShimFrame::Welcome {
                version: akort_shim::PROTOCOL_VERSION,
                mode: akort_shim::StdioMode::Pipe,
                shim_pid: std::process::id(),
                child_pid: Some(99999),
                bind_token: TOKEN.into(),
                label: "sess".into(),
                acked_seq: told.acked_seq,
                next_seq: told.acked_seq + 1,
                stdin_tags: told.written,
                stdin_queued: told.queued,
                stdin_failed: told.failed,
                exited: None,
            };
            write_shim_frame(&mut stream, &welcome).await.unwrap();
            Shim { stream, acked: 0 }
        };
        let log = broker
            .as_ref()
            .map_or_else(Log::new, |broker| broker.log.clone());
        let config = ClaudeConfig {
            binary: "/x/claude".into(),
            shim_binary: Some("/x/akort-shim".into()),
            state_dir: Some(dir.0.clone()),
            ..ClaudeConfig::default()
        };
        let mut cli =
            ClaudeCli::new(Arc::new(ProcfsHost), config).with_observer(Arc::new(log.clone()));
        if let Some(broker) = broker {
            cli = cli.with_permissions(broker);
        }
        let binding = SessionBinding {
            resume_attempt_id: "resume".into(),
            session_gen: 1,
            session_bind_token: TOKEN.into(),
            control_channel_uri: Some(akort_shim::shim_uri(&shim_id)),
        };
        let key = ts::key("a1", "claude", "acct");
        let (shim, attached) = in_time("the reattach", async {
            tokio::join!(serve, cli.reattach(&key, &binding))
        })
        .await;
        let Ok(attached) = attached else {
            panic!("the session did not reattach");
        };
        Self {
            launch: attached.launch,
            cli,
            shim,
            log,
            _dir: dir,
        }
    }

    /// Reattached as boot does it, with [`TURN`] tracked again.
    pub(super) async fn resumed(broker: Option<Arc<ScriptedBroker>>, told: Told) -> Self {
        let rig = Self::attach(broker, told).await;
        let turn = attempt();
        in_time(
            "the resume",
            rig.cli.resume_tracking(&rig.launch, &turn, None),
        )
        .await
        .unwrap();
        rig
    }

    pub(super) fn session(&self) -> Arc<Session> {
        self.cli.session(&self.launch).unwrap()
    }

    /// Every ask is over and none of them wrote anything: the next input is an interrupt sent now.
    pub(super) async fn assert_nothing_was_sent(&mut self) {
        let session = self.session();
        in_time("the end of every ask", async {
            while session.permissions.open_asks() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        self.assert_no_input_yet().await;
    }

    pub(super) async fn assert_no_input_yet(&mut self) {
        let session = self.session();
        let shim = &mut self.shim;
        let next = async {
            let (tag, frame) = shim.next_stdin().await;
            assert!(tag.starts_with(SHIM_INTERRUPT_TAG_PREFIX), "{tag}: {frame}");
            shim.wrote(&tag).await;
        };
        let (interrupted, ()) = in_time("an interrupt", async {
            tokio::join!(send_interrupt(&session), next)
        })
        .await;
        interrupted.unwrap();
    }
}

pub(super) fn attempt() -> TurnAttempt {
    TurnAttempt {
        intent_key: TURN.into(),
        turn_id: "turn-1".into(),
        turn_generation: 1,
    }
}

pub(super) fn failure(tag: &str, reason: &str) -> StdinFailure {
    StdinFailure {
        tag: tag.into(),
        reason: reason.into(),
    }
}

pub(super) fn ask_ref(ask: &Value) -> String {
    ask["request_id"].to_string()
}

pub(super) fn reply_tag(ask: &Value) -> String {
    format!("{REPLY_TAG_PREFIX}{}", ask_ref(ask))
}

/// The captured frames of one kind that went `dir`, seen from claude.
pub(super) fn frames(fixture: &str, dir: &str, kind: &str) -> Vec<Value> {
    fixture
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["dir"] == dir && line["frame"]["type"] == kind)
        .map(|mut line| line["frame"].take())
        .collect()
}

pub(super) fn deny(reason: &str) -> Verdict {
    Verdict::Deny {
        reason: reason.into(),
    }
}
