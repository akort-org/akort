#![cfg(unix)]
#![forbid(unsafe_code)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use akort_shim::client::ShimClient;
use akort_shim::{
    ClientFrame, DEFAULT_RING_BYTES, ExitStatusInfo, PROTOCOL_VERSION, ShimCommand, ShimError,
    ShimFrame, ShimId, StdioMode, StreamKind,
};
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill};
use nix::sys::stat::Mode;
use nix::unistd::{Pid, mkfifo};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

#[path = "lifecycle/stdin_results.rs"]
mod stdin_results;

const TEST_TIMEOUT: Duration = Duration::from_secs(20);
const SHIM_BIN: &str = env!("CARGO_BIN_EXE_akort-shim");

struct TestDir {
    dir: PathBuf,
    shims: PathBuf,
}

impl TestDir {
    fn new(tag: &str) -> Self {
        let id = ShimId::new();
        let dir = std::env::temp_dir().join(format!("as-{tag}-{}", &id.as_str()[..8]));
        let shims = dir.join("s");
        std::fs::create_dir_all(&shims).expect("create test shims dir");
        Self { dir, shims }
    }

    fn socket(&self, name: &str) -> PathBuf {
        self.shims.join(format!("{name}.sock"))
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn id(&self) -> Option<u32> {
        self.0.as_ref().and_then(Child::id)
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let mut child = self.0.take().expect("child already taken");
        child.wait().await
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.start_kill();
        }
    }
}

fn shim_cmd(
    sock: &Path,
    token: &str,
    label: &str,
    orphan_timeout: Option<Duration>,
    ring_bytes: usize,
) -> ShimCommand {
    ShimCommand {
        binary: PathBuf::from(SHIM_BIN),
        socket: sock.to_path_buf(),
        bind_token: token.to_string(),
        label: label.to_string(),
        stdio: StdioMode::Pipe,
        orphan_timeout,
        ring_bytes,
        stderr_log: None,
    }
}

fn spawn_shim(cmd_spec: &ShimCommand, child_args: &[&str]) -> ChildGuard {
    let argv = cmd_spec.argv();
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd.args(child_args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    ChildGuard::new(cmd.spawn().expect("spawn akort-shim"))
}

async fn wait_for_socket(sock: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if ShimClient::inspect(sock).await.is_ok() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for shim socket {}",
            sock.display()
        );
        sleep(Duration::from_millis(15)).await;
    }
}

fn pid_is_alive(pid: u32) -> bool {
    match kill(Pid::from_raw(pid as i32), None) {
        Ok(()) => true,
        Err(Errno::EPERM) => true,
        Err(Errno::ESRCH) => false,
        Err(_) => false,
    }
}

