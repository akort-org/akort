//! The reader of a shim while output is unwritten: no further frame comes to wake it.

use akort_daemon_kernel::test_support::{self as ts, TempDir};
use akort_daemon_kernel::usage::CommandSample;
use akort_shim::proto::{read_client_frame, write_shim_frame};
use akort_shim::{ClientFrame, ShimFrame, StreamKind};
use tokio::net::UnixStream;

use super::*;

const LIMIT: Duration = Duration::from_secs(20);
const TOKEN: &str = "bind:acks";
const LINE: usize = 1024 * 1024;
const LINES: usize = akort_shim::DEFAULT_RING_BYTES / LINE;

/// Writes nothing, and stores that output is given up only once it is allowed to.
struct Holding {
    may_store: watch::Sender<bool>,
    asked: watch::Sender<usize>,
    settled: watch::Sender<bool>,
}

impl TurnObserver for Holding {
    fn on_usage<'a>(&'a self, _: &'a str, _: UsageSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _: &'a str, _: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_turn_settled<'a>(&'a self, _: &'a str, _: &'a TurnAttempt, _: TurnOutcome) -> Io<'a, ()> {
        self.settled.send_replace(true);
        Box::pin(async {})
    }

    fn flush_durably<'a>(&'a self, _: &'a str) -> Io<'a, bool> {
        Box::pin(async { false })
    }

    fn release_unwritten<'a>(&'a self, _: &'a str) -> Io<'a, bool> {
        self.asked.send_modify(|asked| *asked += 1);
        let stored = *self.may_store.borrow();
        Box::pin(async move { stored })
    }
}

struct Full {
    shim: UnixStream,
    held: Arc<Holding>,
    session: Arc<Session>,
    _dir: TempDir,
}

/// The shim's end of a session that reports to `observer` and runs one turn.
async fn connected(observer: Arc<dyn TurnObserver>) -> (UnixStream, Arc<Session>, TempDir) {
    let id = uuid::Uuid::now_v7().simple().to_string();
    let dir = TempDir(PathBuf::from(format!("/tmp/akac-{}", &id[id.len() - 8..])));
    std::fs::create_dir_all(&dir.0).unwrap();
    let socket = dir.0.join("s.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let serve = async {
        let (mut shim, _) = listener.accept().await.unwrap();
        read_client_frame(&mut shim).await.unwrap();
        let welcome = ShimFrame::Welcome {
            version: akort_shim::PROTOCOL_VERSION,
            mode: akort_shim::StdioMode::Pipe,
            shim_pid: std::process::id(),
            child_pid: Some(99999),
            bind_token: TOKEN.into(),
            label: "sess".into(),
            acked_seq: 0,
            next_seq: 1,
            stdin_tags: Vec::new(),
            stdin_queued: Vec::new(),
            stdin_failed: Vec::new(),
            exited: None,
        };
        write_shim_frame(&mut shim, &welcome).await.unwrap();
        shim
    };
    let connect = akort_shim::client::ShimClient::connect(&socket, TOKEN);
    let joined = async { tokio::join!(serve, connect) };
    let (shim, connected) = tokio::time::timeout(LIMIT, joined)
        .await
        .expect("connected in time");
    let session = build_shim_session(
        &ts::key("a1", "claude", "acct"),
        1,
        "sess".into(),
        "/x/claude".into(),
        connected.unwrap().0,
        None,
        None,
        ReaderGate::Armed,
        EarlierInput::default(),
        Wiring {
            observer: Some(observer),
            ..Wiring::default()
        },
    );
    let turn = TurnAttempt {
        intent_key: "turn".into(),
        turn_id: "turn-1".into(),
        turn_generation: 1,
    };
    assert!(matches!(session.enqueue(&turn), Enqueued::Queued));
    (shim, session, dir)
}

/// A session whose shim sent as many unwritten bytes as its ring holds, all of them read by the session.
async fn full() -> Full {
    let held = Arc::new(Holding {
        may_store: watch::Sender::new(false),
        asked: watch::Sender::new(0),
        settled: watch::Sender::new(false),
    });
    let (mut shim, session, dir) = connected(held.clone()).await;
    let mut bytes = vec![b'x'; LINE];
    bytes[LINE - 1] = b'\n';
    let fill = async {
        for seq in 1..=LINES as u64 {
            let line = ShimFrame::Out {
                seq,
                stream: StreamKind::Stdout,
                more: false,
                bytes: bytes.clone(),
            };
            write_shim_frame(&mut shim, &line).await.unwrap();
        }
    };
    tokio::time::timeout(LIMIT, fill).await.expect("all sent");
    // Every line from the limit on asks once; one more can only come from the timer.
    let by_lines = LINES - UNACKED_LIMIT / LINE + 1;
    let mut asked = held.asked.subscribe();
    tokio::time::timeout(LIMIT, asked.wait_for(|asked| *asked > by_lines))
        .await
        .expect("asked again without a frame")
        .unwrap();
    Full {
        shim,
        held,
        session,
        _dir: dir,
    }
}

