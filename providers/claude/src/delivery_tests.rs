//! What a shim's answers prove about a message claude may or may not have read.

use akort_daemon_containment::process::{Liveness, ProcfsHost};
use akort_daemon_kernel::test_support::{self as ts, TempDir};
use akort_shim::proto::{read_client_frame, write_shim_frame};
use akort_shim::{ExitStatusInfo, ShimFrame, StreamKind};

use super::*;

const TOKEN: &str = "bind:delivery";
const LIMIT: Duration = Duration::from_secs(10);

fn cli(dir: &TempDir, binary: PathBuf) -> ClaudeCli {
    ClaudeCli::new(
        Arc::new(ProcfsHost),
        ClaudeConfig {
            binary,
            state_dir: Some(dir.0.join("state")),
            containment: ContainmentPolicy::new()
                .with_bwrap_binary(dir.0.join("no-such-bwrap"))
                .with_allow_uncontained_local_workers(true),
            mcp_bridge: Some(McpBridge {
                command: "/bin/true".into(),
                args: Vec::new(),
            }),
            ..ClaudeConfig::default()
        },
    )
}

/// Short enough for a socket path.
fn short_dir() -> TempDir {
    let id = uuid::Uuid::now_v7().simple().to_string();
    let dir = TempDir(PathBuf::from(format!("/tmp/akdt-{}", &id[id.len() - 8..])));
    std::fs::create_dir_all(&dir.0).unwrap();
    dir
}

fn launch() -> SessionLaunch {
    SessionLaunch {
        pid: None,
        start_identity: None,
        external_session_id: "sess".into(),
        control_channel_uri: None,
        session_bind_token: TOKEN.into(),
        process_group_token: None,
    }
}

fn turn(text: String) -> TurnRequest {
    TurnRequest {
        attempt: TurnAttempt {
            intent_key: "intent".into(),
            turn_id: "turn".into(),
            turn_generation: 1,
        },
        thread_id: "thread".into(),
        text,
        replay: None,
    }
}

fn out(seq: u64, stream: StreamKind, line: &str) -> ShimFrame {
    ShimFrame::Out {
        seq,
        stream,
        more: false,
        bytes: line.as_bytes().to_vec(),
    }
}

fn exited(seq: u64, code: i32) -> ShimFrame {
    ShimFrame::Exited {
        seq,
        exit: ExitStatusInfo {
            code: Some(code),
            signal: None,
        },
    }
}

/// A session on a shim that answers the first stdin frame with `answers` and never acknowledges it.
async fn session_answering(answers: Vec<ShimFrame>) -> (TempDir, ClaudeCli) {
    let dir = short_dir();
    let sock = dir.0.join("s.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_client_frame(&mut stream).await.unwrap();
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
        write_shim_frame(&mut stream, &welcome).await.unwrap();
        read_client_frame(&mut stream).await.unwrap();
        for answer in &answers {
            write_shim_frame(&mut stream, answer).await.unwrap();
        }
        while let Ok(Some(_)) = read_client_frame(&mut stream).await {}
    });
    let (client, _) = akort_shim::client::ShimClient::connect(&sock, TOKEN)
        .await
        .unwrap();
    let cli = cli(&dir, "/x/claude".into());
    let session = build_shim_session(
        &ts::key("a1", "claude", "acct"),
        1,
        "sess".into(),
        "/x/claude".into(),
        client,
        None,
        None,
        ReaderGate::Parked,
        EarlierInput::default(),
        Wiring::default(),
    );
    cli.sessions.lock().insert(TOKEN.into(), session);
    (dir, cli)
}

async fn deliver(cli: &ClaudeCli) -> PoolError {
    tokio::time::timeout(LIMIT, cli.deliver_turn(&launch(), &turn("hello".into())))
        .await
        .expect("answered in time")
        .unwrap_err()
}

#[tokio::test]
async fn an_exit_that_arrives_before_the_ack_leaves_the_message_unproven() {
    for answers in [
        vec![exited(1, 0)],
        vec![
            out(1, StreamKind::Stderr, "Error: --: not me\n"),
            exited(2, 127),
        ],
        vec![
            out(1, StreamKind::Stdout, "{\"type\":\"assistant\"}\n"),
            out(2, StreamKind::Stderr, "--: 1: exec: tool: not found\n"),
            exited(3, 127),
        ],
        vec![
            out(1, StreamKind::Stderr, "--: 1: exec: tool: not found\n"),
            exited(2, 1),
        ],
        vec![ShimFrame::StdinError {
            tag: "intent".into(),
            reason: "Broken pipe (os error 32)".into(),
        }],
    ] {
        let (_dir, cli) = session_answering(answers.clone()).await;
        for attempt in ["first", "again, once the session is over"] {
            let error = deliver(&cli).await;
            assert!(
                matches!(error, PoolError::Launch(_)),
                "{attempt}: {answers:?}: {error:?}"
            );
        }
        let answer = cli.reconcile_turn(&launch(), "intent").await;
        assert!(
            matches!(answer, TurnReconcile::Unknown(_)),
            "never re-sent: {answers:?}: {answer:?}"
        );
    }
}

#[tokio::test]
async fn a_program_the_sandbox_could_not_start_never_ran() {
    let (_dir, cli) = session_answering(vec![
        out(
            1,
            StreamKind::Stderr,
            "--: 1: exec: /x/claude: sk-secret not found\n",
        ),
        exited(2, 127),
    ])
    .await;
    let error = deliver(&cli).await;
    assert_eq!(
        error,
        PoolError::NeverRan(NotRun::Program {
            adapter: "claude",
            program: "/x/claude".into(),
            exit_code: 127,
        })
    );
    assert!(!error.to_string().contains("sk-secret"));
    assert_eq!(
        cli.reconcile_turn(&launch(), "intent").await,
        TurnReconcile::NotExecuted
    );
}

#[tokio::test]
async fn a_frame_the_shim_refused_unwritten_never_ran() {
    let (_dir, cli) = session_answering(vec![ShimFrame::StdinError {
        tag: "intent".into(),
        reason: akort_shim::STDIN_CLOSED.into(),
    }])
    .await;
    assert_eq!(
        deliver(&cli).await,
        PoolError::NeverRan(NotRun::SessionOver("claude"))
    );
}

#[tokio::test]
async fn a_partly_written_pipe_leaves_the_message_unproven() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = short_dir();
    let sockets =
        akort_daemon_containment::containment::ensure_agent_socket_dir(&dir.0.join("state"), "a1")
            .unwrap();
    let _mcp = std::os::unix::net::UnixListener::bind(sockets.join(MCP_SOCKET_FILE)).unwrap();
    let script = dir.0.join("claude");
    std::fs::write(&script, "#!/bin/sh\nhead -c 1 >/dev/null\nexit 0\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cli = cli(&dir, script);
    let spec = LaunchSpec {
        cwd: dir.0.clone(),
        ..LaunchSpec::default()
    };
    let binding = SessionBinding::fresh(Prepared::default());
    let launch = cli
        .spawn(&ts::key("a1", "claude", "acct"), &spec, &binding)
        .await
        .unwrap();
    let large = turn("x".repeat(4 << 20));
    let error = tokio::time::timeout(LIMIT, cli.deliver_turn(&launch, &large))
        .await
        .expect("answered in time")
        .unwrap_err();
    assert!(matches!(error, PoolError::Launch(_)), "{error:?}");
    let (pid, identity) = (launch.pid.unwrap(), launch.start_identity.clone().unwrap());
    let _ = cli.terminate(&launch).await;
    assert_ne!(ProcfsHost.inspect(pid, &identity), Liveness::Alive);
}