async fn wait_for_pid_dead(pid: u32, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    loop {
        if !pid_is_alive(pid) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "process {pid} was still alive after {max_wait:?}"
        );
        sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_socket_gone(sock: &Path, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    loop {
        if std::fs::symlink_metadata(sock).is_err() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "socket {} still present after {max_wait:?}",
            sock.display()
        );
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn survives_parent_sigkill_and_replays_from_acked_seq() {
    timeout(TEST_TIMEOUT, async {
        let dir = TestDir::new("p1");
        let sock = dir.socket("s1");
        let token = "tok-survive-01";

        // Launch akort-shim from an intermediate `sh` parent that stays alive until SIGKILLed.
        let mut parent = ChildGuard::new(
            Command::new("/bin/sh")
                .arg("-c")
                .arg(
                    r#""$1" run --socket "$2" --bind-token "$3" --label parent-test --stdio pipe --ring-bytes 65536 -- /bin/sh -c 'echo one; echo two; read x; echo "got $x"; exit 3' & exec sleep 60"#,
                )
                .arg("sh")
                .arg(SHIM_BIN)
                .arg(&sock)
                .arg(token)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn intermediate sh"),
        );

        wait_for_socket(&sock).await;

        let dir_mode = std::fs::metadata(&dir.shims).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "shims dir must be 0700");
        let sock_mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(sock_mode, 0o600, "shim socket must be 0600");

        let (mut client1, welcome1) = ShimClient::connect(&sock, token)
            .await
            .expect("first connect");
        assert_eq!(welcome1.version, PROTOCOL_VERSION);
        assert_eq!(welcome1.mode, StdioMode::Pipe);
        assert_eq!(welcome1.acked_seq, 0);
        let shim_pid = welcome1.shim_pid;

        let frame1 = client1.next().await.unwrap().expect("frame 1");
        assert_eq!(
            frame1,
            ShimFrame::Out {
                seq: 1,
                stream: StreamKind::Stdout,
                more: false,
                bytes: b"one\n".to_vec(),
            }
        );
        client1.send(&ClientFrame::Ack { seq: 1 }).await.unwrap();

        // Read seq 2 without acking so reconnect must replay from seq 2.
        let frame2 = client1.next().await.unwrap().expect("frame 2");
        assert_eq!(
            frame2,
            ShimFrame::Out {
                seq: 2,
                stream: StreamKind::Stdout,
                more: false,
                bytes: b"two\n".to_vec(),
            }
        );

        let parent_pid = parent.id().expect("parent pid");
        kill(Pid::from_raw(parent_pid as i32), Signal::SIGKILL).expect("sigkill parent");
        let parent_status = parent.wait().await.expect("reap parent");
        assert!(!parent_status.success());

        drop(client1);

        let (mut client2, welcome2) = ShimClient::connect(&sock, token)
            .await
            .expect("reconnect after parent sigkill");
        assert_eq!(welcome2.shim_pid, shim_pid);
        assert_eq!(welcome2.acked_seq, 1);

        let replayed = client2.next().await.unwrap().expect("replayed frame 2");
        assert_eq!(
            replayed,
            ShimFrame::Out {
                seq: 2,
                stream: StreamKind::Stdout,
                more: false,
                bytes: b"two\n".to_vec(),
            }
        );
        client2.send(&ClientFrame::Ack { seq: 2 }).await.unwrap();

        client2
            .send(&ClientFrame::Stdin {
                tag: "t-reply".to_string(),
                bytes: b"world\n".to_vec(),
            })
            .await
            .unwrap();

        let mut got_stdin_ack = false;
        let mut got_line = false;
        let mut exited_frame = None;
        while exited_frame.is_none() {
            match client2.next().await.unwrap().expect("shim frame") {
                ShimFrame::StdinAck { tag, duplicate } => {
                    assert_eq!(tag, "t-reply");
                    assert!(!duplicate);
                    got_stdin_ack = true;
                }
                ShimFrame::Out {
                    seq,
                    stream,
                    more,
                    bytes,
                } => {
                    assert_eq!(seq, 3);
                    assert_eq!(stream, StreamKind::Stdout);
                    assert!(!more);
                    assert_eq!(bytes, b"got world\n");
                    got_line = true;
                    client2.send(&ClientFrame::Ack { seq }).await.unwrap();
                }
                ShimFrame::Exited { seq, exit } => {
                    assert_eq!(seq, 4);
                    assert_eq!(
                        exit,
                        ExitStatusInfo {
                            code: Some(3),
                            signal: None,
                        }
                    );
                    client2.send(&ClientFrame::Ack { seq }).await.unwrap();
                    exited_frame = Some(exit);
                }
                other => panic!("unexpected frame: {other:?}"),
            }
        }
        assert!(got_stdin_ack);
        assert!(got_line);
        wait_for_pid_dead(shim_pid, Duration::from_secs(5)).await;
        wait_for_socket_gone(&sock, Duration::from_secs(5)).await;
    })
    .await
    .expect("survives_parent_sigkill_and_replays_from_acked_seq timed out");
}

#[tokio::test]
async fn stdin_tags_dedupe_across_reconnect() {
    timeout(TEST_TIMEOUT, async {
        let dir = TestDir::new("p2");
        let sock = dir.socket("s2");
        let token = "tok-dedupe-02";
        let spec = shim_cmd(&sock, token, "dedupe", None, DEFAULT_RING_BYTES);
        let mut shim = spawn_shim(
            &spec,
            &[
                "/bin/sh",
                "-c",
                r#"while IFS= read -r line; do printf 'echo:%s\n' "$line"; done"#,
            ],
        );
        wait_for_socket(&sock).await;

        let (mut c1, _) = ShimClient::connect(&sock, token).await.unwrap();
        c1.send(&ClientFrame::Stdin {
            tag: "turn-1".to_string(),
            bytes: b"alpha\n".to_vec(),
        })
        .await
        .unwrap();

        let mut acked_stdin = false;
        let mut got_alpha = false;
        let mut alpha_seq = 0;
        while !(acked_stdin && got_alpha) {
            match c1.next().await.unwrap().expect("frame") {
                ShimFrame::StdinAck { tag, duplicate } => {
                    assert_eq!(tag, "turn-1");
                    assert!(!duplicate);
                    acked_stdin = true;
                }
                ShimFrame::Out { seq, bytes, .. } => {
                    assert_eq!(bytes, b"echo:alpha\n");
                    alpha_seq = seq;
                    c1.send(&ClientFrame::Ack { seq }).await.unwrap();
                    got_alpha = true;
                }
                other => panic!("unexpected frame: {other:?}"),
            }
        }
        drop(c1);

        let (mut c2, welcome2) = ShimClient::connect(&sock, token).await.unwrap();
        assert_eq!(welcome2.stdin_tags, vec!["turn-1".to_string()]);

        // Re-sending the same tag after reconnect must be acknowledged as duplicate without writing.
        c2.send(&ClientFrame::Stdin {
            tag: "turn-1".to_string(),
            bytes: b"alpha\n".to_vec(),
        })
        .await
        .unwrap();
        let dup_ack = timeout(Duration::from_secs(5), async {
            loop {
                match c2.next().await.unwrap().expect("frame") {
                    ShimFrame::Out { seq, bytes, .. } => {
                        assert_eq!(seq, alpha_seq);
                        assert_eq!(bytes, b"echo:alpha\n");
                        c2.send(&ClientFrame::Ack { seq }).await.unwrap();
                    }
                    ShimFrame::StdinAck { tag, duplicate } => break (tag, duplicate),
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
        })
        .await
        .expect("timed out waiting for duplicate StdinAck");
        assert_eq!(dup_ack, ("turn-1".to_string(), true));

        c2.send(&ClientFrame::Stdin {
            tag: "turn-2".to_string(),
            bytes: b"beta\n".to_vec(),
        })
        .await
        .unwrap();
        let mut ack2 = false;
        let mut got_beta = false;
        while !(ack2 && got_beta) {
            match c2.next().await.unwrap().expect("frame") {
                ShimFrame::StdinAck { tag, duplicate } => {
                    assert_eq!(tag, "turn-2");
                    assert!(!duplicate);
                    ack2 = true;
                }
                ShimFrame::Out { seq, bytes, .. } => {
                    assert_eq!(bytes, b"echo:beta\n");
                    c2.send(&ClientFrame::Ack { seq }).await.unwrap();
                    got_beta = true;
                }
                other => panic!("unexpected frame: {other:?}"),
            }
        }

        c2.send(&ClientFrame::CloseStdin).await.unwrap();
        match c2.next().await.unwrap().expect("exited") {
            ShimFrame::Exited { seq, exit } => {
                assert_eq!(exit.code, Some(0));
                c2.send(&ClientFrame::Ack { seq }).await.unwrap();
            }
            other => panic!("expected Exited, got {other:?}"),
        }

        let status = shim.wait().await.unwrap();
        assert!(status.success());
        wait_for_socket_gone(&sock, Duration::from_secs(5)).await;
    })
    .await
    .expect("stdin_tags_dedupe_across_reconnect timed out");
}

#[tokio::test]
async fn ring_full_applies_backpressure_not_loss() {
    timeout(TEST_TIMEOUT, async {
        let dir = TestDir::new("p3");
        let sock = dir.socket("s3");
        let token = "tok-bp-03";
        let line_count: usize = 3200;
        let pad = "x".repeat(60);
        let spec = shim_cmd(&sock, token, "backpressure", None, 4096);
        let awk_prog =
            format!(r#"BEGIN {{ for (i = 0; i < {line_count}; i++) printf "%05d:{pad}\n", i }}"#);
        let mut shim = spawn_shim(&spec, &["awk", &awk_prog]);
        wait_for_socket(&sock).await;

        // Give the child a moment to saturate the 4096-byte ring before attaching.
        sleep(Duration::from_millis(80)).await;

        // Inspect must still respond immediately while ring is full and backpressured.
        let status = ShimClient::inspect(&sock)
            .await
            .expect("inspect under backpressure");
        assert!(!status.attached);

        let (mut client, _welcome) = ShimClient::connect(&sock, token).await.unwrap();

        let mut expected_seq = 1u64;
        let mut collected = Vec::with_capacity(line_count * 67);
        let mut inspected_while_attached = false;

        loop {
            match client.next().await.unwrap().expect("frame") {
                ShimFrame::Out {
                    seq,
                    stream,
                    more,
                    bytes,
                } => {
                    assert_eq!(seq, expected_seq, "sequence gap detected");
                    expected_seq += 1;
                    assert_eq!(stream, StreamKind::Stdout);
                    assert!(!more);
                    collected.extend_from_slice(&bytes);

                    if !inspected_while_attached && seq == 16 {
                        let st = ShimClient::inspect(&sock)
                            .await
                            .expect("mid-stream inspect");
                        assert!(st.attached);
                        inspected_while_attached = true;
                    }

                    if seq % 16 == 0 {
                        client.send(&ClientFrame::Ack { seq }).await.unwrap();
                    }
                }
                ShimFrame::Exited { seq, exit } => {
                    assert_eq!(seq, expected_seq);
                    assert_eq!(exit.code, Some(0));
                    client.send(&ClientFrame::Ack { seq }).await.unwrap();
                    break;
                }
                other => panic!("unexpected frame: {other:?}"),
            }
        }

        assert!(inspected_while_attached);
        assert!(
            collected.len() > 200 * 1024,
            "expected >200 KiB output, got {}",
            collected.len()
        );
        let text = String::from_utf8(collected).expect("utf-8 output");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), line_count);
        for (idx, line) in lines.iter().enumerate() {
            assert_eq!(*line, format!("{idx:05}:{pad}"));
        }

        let exit_status = shim.wait().await.unwrap();
        assert!(exit_status.success());
        wait_for_socket_gone(&sock, Duration::from_secs(5)).await;
    })
    .await
    .expect("ring_full_applies_backpressure_not_loss timed out");
}

#[tokio::test]
async fn sigterm_forwards_and_reports_exit_status() {
    timeout(TEST_TIMEOUT, async {
        let dir = TestDir::new("p4");
        let sock = dir.socket("s4");
        let token = "tok-term-04";
        // Large 30m orphan timeout must NOT delay exit on external SIGTERM (B5).
        let spec = shim_cmd(
            &sock,
            token,
            "sigterm",
            Some(Duration::from_secs(1800)),
            DEFAULT_RING_BYTES,
        );
        let mut shim = spawn_shim(&spec, &["/bin/sh", "-c", "echo ready; exec sleep 60"]);
        wait_for_socket(&sock).await;

        let (mut client, welcome) = ShimClient::connect(&sock, token).await.unwrap();
        let ready = client.next().await.unwrap().expect("ready line");
        assert_eq!(
            ready,
            ShimFrame::Out {
                seq: 1,
                stream: StreamKind::Stdout,
                more: false,
                bytes: b"ready\n".to_vec(),
            }
        );
        client.send(&ClientFrame::Ack { seq: 1 }).await.unwrap();

        let started = Instant::now();
        kill(Pid::from_raw(welcome.shim_pid as i32), Signal::SIGTERM).expect("send SIGTERM");

        match client.next().await.unwrap().expect("exited frame") {
            ShimFrame::Exited { exit, .. } => {
                assert_eq!(exit.signal, Some(Signal::SIGTERM as i32));
            }
            other => panic!("expected Exited after SIGTERM, got {other:?}"),
        }

        let status = shim.wait().await.unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "SIGTERM exit must not wait on orphan_timeout"
        );
        assert_eq!(status.code(), Some(128 + Signal::SIGTERM as i32));
        wait_for_socket_gone(&sock, Duration::from_secs(5)).await;
    })
    .await
    .expect("sigterm_forwards_and_reports_exit_status timed out");
}

#[tokio::test]
async fn orphan_timeout_reaps_unattached_shim() {
    timeout(TEST_TIMEOUT, async {
        let dir = TestDir::new("p5");
        let sock = dir.socket("s5");
        let token = "tok-orphan-05";
        let spec = shim_cmd(
            &sock,
            token,
            "orphan-1s",
            Some(Duration::from_secs(1)),
            DEFAULT_RING_BYTES,
        );
        let mut shim = spawn_shim(&spec, &["/bin/sh", "-c", "exec sleep 60"]);
        wait_for_socket(&sock).await;

        let info = ShimClient::inspect(&sock).await.expect("inspect orphan");
        assert!(!info.attached);
        assert!(info.child_alive);
        let child_pid = info.child_pid.expect("child pid");

        let started = Instant::now();
        let status = shim.wait().await.unwrap();
        assert!(!status.success());
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "orphan timeout took too long: {:?}",
            started.elapsed()
        );
        wait_for_pid_dead(child_pid, Duration::from_secs(5)).await;
        wait_for_socket_gone(&sock, Duration::from_secs(5)).await;

        // Also verify --orphan-timeout-secs 0 reaps immediately without treating 0 as disabled.
        let sock_zero = dir.socket("s5z");
        let spec_zero = shim_cmd(
            &sock_zero,
            token,
            "orphan-0s",
            Some(Duration::ZERO),
            DEFAULT_RING_BYTES,
        );
        let started_zero = Instant::now();
        let mut shim_zero = spawn_shim(&spec_zero, &["/bin/sh", "-c", "exec sleep 60"]);
        let _ = shim_zero.wait().await.unwrap();
        assert!(
            started_zero.elapsed() < Duration::from_secs(5),
            "orphan-timeout-secs 0 must reap immediately"
        );
        wait_for_socket_gone(&sock_zero, Duration::from_secs(5)).await;
    })
    .await
    .expect("orphan_timeout_reaps_unattached_shim timed out");
}

