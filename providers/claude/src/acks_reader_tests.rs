//! The reader of a shim whose ring is full of unwritten output: no further frame comes to wake it.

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

/// A session whose shim sent as many unwritten bytes as its ring holds, all of them read by the session.
async fn full() -> Full {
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
    let (mut shim, connected) = tokio::time::timeout(LIMIT, joined)
        .await
        .expect("connected in time");
    let held = Arc::new(Holding {
        may_store: watch::Sender::new(false),
        asked: watch::Sender::new(0),
        settled: watch::Sender::new(false),
    });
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
            observer: Some(held.clone()),
            ..Wiring::default()
        },
    );
    let turn = TurnAttempt {
        intent_key: "turn".into(),
        turn_id: "turn-1".into(),
        turn_generation: 1,
    };
    assert!(matches!(session.enqueue(&turn), Enqueued::Queued));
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