#[tokio::test]
async fn a_full_ring_is_acknowledged_once_giving_it_up_can_be_stored() {
    let mut full = full().await;
    full.held.may_store.send_replace(true);
    let acked = tokio::time::timeout(LIMIT, read_client_frame(&mut full.shim))
        .await
        .expect("acknowledged without another frame")
        .unwrap();
    assert_eq!(acked, Some(ClientFrame::Ack { seq: LINES as u64 }));
}

#[tokio::test]
async fn the_retry_of_a_full_ring_ends_with_its_session() {
    let full = full().await;
    drop(full.shim);
    let mut settled = full.held.settled.subscribe();
    tokio::time::timeout(LIMIT, settled.wait_for(|settled| *settled))
        .await
        .expect("the turn ends")
        .unwrap();
    let tasks: Vec<_> = full.session.io_tasks.lock().drain(..).collect();
    for task in tasks {
        tokio::time::timeout(LIMIT, task)
            .await
            .expect("the reader ends")
            .unwrap();
    }
}

/// Holds every line until `stored` is set, and keeps the texts in the order they came.
#[derive(Default)]
struct Late {
    stored: watch::Sender<bool>,
    flushes: watch::Sender<usize>,
    texts: Mutex<Vec<String>>,
}

impl TurnObserver for Late {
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
        self.texts.lock().push(text.to_owned());
        Box::pin(async {})
    }

    fn flush_durably<'a>(&'a self, _: &'a str) -> Io<'a, bool> {
        self.flushes.send_modify(|flushes| *flushes += 1);
        let stored = *self.stored.borrow();
        Box::pin(async move { stored })
    }

    fn written<'a>(&'a self, _: &'a str) -> Io<'a, ()> {
        Box::pin(async move {
            let mut stored = self.stored.subscribe();
            stored.wait_for(|stored| *stored).await.unwrap();
        })
    }
}

async fn say(shim: &mut UnixStream, seq: u64) {
    let event = json!({
        "type": "assistant",
        "message": { "content": [{ "type": "text", "text": seq.to_string() }] },
    });
    let line = ShimFrame::Out {
        seq,
        stream: StreamKind::Stdout,
        more: false,
        bytes: format!("{event}\n").into_bytes(),
    };
    write_shim_frame(shim, &line).await.unwrap();
}

async fn next_ack(shim: &mut UnixStream) -> u64 {
    let frame = tokio::time::timeout(LIMIT, read_client_frame(shim))
        .await
        .expect("acknowledged in time")
        .unwrap();
    match frame {
        Some(ClientFrame::Ack { seq }) => seq,
        other => panic!("not an acknowledgment: {other:?}"),
    }
}

#[tokio::test]
async fn held_output_is_acknowledged_once_it_is_written_without_another_frame() {
    let late = Arc::new(Late::default());
    let (mut shim, _session, _dir) = connected(late.clone()).await;
    for seq in 1..=2 {
        say(&mut shim, seq).await;
    }
    let mut flushes = late.flushes.subscribe();
    tokio::time::timeout(LIMIT, flushes.wait_for(|flushes| *flushes == 2))
        .await
        .expect("both lines handled")
        .unwrap();
    let early =
        tokio::time::timeout(Duration::from_millis(200), read_client_frame(&mut shim)).await;
    assert!(early.is_err(), "acknowledged while it is only in memory");

    late.stored.send_replace(true);
    assert_eq!(next_ack(&mut shim).await, 2);
}

#[tokio::test]
async fn lines_that_arrive_while_output_gets_written_keep_their_order() {
    // Odd, so that the last line stays held and only the signal can acknowledge it.
    const LAST: u64 = 201;
    let late = Arc::new(Late::default());
    let (mut shim, _session, _dir) = connected(late.clone()).await;
    for seq in 1..=LAST {
        late.stored.send_replace(seq % 2 == 0);
        say(&mut shim, seq).await;
        tokio::task::yield_now().await;
    }
    let mut flushes = late.flushes.subscribe();
    tokio::time::timeout(LIMIT, flushes.wait_for(|flushes| *flushes == LAST as usize))
        .await
        .expect("every line handled")
        .unwrap();
    late.stored.send_replace(true);
    let mut acked = 0;
    while acked < LAST {
        let next = next_ack(&mut shim).await;
        assert!(next > acked, "{next} after {acked}");
        acked = next;
    }
    let sent: Vec<String> = (1..=LAST).map(|seq| seq.to_string()).collect();
    assert_eq!(*late.texts.lock(), sent);
}