#[tokio::test]
async fn shutdown_kills_tree_and_unlinks_socket() {
    timeout(TEST_TIMEOUT, async {
        let dir = TestDir::new("p6");
        let sock = dir.socket("s6");
        let token = "tok-shutdown-06";
        let spec = shim_cmd(&sock, token, "shutdown-tree", None, DEFAULT_RING_BYTES);
        let mut shim = spawn_shim(
            &spec,
            &[
                "/bin/sh",
                "-c",
                r#"sleep 60 & gpid=$!; echo "gpid:$gpid"; read line; echo "alive:$line"; wait"#,
            ],
        );
        wait_for_socket(&sock).await;

        let (mut client, welcome) = ShimClient::connect(&sock, token).await.unwrap();
        let child_pid = welcome.child_pid.expect("child pid");

        let gpid_line = match client.next().await.unwrap().expect("gpid frame") {
            ShimFrame::Out { seq, bytes, .. } => {
                client.send(&ClientFrame::Ack { seq }).await.unwrap();
                String::from_utf8(bytes).unwrap()
            }
            other => panic!("expected Out with gpid, got {other:?}"),
        };
        let grandchild_pid: u32 = gpid_line
            .trim()
            .strip_prefix("gpid:")
            .expect("gpid prefix")
            .parse()
            .expect("grandchild pid");
        assert!(pid_is_alive(grandchild_pid));

        // Inspect must work without bind_token and must NOT evict the active client.
        let status = ShimClient::inspect(&sock)
            .await
            .expect("inspect while attached");
        assert_eq!(status.version, PROTOCOL_VERSION);
        assert_eq!(status.shim_pid, welcome.shim_pid);
        assert_eq!(status.child_pid, Some(child_pid));
        assert!(status.child_alive);
        assert!(status.attached);
        assert_eq!(status.bind_token, token);
        assert_eq!(status.label, "shutdown-tree");
        assert_eq!(status.exited, None);

        // Prove active client was not evicted by sending stdin and receiving output.
        client
            .send(&ClientFrame::Stdin {
                tag: "still-attached".to_string(),
                bytes: b"yes\n".to_vec(),
            })
            .await
            .unwrap();
        let mut saw_ack = false;
        let mut saw_alive = false;
        while !(saw_ack && saw_alive) {
            match client.next().await.unwrap().expect("post-inspect frame") {
                ShimFrame::StdinAck { tag, duplicate } => {
                    assert_eq!(tag, "still-attached");
                    assert!(!duplicate);
                    saw_ack = true;
                }
                ShimFrame::Out { seq, bytes, .. } => {
                    assert_eq!(bytes, b"alive:yes\n");
                    client.send(&ClientFrame::Ack { seq }).await.unwrap();
                    saw_alive = true;
                }
                other => panic!("unexpected frame: {other:?}"),
            }
        }

        // AdminShutdown requires no bind_token, kills the child tree, and unlinks the socket.
        ShimClient::admin_shutdown(&sock)
            .await
            .expect("admin shutdown");
        assert!(
            std::fs::symlink_metadata(&sock).is_err(),
            "socket must be unlinked before admin_shutdown returns"
        );

        let _ = shim.wait().await.unwrap();
        wait_for_pid_dead(child_pid, Duration::from_secs(5)).await;
        wait_for_pid_dead(grandchild_pid, Duration::from_secs(5)).await;
    })
    .await
    .expect("shutdown_kills_tree_and_unlinks_socket timed out");
}

