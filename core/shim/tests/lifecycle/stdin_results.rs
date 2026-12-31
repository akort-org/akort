//! What each client hears about input that was queued, written or failed.

use akort_shim::proto::{read_shim_frame, write_client_frame};
use akort_shim::{STDIN_CLOSED, StdinFailure};
use tokio::net::UnixStream;

use super::*;

/// More than a pipe holds, so the write stays unfinished until the child reads or closes its input.
const BLOCKING_BYTES: usize = 1024 * 1024;

/// Waits at most 20 s for the gate file `$1`, reading nothing from stdin.
const WAIT_FOR_GATE: &str =
    r#"i=0; while [ ! -e "$1" ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done; "#;

struct GatedShim {
    dir: TestDir,
    sock: PathBuf,
    token: &'static str,
    log: PathBuf,
    _shim: ChildGuard,
}

impl GatedShim {
    async fn start(token: &'static str, then: &str) -> Self {
        let dir = TestDir::new("q");
        let sock = dir.socket("q");
        let log = dir.dir.join("shim.log");
        let gate = dir.dir.join("gate");
        let mut spec = shim_cmd(&sock, token, "stdin", None, DEFAULT_RING_BYTES);
        spec.stderr_log = Some(log.clone());
        let script = format!("{WAIT_FOR_GATE}{then}");
        let shim = spawn_shim(
            &spec,
            &["/bin/sh", "-c", &script, "sh", gate.to_str().unwrap()],
        );
        wait_for_socket(&sock).await;
        Self {
            dir,
            sock,
            token,
            log,
            _shim: shim,
        }
    }

    fn open_gate(&self) {
        std::fs::write(self.dir.dir.join("gate"), b"").expect("open gate");
    }

    async fn connect(&self) -> (ShimClient, akort_shim::WelcomeInfo) {
        ShimClient::connect(&self.sock, self.token)
            .await
            .expect("connect")
    }

    /// The shim logs a failed write in the same step that records it.
    async fn wait_for_failed_write(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let log = std::fs::read_to_string(&self.log).unwrap_or_default();
            if log.contains("code=stdin_write_failed") {
                return;
            }
            assert!(Instant::now() < deadline, "no failed write in: {log}");
            sleep(Duration::from_millis(15)).await;
        }
    }
}

async fn send(client: &mut ShimClient, tag: &str, bytes: Vec<u8>) {
    let tag = tag.to_string();
    client
        .send(&ClientFrame::Stdin { tag, bytes })
        .await
        .expect("send stdin");
}

/// Returns once the shim has handled every frame sent before it, with the frames it answered first.
async fn barrier(client: &mut ShimClient) -> Vec<ShimFrame> {
    client.send(&ClientFrame::Inspect).await.expect("inspect");
    let mut before = Vec::new();
    loop {
        match client.next().await.expect("read").expect("frame") {
            ShimFrame::Status { .. } => return before,
            other => before.push(other),
        }
    }
}

async fn next(client: &mut ShimClient) -> ShimFrame {
    client.next().await.expect("read").expect("frame")
}

fn ack(tag: &str, duplicate: bool) -> ShimFrame {
    ShimFrame::StdinAck {
        tag: tag.to_string(),
        duplicate,
    }
}

fn error(tag: &str, reason: &str) -> ShimFrame {
    ShimFrame::StdinError {
        tag: tag.to_string(),
        reason: reason.to_string(),
    }
}

fn closed(tag: &str) -> StdinFailure {
    StdinFailure {
        tag: tag.to_string(),
        reason: STDIN_CLOSED.to_string(),
    }
}

#[tokio::test]
async fn a_client_that_connects_during_a_write_gets_its_result() {
    timeout(TEST_TIMEOUT, async {
        let shim = GatedShim::start("tok-queued", "wc -c").await;
        let (mut c1, _) = shim.connect().await;
        send(&mut c1, "turn-1", vec![b'a'; BLOCKING_BYTES]).await;
        send(&mut c1, "turn-2", b"b".to_vec()).await;
        assert_eq!(barrier(&mut c1).await, []);
        drop(c1);

        let (mut c2, welcome) = shim.connect().await;
        assert!(welcome.stdin_tags.is_empty());
        assert_eq!(welcome.stdin_queued, ["turn-1", "turn-2"]);
        assert!(welcome.stdin_failed.is_empty());
        send(&mut c2, "turn-1", vec![b'a'; BLOCKING_BYTES]).await;
        assert_eq!(barrier(&mut c2).await, []);

        shim.open_gate();
        assert_eq!(next(&mut c2).await, ack("turn-1", false));
        assert_eq!(next(&mut c2).await, ack("turn-2", false));
        send(&mut c2, "turn-1", vec![b'a'; BLOCKING_BYTES]).await;
        assert_eq!(next(&mut c2).await, ack("turn-1", true));

        c2.send(&ClientFrame::CloseStdin).await.unwrap();
        let ShimFrame::Out { bytes, .. } = next(&mut c2).await else {
            panic!("expected the byte count");
        };
        let count = String::from_utf8(bytes).unwrap();
        assert_eq!(count.trim(), (BLOCKING_BYTES + 1).to_string());
        ShimClient::admin_shutdown(&shim.sock).await.unwrap();
    })
    .await
    .expect("a_client_that_connects_during_a_write_gets_its_result timed out");
}

