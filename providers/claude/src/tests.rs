use super::*;
use akort_daemon_containment::containment::ContainmentPolicy;
use akort_daemon_kernel::test_support as ts;
use akort_daemon_kernel::test_support::TempDir;
use akort_providers::pool::Prepared;
use std::os::unix::fs::PermissionsExt;

fn fixture() -> (TempDir, ClaudeCli, SessionKey, LaunchSpec) {
    let dir = TempDir::new("claude-home");
    let state_dir = dir.0.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let cli = ClaudeCli::new(
        Arc::new(ProcfsHost),
        ClaudeConfig {
            binary: PathBuf::from("/bin/true"),
            state_dir: Some(state_dir),
            containment: ContainmentPolicy::new()
                .with_bwrap_binary(dir.0.join("no-such-bwrap"))
                .with_allow_uncontained_local_workers(true),
            mcp_bridge: Some(McpBridge {
                command: "/bin/true".into(),
                args: Vec::new(),
            }),
            ..ClaudeConfig::default()
        },
    );
    let key = ts::key("a1", "claude", "acct");
    let spec = LaunchSpec {
        cwd: dir.0.clone(),
        ..LaunchSpec::default()
    };
    (dir, cli, key, spec)
}

fn rate_limit(info: Value) -> Vec<QuotaWindowSample> {
    let event = json!({"type": "rate_limit_event", "rate_limit_info": info});
    parse_rate_limit_telemetry(&event, DateTime::from_timestamp(1_700_000_000, 0).unwrap())
}

#[test]
fn safe_ack_seq_holds_back_until_incomplete_multichunk_lines_finish() {
    assert_eq!(safe_ack_seq(5, None, None, None), 5);
    assert_eq!(safe_ack_seq(5, Some(3), None, None), 2);
    assert_eq!(safe_ack_seq(5, Some(1), None, None), 0);
    assert_eq!(safe_ack_seq(8, Some(6), Some(4), None), 3);
    assert_eq!(safe_ack_seq(8, None, None, None), 8);
}

#[test]
fn safe_ack_seq_holds_back_across_stderr_until_unflushed_stdout_clears() {
    assert_eq!(safe_ack_seq(4, None, None, Some(4)), 3);
    assert_eq!(safe_ack_seq(5, None, None, Some(4)), 3);
    assert_eq!(safe_ack_seq(7, None, Some(6), Some(4)), 3);
    assert_eq!(safe_ack_seq(7, Some(3), None, Some(4)), 2);
    assert_eq!(safe_ack_seq(7, None, None, Some(1)), 0);
    assert_eq!(safe_ack_seq(8, None, None, None), 8);
}