#[tokio::test]
async fn wrong_bind_token_refused() {
    timeout(TEST_TIMEOUT, async {
        let dir = TestDir::new("p7");
        let sock = dir.socket("s7");
        let token = "correct-secret-token-07";
        let spec = shim_cmd(&sock, token, "auth", None, DEFAULT_RING_BYTES);
        let mut shim = spawn_shim(
            &spec,
            &[
                "/bin/sh",
                "-c",
                r#"echo started; read line; echo "echo:$line"; exit 0"#,
            ],
        );
        wait_for_socket(&sock).await;

        let (mut valid_client, _) = ShimClient::connect(&sock, token).await.unwrap();
        let started = valid_client.next().await.unwrap().expect("started");
        assert_eq!(
            started,
            ShimFrame::Out {
                seq: 1,
                stream: StreamKind::Stdout,
                more: false,
                bytes: b"started\n".to_vec(),
            }
        );
        valid_client
            .send(&ClientFrame::Ack { seq: 1 })
            .await
            .unwrap();

        let err1 = ShimClient::connect(&sock, "wrong-secret-token-07")
            .await
            .unwrap_err();
        assert!(
            matches!(err1, ShimError::Refused(_)),
            "expected Refused, got {err1:?}"
        );
        let err2 = ShimClient::connect(&sock, "").await.unwrap_err();
        assert!(
            matches!(err2, ShimError::Refused(_)),
            "expected Refused for empty token, got {err2:?}"
        );

        // Refused handshakes must not evict the active valid client.
        valid_client
            .send(&ClientFrame::Stdin {
                tag: "after-refused".to_string(),
                bytes: b"still-here\n".to_vec(),
            })
            .await
            .unwrap();
        let mut got_echo = false;
        let mut got_exit = false;
        while !got_exit {
            match valid_client
                .next()
                .await
                .unwrap()
                .expect("valid client frame")
            {
                ShimFrame::StdinAck { tag, duplicate } => {
                    assert_eq!(tag, "after-refused");
                    assert!(!duplicate);
                }
                ShimFrame::Out { seq, bytes, .. } => {
                    assert_eq!(bytes, b"echo:still-here\n");
                    valid_client.send(&ClientFrame::Ack { seq }).await.unwrap();
                    got_echo = true;
                }
                ShimFrame::Exited { seq, exit } => {
                    assert_eq!(exit.code, Some(0));
                    valid_client.send(&ClientFrame::Ack { seq }).await.unwrap();
                    got_exit = true;
                }
                other => panic!("unexpected frame: {other:?}"),
            }
        }
        assert!(got_echo);
        let status = shim.wait().await.unwrap();
        assert!(status.success());
    })
    .await
    .expect("wrong_bind_token_refused timed out");
}