#[tokio::test]
async fn a_failed_write_is_told_to_the_client_attached_when_it_fails() {
    timeout(TEST_TIMEOUT, async {
        let shim = GatedShim::start("tok-fail-live", "exec 0<&-; sleep 30").await;
        let (mut c1, _) = shim.connect().await;
        send(&mut c1, "turn-1", vec![b'a'; BLOCKING_BYTES]).await;
        send(&mut c1, "turn-2", b"b".to_vec()).await;
        assert_eq!(barrier(&mut c1).await, []);

        let (mut c2, welcome) = shim.connect().await;
        assert_eq!(welcome.stdin_queued, ["turn-1", "turn-2"]);
        shim.open_gate();
        let ShimFrame::StdinError { tag, reason } = next(&mut c2).await else {
            panic!("expected the write error");
        };
        assert_eq!(tag, "turn-1");
        assert_ne!(reason, STDIN_CLOSED);
        assert_eq!(next(&mut c2).await, error("turn-2", STDIN_CLOSED));
        ShimClient::admin_shutdown(&shim.sock).await.unwrap();
    })
    .await
    .expect("a_failed_write_is_told_to_the_client_attached_when_it_fails timed out");
}

#[tokio::test]
async fn a_write_that_failed_with_no_client_is_told_to_every_later_one() {
    timeout(TEST_TIMEOUT, async {
        let shim = GatedShim::start("tok-fail-away", "exec 0<&-; sleep 30").await;
        let (mut c1, _) = shim.connect().await;
        send(&mut c1, "turn-1", vec![b'a'; BLOCKING_BYTES]).await;
        send(&mut c1, "turn-2", b"b".to_vec()).await;
        send(&mut c1, "turn-3", b"c".to_vec()).await;
        assert_eq!(barrier(&mut c1).await, []);
        drop(c1);
        while ShimClient::inspect(&shim.sock).await.unwrap().attached {
            sleep(Duration::from_millis(15)).await;
        }
        shim.open_gate();
        shim.wait_for_failed_write().await;

        let (mut c2, second) = shim.connect().await;
        assert!(second.stdin_tags.is_empty());
        assert!(second.stdin_queued.is_empty());
        assert_eq!(second.stdin_failed.len(), 3);
        let first = second.stdin_failed[0].clone();
        assert_eq!(first.tag, "turn-1");
        assert_ne!(first.reason, STDIN_CLOSED);
        assert_eq!(
            second.stdin_failed[1..],
            [closed("turn-2"), closed("turn-3")]
        );

        send(&mut c2, "turn-1", b"a".to_vec()).await;
        assert_eq!(next(&mut c2).await, error("turn-1", &first.reason));
        send(&mut c2, "turn-2", b"b".to_vec()).await;
        assert_eq!(next(&mut c2).await, error("turn-2", STDIN_CLOSED));
        send(&mut c2, "turn-4", b"d".to_vec()).await;
        assert_eq!(next(&mut c2).await, error("turn-4", STDIN_CLOSED));
        drop(c2);

        let (_c3, third) = shim.connect().await;
        assert_eq!(third.stdin_failed, second.stdin_failed);
        ShimClient::admin_shutdown(&shim.sock).await.unwrap();
    })
    .await
    .expect("a_write_that_failed_with_no_client_is_told_to_every_later_one timed out");
}

#[tokio::test]
async fn a_write_that_ends_during_a_handshake_is_never_lost() {
    timeout(TEST_TIMEOUT, async {
        let shim = GatedShim::start("tok-window", "cat >/dev/null").await;
        shim.open_gate();
        let (mut client, _) = shim.connect().await;
        for i in 0..100 {
            let tag = format!("turn-{i}");
            send(&mut client, &tag, vec![b'a'; 128 * 1024]).await;
            barrier(&mut client).await;
            let (later, welcome) = shim.connect().await;
            client = later;
            if welcome.stdin_queued.contains(&tag) {
                assert!(!welcome.stdin_tags.contains(&tag));
                assert_eq!(next(&mut client).await, ack(&tag, false));
            } else {
                assert!(welcome.stdin_tags.contains(&tag), "{tag} was lost");
            }
        }
        ShimClient::admin_shutdown(&shim.sock).await.unwrap();
    })
    .await
    .expect("a_write_that_ends_during_a_handshake_is_never_lost timed out");
}

#[tokio::test]
async fn a_version_1_client_is_refused() {
    timeout(TEST_TIMEOUT, async {
        assert_eq!(PROTOCOL_VERSION, 2);
        let shim = GatedShim::start("tok-v1", "cat >/dev/null").await;
        let mut stream = UnixStream::connect(&shim.sock).await.unwrap();
        let hello = ClientFrame::Hello {
            version: 1,
            bind_token: shim.token.to_string(),
        };
        write_client_frame(&mut stream, &hello).await.unwrap();
        let Some(ShimFrame::Refused { reason }) = read_shim_frame(&mut stream).await.unwrap()
        else {
            panic!("a version 1 client was not refused");
        };
        assert!(
            reason.contains("unsupported protocol version 1"),
            "{reason}"
        );
        ShimClient::admin_shutdown(&shim.sock).await.unwrap();
    })
    .await
    .expect("a_version_1_client_is_refused timed out");
}