#[tokio::test]
async fn deliver_turn_fails_fast_when_shim_reader_exited_while_parked() {
    let (_dir, cli, key, _spec) = fixture();
    let id = uuid::Uuid::now_v7().simple().to_string();
    let sock_dir = TempDir(PathBuf::from(format!("/tmp/akf9-{}", &id[id.len() - 8..])));
    std::fs::create_dir_all(&sock_dir.0).unwrap();
    let sock = sock_dir.0.join("exited.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let bind_token = "bind:f998-parked".to_owned();
    let server_token = bind_token.clone();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = akort_shim::proto::read_client_frame(&mut stream)
            .await
            .unwrap();
        akort_shim::proto::write_shim_frame(
            &mut stream,
            &akort_shim::ShimFrame::Welcome {
                version: akort_shim::PROTOCOL_VERSION,
                mode: akort_shim::StdioMode::Pipe,
                shim_pid: std::process::id(),
                child_pid: Some(99999),
                bind_token: server_token,
                label: "sess-f998".into(),
                acked_seq: 0,
                next_seq: 1,
                stdin_tags: Vec::new(),
                stdin_queued: Vec::new(),
                stdin_failed: Vec::new(),
                exited: Some(akort_shim::ExitStatusInfo {
                    code: Some(0),
                    signal: None,
                }),
            },
        )
        .await
        .unwrap();
        akort_shim::proto::write_shim_frame(
            &mut stream,
            &akort_shim::ShimFrame::Exited {
                seq: 1,
                exit: akort_shim::ExitStatusInfo {
                    code: Some(0),
                    signal: None,
                },
            },
        )
        .await
        .unwrap();
        // Keep the server socket open so write_client_frame still succeeds while the reader has already exited.
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let (client, _welcome) = akort_shim::client::ShimClient::connect(&sock, &bind_token)
        .await
        .unwrap();
    let session = build_shim_session(
        &key,
        1,
        "sess-f998".into(),
        "claude".into(),
        client,
        None,
        None,
        ReaderGate::Parked,
        EarlierInput::default(),
        Wiring::default(),
    );
    let SessionTransport::Shim(shim) = &session.transport else {
        panic!("expected shim transport");
    };
    let mut exited_rx = shim.exited.subscribe();
    tokio::time::timeout(
        Duration::from_secs(2),
        exited_rx.wait_for(|state| state.is_some()),
    )
    .await
    .expect("reader observed Exited")
    .unwrap();
    assert!(
        session.book.lock().closed.is_none(),
        "parked consumer has not closed TurnBook yet"
    );

    let direct_err = tokio::time::timeout(
        Duration::from_secs(2),
        shim.send_stdin("intent-direct".into(), b"hello\n".to_vec()),
    )
    .await
    .expect("send_stdin must not hang after reader exited")
    .unwrap_err();
    assert!(direct_err.unwritten, "{direct_err:?}");

    cli.sessions
        .lock()
        .insert(bind_token.clone(), session.clone());
    let launch = SessionLaunch {
        pid: None,
        start_identity: None,
        external_session_id: "sess-f998".into(),
        control_channel_uri: None,
        session_bind_token: bind_token,
        process_group_token: None,
    };
    let request = TurnRequest {
        attempt: TurnAttempt {
            intent_key: "intent-f998".into(),
            turn_id: "turn-f998".into(),
            turn_generation: 1,
        },
        thread_id: "thread-f998".into(),
        text: "hello".into(),
        replay: None,
    };
    let err = tokio::time::timeout(Duration::from_secs(2), cli.deliver_turn(&launch, &request))
        .await
        .expect("deliver_turn must fail fast instead of hanging")
        .unwrap_err();
    assert!(matches!(err, PoolError::NeverRan(_)), "{err:?}");
    server.abort();
}

#[tokio::test]
async fn in_flight_send_stdin_wakes_when_shim_reader_aborts() {
    let (_dir, _cli, key, _spec) = fixture();
    let id = uuid::Uuid::now_v7().simple().to_string();
    let sock_dir = TempDir(PathBuf::from(format!("/tmp/akf9-{}", &id[id.len() - 8..])));
    std::fs::create_dir_all(&sock_dir.0).unwrap();
    let sock = sock_dir.0.join("abort.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let bind_token = "bind:f998-abort".to_owned();
    let server_token = bind_token.clone();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = akort_shim::proto::read_client_frame(&mut stream)
            .await
            .unwrap();
        akort_shim::proto::write_shim_frame(
            &mut stream,
            &akort_shim::ShimFrame::Welcome {
                version: akort_shim::PROTOCOL_VERSION,
                mode: akort_shim::StdioMode::Pipe,
                shim_pid: std::process::id(),
                child_pid: Some(99999),
                bind_token: server_token,
                label: "sess-abort".into(),
                acked_seq: 0,
                next_seq: 1,
                stdin_tags: Vec::new(),
                stdin_queued: Vec::new(),
                stdin_failed: Vec::new(),
                exited: None,
            },
        )
        .await
        .unwrap();
        // Read the Stdin frame but deliberately never answer so the caller is parked in waiters.
        let _ = akort_shim::proto::read_client_frame(&mut stream).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let (client, _welcome) = akort_shim::client::ShimClient::connect(&sock, &bind_token)
        .await
        .unwrap();
    let session = build_shim_session(
        &key,
        1,
        "sess-abort".into(),
        "claude".into(),
        client,
        None,
        None,
        ReaderGate::Armed,
        EarlierInput::default(),
        Wiring::default(),
    );
    let SessionTransport::Shim(shim) = &session.transport else {
        panic!("expected shim transport");
    };
    let shim_for_send = shim.clone();
    let send_task = tokio::spawn(async move {
        shim_for_send
            .send_stdin("intent-inflight".into(), b"hello\n".to_vec())
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !shim
            .pending_stdin
            .lock()
            .waiters
            .contains_key("intent-inflight")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("waiter registered");

    session.abort_io_tasks();
    let err = tokio::time::timeout(Duration::from_secs(2), send_task)
        .await
        .expect("in-flight send_stdin must wake on reader abort")
        .unwrap()
        .unwrap_err();
    assert!(!err.unwritten, "{err:?}");
    assert!(shim.pending_stdin.lock().closed);
    server.abort();
}

#[test]
fn rate_limit_telemetry_reads_allowed_statuses_per_window() {
    for status in ["allowed", "allowed_warning"] {
        let five = rate_limit(json!({
            "status": status, "rateLimitType": "five_hour",
            "utilization": 0.42, "resetsAt": 1_800_000_000
        }));
        assert_eq!(five.len(), 1);
        assert_eq!(five[0].window_key, "five_hour");
        assert_eq!(five[0].used_fraction, 0.42);
        assert_eq!(
            five[0].resets_at,
            DateTime::from_timestamp(1_800_000_000, 0)
        );
        assert_eq!(
            five[0].measured_at,
            DateTime::from_timestamp(1_700_000_000, 0).unwrap()
        );
    }
    let seven = rate_limit(json!({
        "status": "allowed_warning", "rateLimitType": "seven_day_sonnet",
        "utilization": 0.9, "resetsAt": 1_800_000_000_000_i64
    }));
    assert_eq!(seven[0].window_key, "seven_day_sonnet");
    assert_eq!(seven[0].used_fraction, 0.9);
    assert_eq!(
        seven[0].resets_at,
        DateTime::from_timestamp(1_800_000_000, 0)
    );
    let overall = rate_limit(json!({
        "status": "allowed", "rateLimitType": "seven_day", "utilization": 0.1
    }));
    assert_eq!(overall[0].window_key, "seven_day");
    for kind in [
        "seven_day_",
        "seven_day_Opus",
        "seven_day_../x",
        "seven_days",
    ] {
        assert!(
            rate_limit(json!({"status": "allowed", "rateLimitType": kind, "utilization": 0.1}))
                .is_empty(),
            "{kind}"
        );
    }
}

#[test]
fn rate_limit_telemetry_rejected_without_utilization_is_full() {
    let windows = rate_limit(json!({
        "status": "rejected", "rateLimitType": "seven_day", "resetsAt": 1_800_000_000
    }));
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].used_fraction, 1.0);
}

#[test]
fn rate_limit_telemetry_derives_from_remaining_and_limit() {
    let windows = rate_limit(json!({
        "status": "allowed", "rateLimitType": "five_hour", "remaining": 25.0, "limit": 100.0
    }));
    assert_eq!(windows[0].used_fraction, 0.75);
    let zero_limit = rate_limit(json!({
        "status": "allowed", "rateLimitType": "five_hour", "remaining": 0.0, "limit": 0.0
    }));
    assert!(zero_limit.is_empty());
}

#[test]
fn rate_limit_telemetry_never_fabricates() {
    assert!(rate_limit(json!({"status": "allowed", "rateLimitType": "five_hour"})).is_empty());
    assert!(
        rate_limit(json!({"status": "allowed", "rateLimitType": "five_hour", "utilization": -0.1}))
            .is_empty()
    );
    assert!(rate_limit(json!({"status": "rejected", "rateLimitType": "overage"})).is_empty());
    assert!(rate_limit(json!({"status": "rejected"})).is_empty());
    let no_info = json!({"type": "rate_limit_event"});
    assert!(parse_rate_limit_telemetry(&no_info, Utc::now()).is_empty());
}

async fn assert_refused(cli: &ClaudeCli, key: &SessionKey, spec: &LaunchSpec, needle: &str) {
    let binding = SessionBinding::fresh(Prepared::default());
    let result = cli.spawn(key, spec, &binding).await;
    assert!(
        matches!(&result, Err(PoolError::LaunchRefused(msg)) if msg.contains(needle)),
        "{result:?}"
    );
}

#[tokio::test]
async fn live_claude_symlink_into_isolated_home_is_refused() {
    let (dir, cli, key, mut spec) = fixture();
    let user = dir.0.join("home");
    std::fs::create_dir_all(&user).unwrap();
    let home = dir.0.join("state/agent-home/a1");
    std::fs::create_dir_all(home.join("inner")).unwrap();
    std::os::unix::fs::symlink(home.join("inner"), user.join(".claude")).unwrap();
    spec.env.insert("HOME".into(), user.display().to_string());
    assert_refused(&cli, &key, &spec, "overlaps the live CLI home").await;

    std::fs::remove_file(user.join(".claude")).unwrap();
    std::os::unix::fs::symlink(&home, user.join(".claude")).unwrap();
    assert_refused(&cli, &key, &spec, "overlaps the live CLI home").await;
}

#[tokio::test]
async fn live_codex_symlink_into_claude_config_dir_is_refused() {
    let (dir, cli, key, mut spec) = fixture();
    let user = dir.0.join("home");
    std::fs::create_dir_all(&user).unwrap();
    let config_dir = dir.0.join("isolated-claude");
    std::fs::create_dir_all(config_dir.join("sub")).unwrap();
    std::os::unix::fs::symlink(config_dir.join("sub"), user.join(".codex")).unwrap();
    spec.env.insert("HOME".into(), user.display().to_string());
    spec.env.insert(
        ENV_CLAUDE_CONFIG_DIR.into(),
        config_dir.display().to_string(),
    );
    assert_refused(&cli, &key, &spec, "overlaps the live CLI home").await;
}

#[tokio::test]
async fn claude_config_dir_symlink_into_live_claude_home_is_refused() {
    let (dir, cli, key, mut spec) = fixture();
    let user = dir.0.join("home");
    let live = user.join(".claude");
    std::fs::create_dir_all(live.join("sub")).unwrap();
    let linked = dir.0.join("linked-claude");
    std::os::unix::fs::symlink(live.join("sub"), &linked).unwrap();
    spec.env.insert("HOME".into(), user.display().to_string());
    spec.env
        .insert(ENV_CLAUDE_CONFIG_DIR.into(), linked.display().to_string());
    assert_refused(&cli, &key, &spec, "is a symlink").await;
}

struct TestProxy;

impl akort_daemon_routing::routing::cliproxy::ProxyReader for TestProxy {
    fn auth_files<'a>(
        &'a self,
        _base_url: &'a str,
        _secret_ref: &'a str,
    ) -> akort_daemon_kernel::Io<
        'a,
        Result<
            Vec<akort_daemon_routing::routing::cliproxy::AuthFile>,
            akort_daemon_routing::routing::cliproxy::CliProxyError,
        >,
    > {
        Box::pin(async { Ok(Vec::new()) })
    }
}

async fn register_local_claude(state_dir: &Path, user: &Path, account_id: &str) -> PathBuf {
    std::fs::create_dir_all(state_dir).unwrap();
    let pool = akort_daemon_routing::routing::accounts::AccountPool::new(
        state_dir,
        Some(user),
        Arc::new(TestProxy),
    )
    .unwrap();
    let home = pool.prepare_local_home("claude", account_id).unwrap();
    let mut conn =
        rusqlite::Connection::open(state_dir.join(akort_daemon_kernel::storage::DATABASE_FILE))
            .unwrap();
    akort_daemon_kernel::storage::migrate_schema(&mut conn).unwrap();
    pool.register(
        &conn,
        &akort_daemon_routing::routing::accounts::NewAccount {
            account_id: account_id.into(),
            provider: "claude".into(),
            provider_account_id: format!("org-{account_id}"),
            priority: 0,
            binding: akort_daemon_routing::routing::accounts::Binding::Local {
                home_path: home.clone(),
            },
        },
        1,
    )
    .await
    .unwrap();
    home
}

#[tokio::test]
async fn relative_claude_config_dir_is_refused() {
    let (dir, cli, key, mut spec) = fixture();
    let user = dir.0.join("home");
    std::fs::create_dir_all(&user).unwrap();
    spec.env.insert("HOME".into(), user.display().to_string());
    spec.env
        .insert(ENV_CLAUDE_CONFIG_DIR.into(), "relative/claude".into());
    assert_refused(&cli, &key, &spec, "must be an absolute path").await;
}

#[tokio::test]
async fn swapped_claude_account_home_pin_is_refused() {
    let (dir, cli, key, mut spec) = fixture();
    let user = dir.0.join("home");
    std::fs::create_dir_all(&user).unwrap();
    let state_dir = dir.0.join("state");
    let home = register_local_claude(&state_dir, &user, &key.account_key).await;
    std::fs::remove_dir(&home).unwrap();
    std::fs::create_dir(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    spec.env.insert("HOME".into(), user.display().to_string());
    assert_refused(&cli, &key, &spec, "was replaced").await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn contained_claude_launch_binds_only_the_verified_account_home() {
    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = PathBuf::from(format!("/tmp/akcl-{}", &id[id.len() - 8..]));
    std::fs::create_dir_all(&root).unwrap();
    let dir = TempDir(root.clone());
    let user = dir.0.join("home");
    let worktree = dir.0.join("w");
    let state_dir = dir.0.join("s");
    let bin = worktree.join("bin");
    for path in [&user, &worktree, &state_dir, &bin] {
        std::fs::create_dir_all(path).unwrap();
    }
    let fake_claude = bin.join("claude");
    std::fs::write(
        &fake_claude,
        "#!/bin/sh\nprintf '%s\\n' \"$CLAUDE_CONFIG_DIR\" > \"$AKORT_WORKTREE/claude-env\"\nprintf ready > \"$AKORT_WORKTREE/claude.ready\"\ncat >/dev/null\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let fake_bwrap = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../daemon/daemon/tests/provider_adapters_e2e/fixtures/claude/fake-bwrap.sh");
    let cli = ClaudeCli::new(
        Arc::new(ProcfsHost),
        ClaudeConfig {
            binary: fake_claude,
            state_dir: Some(state_dir.clone()),
            containment: ContainmentPolicy::new().with_bwrap_binary(fake_bwrap),
            mcp_bridge: Some(McpBridge {
                command: "/bin/true".into(),
                args: Vec::new(),
            }),
            ..ClaudeConfig::default()
        },
    );
    let key = ts::key("a1", "claude", "acct");
    let mut spec = LaunchSpec {
        cwd: worktree.clone(),
        ..LaunchSpec::default()
    };
    let home = register_local_claude(&state_dir, &user, &key.account_key).await;
    let sock_dir =
        akort_daemon_containment::containment::ensure_agent_socket_dir(&state_dir, &key.agent_id)
            .unwrap();
    let mcp_sock = sock_dir.join(MCP_SOCKET_FILE);
    let _mcp = std::os::unix::net::UnixListener::bind(&mcp_sock).unwrap();
    spec.env.insert("HOME".into(), user.display().to_string());
    spec.env
        .insert(ENV_CLAUDE_CONFIG_DIR.into(), home.display().to_string());
    let sandbox = build_sandbox_spec(&cli.config, &key, &spec, &sock_dir, &mcp_sock, &home, None);
    assert_eq!(sandbox.rw_paths, vec![home.clone()]);
    assert!(
        !sandbox
            .rw_paths
            .iter()
            .any(|path| path.starts_with(state_dir.join("agent-home")))
    );
    assert_eq!(
        sandbox
            .extra_env
            .get(ENV_CLAUDE_CONFIG_DIR)
            .map(String::as_str),
        Some(home.to_string_lossy().as_ref())
    );
    assert!(!std::path::Path::new(&state_dir.join("agent-home")).exists());

    let spec = LaunchSpec {
        cwd: worktree.clone(),
        env: [
            ("HOME".into(), user.display().to_string()),
            (ENV_CLAUDE_CONFIG_DIR.into(), home.display().to_string()),
        ]
        .into(),
        ..LaunchSpec::default()
    };
    let ready_path = worktree.join("claude.ready");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &ready_path,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .unwrap();
    // Read-write so the pipe never reports EOF before fake claude, which runs only after bwrap renamed its argv into place, writes it.
    let mut ready = tokio::net::unix::pipe::OpenOptions::new()
        .read_write(true)
        .open_receiver(&ready_path)
        .unwrap();
    let binding = SessionBinding::fresh(Prepared::default());
    let launch = cli
        .spawn(&key, &spec, &binding)
        .await
        .expect("account home launch succeeds");
    let mut signal = [0u8; 5];
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::io::AsyncReadExt::read_exact(&mut ready, &mut signal),
    )
    .await
    .expect("fake claude started inside fake bwrap")
    .unwrap();
    assert!(launch.pid.is_some());
    assert_eq!(
        cli.containment_mode(&launch),
        Some(ContainmentMode::Contained)
    );
    let argv: Vec<String> = std::fs::read_to_string(worktree.join("bwrap.argv"))
        .expect("fake bwrap recorded argv")
        .lines()
        .map(str::to_owned)
        .collect();
    let home_str = home.to_string_lossy().into_owned();
    let binds: Vec<&String> = argv
        .windows(3)
        .filter(|w| w[0] == "--bind" && w[1] == home_str && w[2] == home_str)
        .map(|w| &w[1])
        .collect();
    assert_eq!(binds.len(), 1, "argv: {argv:?}");
    assert!(
        argv.windows(3)
            .any(|w| w[0] == "--setenv" && w[1] == ENV_CLAUDE_CONFIG_DIR && w[2] == home_str),
        "argv: {argv:?}"
    );
    let texts = [
        "--setenv",
        "CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD",
        "1",
    ];
    assert!(argv.windows(3).any(|w| w == texts), "argv: {argv:?}");
    let agent_home = state_dir.join("agent-home");
    for window in argv.windows(3) {
        if window[0] == "--bind" || window[0] == "--ro-bind" {
            for endpoint in [&window[1], &window[2]] {
                assert!(
                    !Path::new(endpoint).starts_with(&agent_home),
                    "unexpected mount of agent-home: {window:?}"
                );
            }
        }
    }
    assert!(!agent_home.exists());
    cli.terminate(&launch).await.expect("terminate launch");
    assert!(!agent_home.exists());
    let seen = std::fs::read_to_string(worktree.join("claude-env"))
        .expect("fake claude recorded CLAUDE_CONFIG_DIR");
    assert_eq!(seen.trim(), home_str);
}

#[test]
fn launch_args_suppress_competing_tools_and_writes_on_read_only_roles() {
    use akort_daemon_authz::authz::CanonicalRole;

    let config = ClaudeConfig::default();
    let bridge = McpBridge {
        command: "/opt/akort-mcp-bridge".into(),
        args: vec!["stdio".into()],
    };
    let sock_dir = Path::new("/tmp");
    let disallowed = |spec: &LaunchSpec| -> Vec<String> {
        let args = launch_args(&config, &bridge, sock_dir, spec, None, None, "sess-1");
        let pos = args
            .iter()
            .position(|arg| arg == "--disallowedTools")
            .expect("--disallowedTools present");
        args[pos + 1]
            .split(',')
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };

    for spec in [
        LaunchSpec::default(),
        LaunchSpec::default().with_role(CanonicalRole::Implementer),
        LaunchSpec::default().with_role(CanonicalRole::HighReasoningImplementer),
        LaunchSpec::default().with_role(CanonicalRole::Lead),
    ] {
        let list = disallowed(&spec);
        for blocked in [
            "Agent",
            "Task",
            "TodoWrite",
            "EnterPlanMode",
            "TeamCreate",
            "AskUserQuestion",
        ] {
            assert!(list.iter().any(|t| t == blocked), "missing {blocked}");
        }
        for kept in ["Edit", "Write", "MultiEdit", "NotebookEdit", "Bash", "Read"] {
            assert!(!list.iter().any(|t| t == kept), "unexpected {kept}");
        }
    }

    for role in [
        CanonicalRole::Researcher,
        CanonicalRole::Reviewer,
        CanonicalRole::SpecReviewer,
        CanonicalRole::Watcher,
    ] {
        let list = disallowed(&LaunchSpec::default().with_role(role));
        for blocked in [
            "Agent",
            "Task",
            "TodoWrite",
            "EnterPlanMode",
            "Edit",
            "Write",
            "MultiEdit",
            "NotebookEdit",
        ] {
            assert!(
                list.iter().any(|t| t == blocked),
                "{role:?} missing {blocked}"
            );
        }
        for kept in ["Read", "Grep", "Glob", "Bash"] {
            assert!(
                !list.iter().any(|t| t == kept),
                "{role:?} unexpectedly blocked {kept}"
            );
        }
    }
}

#[test]
fn build_sandbox_spec_grants_ro_state_file_for_folders_manifest() {
    let dir = TempDir::new("claude-manifest-sandbox");
    let manifest = dir.0.join("launch_context/folders-a1.json");
    let mut spec = LaunchSpec {
        cwd: dir.0.clone(),
        ..LaunchSpec::default()
    };
    spec.env.insert(
        ENV_FOLDERS_MANIFEST.into(),
        manifest.to_string_lossy().into_owned(),
    );
    let key = akort_daemon_kernel::test_support::key("a1", "claude", "acct");
    let sandbox = build_sandbox_spec(
        &ClaudeConfig::default(),
        &key,
        &spec,
        &dir.0.join("agent-sockets/a1"),
        &dir.0.join("agent-sockets/a1/mcp.sock"),
        &dir.0.join("agent-home/a1"),
        None,
    );
    assert_eq!(sandbox.ro_state_files, vec![manifest.clone()]);
    assert_eq!(
        sandbox
            .extra_env
            .get(ENV_FOLDERS_MANIFEST)
            .map(String::as_str),
        Some(manifest.to_string_lossy().as_ref())
    );
}