#[tokio::test]
async fn passthrough_fds_reach_child_and_close_in_shim() {
    timeout(TEST_TIMEOUT, async {
        let dir = TestDir::new("p8");
        let sock = dir.socket("s8");
        let token = "tok-fd-08";
        let fifo = dir.dir.join("status.fifo");
        mkfifo(&fifo, Mode::S_IRWXU).expect("create status fifo");

        let fifo_reader = fifo.clone();
        let read_task = tokio::task::spawn_blocking(move || std::fs::read(&fifo_reader));

        // Open fd 3 in a dedicated subshell before exec'ing akort-shim so parallel tests never inherit it.
        let mut shim = ChildGuard::new(
            Command::new("/bin/sh")
                .arg("-c")
                .arg(
                    r#"exec 3>"$1"; exec "$2" run --socket "$3" --bind-token "$4" --label passthrough-fd --stdio pipe --ring-bytes 65536 -- /bin/sh -c 'printf "child-wrote\n" >&3; exec 3>&-; exec sleep 60'"#,
                )
                .arg("sh")
                .arg(&fifo)
                .arg(SHIM_BIN)
                .arg(&sock)
                .arg(token)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn shim with passthrough fd"),
        );

        let payload = read_task
            .await
            .expect("join fifo reader")
            .expect("read passthrough fifo to EOF");
        assert_eq!(payload, b"child-wrote\n");

        // Both shim and child must still be alive after the passthrough fd reached EOF.
        wait_for_socket(&sock).await;
        let status = ShimClient::inspect(&sock).await.expect("shim still alive");
        assert!(status.child_alive);

        ShimClient::admin_shutdown(&sock).await.unwrap();
        let _ = shim.wait().await.unwrap();
    })
    .await
    .expect("passthrough_fds_reach_child_and_close_in_shim timed out");
}

#[tokio::test]
async fn die_with_parent_binds_to_shim() {
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("SKIP die_with_parent_binds_to_shim: Linux-only bwrap --die-with-parent test");
        return;
    }

    #[cfg(target_os = "linux")]
    timeout(TEST_TIMEOUT, async {
        let bwrap_probe = Command::new("bwrap")
            .args([
                "--ro-bind",
                "/",
                "/",
                "--die-with-parent",
                "--",
                "/bin/true",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        let probe_status = match bwrap_probe {
            Ok(status) => status,
            Err(error) => {
                assert!(
                    std::env::var_os("AKORT_REQUIRE_RIGS").is_none(),
                    "AKORT_REQUIRE_RIGS: bwrap not installed: {error}"
                );
                eprintln!("SKIPPED: bwrap not installed: {error}");
                return;
            }
        };
        if !probe_status.success() {
            assert!(
                std::env::var_os("AKORT_REQUIRE_RIGS").is_none(),
                "AKORT_REQUIRE_RIGS: bwrap unusable in this environment ({probe_status})"
            );
            eprintln!("SKIPPED: bwrap unusable in this environment ({probe_status})");
            return;
        }

        let dir = TestDir::new("p9");
        let sock = dir.socket("s9");
        let token = "tok-bwrap-09";
        let spec = shim_cmd(&sock, token, "bwrap-dwp", None, DEFAULT_RING_BYTES);
        let mut shim = spawn_shim(
            &spec,
            &[
                "bwrap",
                "--ro-bind",
                "/",
                "/",
                "--die-with-parent",
                "--",
                "/bin/sh",
                "-c",
                "echo $$; exec sleep 60",
            ],
        );
        wait_for_socket(&sock).await;

        let (mut client, welcome) = ShimClient::connect(&sock, token).await.unwrap();
        let pid_line = match client.next().await.unwrap().expect("bwrap pid line") {
            ShimFrame::Out { seq, bytes, .. } => {
                client.send(&ClientFrame::Ack { seq }).await.unwrap();
                String::from_utf8(bytes).unwrap()
            }
            other => panic!("expected Out with pid, got {other:?}"),
        };
        let bwrap_pid: u32 = pid_line.trim().parse().expect("parse bwrap inner pid");
        assert!(pid_is_alive(bwrap_pid));

        // SIGKILL the shim directly so only kernel PR_SET_PDEATHSIG kills the bwrap child.
        kill(Pid::from_raw(welcome.shim_pid as i32), Signal::SIGKILL).expect("sigkill shim");
        let _ = shim.wait().await.unwrap();

        wait_for_pid_dead(bwrap_pid, Duration::from_secs(5)).await;
    })
    .await
    .expect("die_with_parent_binds_to_shim timed out");
}
