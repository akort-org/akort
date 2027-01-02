#[cfg(target_os = "linux")]
use super::test_support::write_host_record;
use super::test_support::{accept_ws, server_frame};
use super::*;
use std::os::unix::fs::PermissionsExt;

async fn decode(bytes: Vec<u8>) -> Vec<String> {
    let mut reader = BufReader::new(std::io::Cursor::new(bytes));
    let mut texts = Vec::new();
    while let Ok(message) = ws::read_message(&mut reader, MAX_FRAME_BYTES).await {
        match message {
            ws::Message::Text(text) => texts.push(text),
            ws::Message::Ping(payload) => texts.push(format!("ping:{}", payload.len())),
            ws::Message::Close => texts.push("close".into()),
        }
    }
    texts
}

#[tokio::test]
async fn frames_round_trip_every_length_class_and_fragments() {
    let lengths = [0, 125, 126, 300, 0xFFFF, 70_000];
    let mut stream = Vec::new();
    for len in lengths {
        stream.extend(ws::client_frame(ws::OP_TEXT, "x".repeat(len).as_bytes()));
    }
    stream.extend(ws::client_frame(ws::OP_PING, b"hi"));
    let mut first = ws::client_frame(ws::OP_TEXT, b"frag");
    first[0] &= 0x7F;
    stream.extend(first);
    stream.extend(ws::client_frame(ws::OP_PONG, b""));
    stream.extend(ws::client_frame(ws::OP_CONTINUATION, b"mented"));
    stream.extend(ws::client_frame(ws::OP_CLOSE, b""));
    let mut expected: Vec<String> = lengths.iter().map(|len| "x".repeat(*len)).collect();
    expected.extend(["ping:2".into(), "fragmented".into(), "close".into()]);
    assert_eq!(decode(stream).await, expected);
}

pub(super) struct FixedHost(pub(super) Liveness);

impl ProcessHost for FixedHost {
    fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
        self.0
    }
}

#[derive(Default)]
struct Settles(Mutex<Vec<TurnOutcome>>, Mutex<Vec<String>>);

impl TurnObserver for Settles {
    fn on_usage<'a>(&'a self, _: &'a str, _: UsageSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _: &'a str, _: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_text<'a>(&'a self, _: &'a str, _: &'a TurnAttempt, delta: &'a str) -> Io<'a, ()> {
        Box::pin(async move { self.1.lock().push(delta.to_owned()) })
    }

    fn on_turn_settled<'a>(
        &'a self,
        _: &'a str,
        _: &'a TurnAttempt,
        outcome: TurnOutcome,
    ) -> Io<'a, ()> {
        Box::pin(async move { self.0.lock().push(outcome) })
    }
}

/// Runs a pump over one claimed turn and a closure, returning what it reported.
async fn settles_after_close(liveness: Liveness, remote: bool) -> Vec<TurnOutcome> {
    let key = SessionKey {
        agent_id: "agent".into(),
        harness_key: "codex".into(),
        provider_key: "openai".into(),
        account_key: "acct".into(),
    };
    let core = Arc::new(Core {
        agent_id: key.agent_id.clone(),
        identity: key.sample_session(1),
        model: Mutex::new(String::new()),
        counted_total: Mutex::new(0),
        orphan_bytes_max: 1024,
        host: Some(HostProof {
            host: Arc::new(FixedHost(liveness)),
            pid: std::process::id(),
            start_identity: "test".into(),
            grace: Duration::from_millis(50),
        }),
        thread_id: "thread".into(),
        book: Mutex::new(Book::default()),
        own_turns: Arc::default(),
    });
    let inbox = Inbox::new(Arc::new(Notify::new()));
    let attempt = TurnAttempt {
        intent_key: "intent".into(),
        turn_id: "turn".into(),
        turn_generation: 1,
    };
    inbox.control(Inbound::Claim("t1".into(), attempt, ClaimOrigin::Delivered));
    inbox.control(Inbound::Closed {
        reason: "closed".into(),
        remote,
    });
    let settles = Arc::new(Settles::default());
    pump(core, inbox, Some(settles.clone())).await;
    settles.0.lock().clone()
}

#[tokio::test]
async fn a_closed_stream_ends_turns_only_when_the_host_is_seen_gone() {
    assert_eq!(
        settles_after_close(Liveness::Exited, true).await,
        [TurnOutcome::Failed("closed".into())]
    );
    assert_eq!(
        settles_after_close(Liveness::Reused, true).await,
        [TurnOutcome::Failed("closed".into())]
    );
    for liveness in [Liveness::Alive, Liveness::Unknown] {
        assert!(
            settles_after_close(liveness, true).await.is_empty(),
            "{liveness:?}: a live or unproven host may still run the turn"
        );
    }
    assert!(
        settles_after_close(Liveness::Exited, false)
            .await
            .is_empty(),
        "a local unsubscribe never ends a turn"
    );
}

fn scratch_socket(label: &str) -> PathBuf {
    PathBuf::from(format!(
        "/tmp/akx-{label}-{}.sock",
        &uuid::Uuid::now_v7().simple().to_string()[20..]
    ))
}

#[tokio::test]
async fn a_halt_ends_a_write_blocked_on_a_peer_that_stopped_reading() {
    let path = scratch_socket("halt-write");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let (started, started_rx) = oneshot::channel();
    let (release, release_rx) = oneshot::channel::<()>();
    let peer = tokio::spawn(async move {
        let (mut reader, _write) = accept_ws(&listener).await;
        // The first byte of the big frame proves the client's write is under way; then the peer stops reading.
        reader.read_u8().await.unwrap();
        let _ = started.send(());
        let _ = release_rx.await;
        let mut sink = [0u8; 64 * 1024];
        loop {
            match reader.read(&mut sink).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    });
    let ingress = Ingress {
        soft: 8 * 1024,
        spill: 32 * 1024,
    };
    let conn = Conn::open(&path, Duration::from_secs(5), ingress)
        .await
        .unwrap();
    conn.send(&json!({ "blob": "x".repeat(16 * 1024 * 1024) }));
    started_rx.await.unwrap();

    conn.close("codex event ingress exceeded its bound");
    let writer = conn.tasks.lock().remove(0);
    tokio::time::timeout(Duration::from_secs(5), writer)
        .await
        .expect("the blocked write ended with the connection")
        .unwrap();
    let _ = release.send(());
    tokio::time::timeout(Duration::from_secs(10), peer)
        .await
        .expect("the peer saw the connection close")
        .unwrap();
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn fragments_count_against_the_message_bound() {
    let fragments = |total_fin: bool| {
        let mut stream = Vec::new();
        let mut first = ws::client_frame(ws::OP_TEXT, &[b'a'; 10]);
        first[0] &= 0x7F;
        stream.extend(first);
        let mut middle = ws::client_frame(ws::OP_CONTINUATION, &[b'b'; 10]);
        middle[0] &= 0x7F;
        stream.extend(middle);
        let mut last = ws::client_frame(ws::OP_CONTINUATION, &[b'c'; 10]);
        if !total_fin {
            last[0] &= 0x7F;
        }
        stream.extend(last);
        stream
    };
    let read = |limit: u64| async move {
        let mut reader = BufReader::new(std::io::Cursor::new(fragments(true)));
        ws::read_message(&mut reader, limit).await
    };
    assert!(matches!(read(30).await, Ok(ws::Message::Text(text)) if text.len() == 30));
    assert!(
        read(29).await.is_err(),
        "30 reassembled bytes pass a 29 byte bound"
    );
}

#[tokio::test]
async fn a_peer_sees_the_connection_end_once_the_spill_bound_is_passed() {
    let path = scratch_socket("spill");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let peer = tokio::spawn(async move {
        let (mut reader, mut write) = accept_ws(&listener).await;
        let delta = json!({ "method": "item/agentMessage/delta", "params": {
            "threadId": "t", "turnId": "t1", "delta": "x".repeat(4096) } });
        for _ in 0..256 {
            if write
                .write_all(&server_frame(&delta.to_string()))
                .await
                .is_err()
            {
                break;
            }
        }
        let mut buf = [0u8; 256];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    });
    let ingress = Ingress {
        soft: 8 * 1024,
        spill: 32 * 1024,
    };
    let conn = Conn::open(&path, Duration::from_secs(5), ingress)
        .await
        .unwrap();
    let inbox = Inbox::new(conn.space.clone());
    assert!(conn.route("t", inbox));
    let pending = conn.request("noop", json!({})).await;
    assert!(matches!(pending, Err(RpcError::Lost(_))), "{pending:?}");
    assert!(!conn.is_open());
    tokio::time::timeout(Duration::from_secs(10), peer)
        .await
        .expect("the peer saw both socket halves close")
        .unwrap();
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn unclaimed_turn_events_are_held_only_up_to_their_byte_bound() {
    let core = Arc::new(Core {
        agent_id: "agent".into(),
        identity: SessionKey {
            agent_id: "agent".into(),
            harness_key: "codex".into(),
            provider_key: "openai".into(),
            account_key: "acct".into(),
        }
        .sample_session(1),
        model: Mutex::new(String::new()),
        counted_total: Mutex::new(0),
        orphan_bytes_max: 1024,
        host: None,
        thread_id: "thread".into(),
        book: Mutex::new(Book::default()),
        own_turns: Arc::default(),
    });
    let inbox = Inbox::new(Arc::new(Notify::new()));
    let delta = |text: &str| {
        json!({ "method": "item/agentMessage/delta",
            "params": { "threadId": "t", "turnId": "t1", "delta": text } })
    };
    for index in 0..5 {
        inbox.control(Inbound::Event(delta(&index.to_string()), 500));
    }
    let attempt = TurnAttempt {
        intent_key: "intent".into(),
        turn_id: "turn".into(),
        turn_generation: 1,
    };
    inbox.control(Inbound::Claim("t1".into(), attempt, ClaimOrigin::Delivered));
    inbox.control(Inbound::Closed {
        reason: "done".into(),
        remote: false,
    });
    let seen = Arc::new(Settles::default());
    pump(core, inbox, Some(seen.clone())).await;
    assert_eq!(
        *seen.1.lock(),
        ["3", "4"],
        "only the newest 1024 bytes were kept"
    );
}

#[test]
fn agent_versions_parse_from_the_user_agent() {
    assert_eq!(
        agent_version("codex_cli_rs/0.177.3 (Arch Linux; x86_64) tty"),
        Some((0, 177, 3))
    );
    assert_eq!(agent_version("mock-codex/0"), Some((0, 0, 0)));
    assert_eq!(agent_version("x/1.2.3-alpha.1"), Some((1, 2, 3)));
    assert_eq!(agent_version("Codex Desktop"), None);
    assert!((0, 177, 3) < (0, 178, 0) && (0, 177, 3) < (1, 0, 0));
}

#[test]
fn retry_hints_read_the_wait_after_in() {
    let hour = 3_600_000;
    assert_eq!(
        retry_hint("Try again in 2 days 3 hours 5 minutes."),
        Some(48 * hour + 3 * hour + 5 * 60_000)
    );
    assert_eq!(retry_hint("Please try again in 20s."), Some(20_000));
    assert_eq!(retry_hint("try again in 1h 5m"), Some(hour + 300_000));
    assert_eq!(retry_hint("Try again at 5:00 PM."), None);
    assert_eq!(
        retry_hint("Try again in 99999999999999999999 days."),
        Some(akort_providers::descriptor::UNUSABLE_RETRY_AFTER_MS),
        "an oversized wait is unusable, never absent"
    );
    assert_eq!(retry_hint("You've hit your usage limit."), None);
}

#[test]
fn provider_errors_classify_through_the_shared_classifier() {
    use akort_proto::v1::ErrorClass;
    let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
    let signal = |info: Value, message: &str| {
        provider_signal(&json!({ "message": message, "codexErrorInfo": info }), now)
    };
    let classed =
        |signal: Option<ProviderSignal>| signal.map(|s| akort_providers::descriptor::classify(&s));

    let weekly = signal(
        json!("usageLimitExceeded"),
        "You've hit your usage limit. Try again in 2 days 3 hours.",
    )
    .unwrap();
    assert_eq!(weekly.retry_after_ms, Some(51 * 3_600_000));
    assert_eq!(weekly.resets_at, Some(now + chrono::Duration::hours(51)));
    assert_eq!(
        akort_providers::descriptor::classify(&weekly),
        ErrorClass::MacroQuotaExhausted
    );
    let rate = signal(json!("rateLimitExceeded"), "Retry in 20s").unwrap();
    assert_eq!(rate.retry_after_ms, Some(20_000));
    assert_eq!(
        akort_providers::descriptor::classify(&rate),
        ErrorClass::MicroRateLimit
    );
    assert_eq!(
        classed(signal(json!("unauthorized"), "bad key")),
        Some(ErrorClass::FatalConfig)
    );
    assert_eq!(
        classed(signal(json!("serverOverloaded"), "busy")),
        Some(ErrorClass::ProviderOutage)
    );
    assert_eq!(
        classed(signal(
            json!({ "httpConnectionFailed": { "httpStatusCode": null } }),
            "no route"
        )),
        Some(ErrorClass::TransientNetwork)
    );
    assert_eq!(
        classed(signal(
            json!({ "responseStreamDisconnected": { "httpStatusCode": 503 } }),
            "stream cut"
        )),
        Some(ErrorClass::ProviderOutage)
    );
    for not_the_provider in [
        "badRequest",
        "contextWindowExceeded",
        "sandboxError",
        "other",
    ] {
        assert_eq!(signal(json!(not_the_provider), "x"), None);
    }
    let completed = json!({ "status": "completed" });
    assert_eq!(turn_signal(&completed), None);
}

#[test]
fn uris_and_record_names_stay_in_their_directory() {
    assert_eq!(
        socket_path("unix:///run/akort/codex/i/app.sock"),
        Some(PathBuf::from("/run/akort/codex/i/app.sock"))
    );
    let id = "0190abcd-0000-7000-8000-0123456789ab";
    let socket = Path::new("/s/agent-home/a/cx/0123456789ab/app.sock");
    assert_eq!(
        HostAddress::parse(&host_uri(socket, id)),
        Some(HostAddress {
            socket: socket.to_path_buf(),
            instance_id: id.into(),
        })
    );
    for forged in [
        "unix:///s/agent-home/a/cx/0123456789ab/app.sock",
        "unix:///s/agent-home/a/cx/0123456789ab/app.sock#0190-other",
        "unix:///s/agent-home/a/xx/0123456789ab/app.sock#0190abcd-0000-7000-8000-0123456789ab",
        "unix:///s/agent-home/a/cx/../0123456789ab/app.sock#x-0123456789ab",
        "unix:///s/agent-home/a/cx/0123456789ab/other.sock#x-0123456789ab",
        "unix:///s/agent-home/a/cx/0123456789ab/app.sock#../0123456789ab",
    ] {
        assert_eq!(HostAddress::parse(forged), None, "{forged}");
    }
    assert_eq!(socket_path("unix://relative.sock"), None);
    assert_eq!(socket_path("ws://127.0.0.1:1"), None);
    assert_eq!(binding_file("bind:../x/y"), "bind____x_y.json");
    assert_eq!(
        changed_lines("--- a\n+++ b\n@@\n-old\n+new\n+more\n ctx\n"),
        3
    );
}

/// Home-pin tests drive a fake host that writes outside any sandbox, so they run it under the explicit override.
pub(super) fn uncontained() -> ContainmentPolicy {
    ContainmentPolicy::new()
        .with_bwrap_binary("/nonexistent/bwrap")
        .with_allow_uncontained_local_workers(true)
}

pub(super) fn agent_instance(daemon_state: &Path, agent_id: &str, id: &str) -> PathBuf {
    std::fs::create_dir_all(daemon_state).unwrap();
    ensure_agent_home_dir(daemon_state, agent_id)
        .unwrap()
        .join(HOSTS_DIR)
        .join(id)
}

/// A contained host `id` of `agent_id`: its socket dir in the agent's home, its records in `launcher`'s state dir.
pub(super) fn contained_instance(
    launcher: &CodexLauncher,
    agent_id: &str,
    id: &str,
) -> (HostDirs, String) {
    let socket_dir = agent_instance(&launcher.config.daemon_state(), agent_id, id);
    std::fs::create_dir_all(&socket_dir).unwrap();
    let uri = host_uri(&socket_dir.join(SOCKET_FILE), id);
    (launcher.locate(&uri).unwrap(), uri)
}

#[cfg(target_os = "linux")]
pub(super) fn fallback_home(launcher: &CodexLauncher, dirs: &HostDirs) -> PathBuf {
    let home = launcher
        .resolve_and_verify_account_home(
            "acct",
            &host_slot("acct", "a1"),
            None,
            Some(dirs.address.socket_dir()),
        )
        .unwrap()
        .expect("fallback home");
    std::fs::create_dir_all(&home).unwrap();
    home
}

/// A contained host of `a1` recorded with another `CODEX_HOME` than its account resolves to now.
#[cfg(target_os = "linux")]
pub(super) fn moved_home_host(app: &CodexAppServer, pid: u32) -> (HostDirs, String) {
    let launcher = app.supervisor.launcher();
    let (dirs, uri) = contained_instance(launcher, "a1", "i");
    let moved = fallback_home(launcher, &dirs).with_file_name("moved.home");
    std::fs::create_dir_all(&moved).unwrap();
    write_host_record(&dirs, pid, &moved, "a1");
    let refused = launcher.verify_reattach_dir(&dirs, None);
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains("CODEX_HOME")),
        "{refused:?}"
    );
    (dirs, uri)
}

pub(super) fn worktree_spec(root: &Path, env: BTreeMap<String, String>) -> LaunchSpec {
    let cwd = root.join("wt");
    std::fs::create_dir_all(&cwd).unwrap();
    LaunchSpec {
        cwd,
        env,
        ..LaunchSpec::default()
    }
}

pub(super) fn codex_fixture(
    dir: &akort_daemon_kernel::test_support::TempDir,
    env: impl IntoIterator<Item = (&'static str, String)>,
) -> (CodexAppServer, CodexConfig) {
    let mut config = CodexConfig {
        binary: PathBuf::from("/bin/true"),
        state_dir: dir.0.join("codex-state"),
        env: BTreeMap::new(),
        ..CodexConfig::default()
    };
    config
        .env
        .extend(env.into_iter().map(|(key, value)| (key.to_owned(), value)));
    let app = CodexAppServer::new(Arc::new(ProcfsHost), config.clone());
    (app, config)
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

pub(super) async fn register_local_codex(
    state_dir: &Path,
    user: &Path,
    account_id: &str,
) -> PathBuf {
    std::fs::create_dir_all(state_dir).unwrap();
    let pool = akort_daemon_routing::routing::accounts::AccountPool::new(
        state_dir,
        Some(user),
        Arc::new(TestProxy),
    )
    .unwrap();
    let home = pool.prepare_local_home("codex", account_id).unwrap();
    let mut conn =
        rusqlite::Connection::open(state_dir.join(akort_daemon_kernel::storage::DATABASE_FILE))
            .unwrap();
    akort_daemon_kernel::storage::migrate_schema(&mut conn).unwrap();
    pool.register(
        &conn,
        &akort_daemon_routing::routing::accounts::NewAccount {
            account_id: account_id.into(),
            provider: "codex".into(),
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
async fn prepare_refuses_live_codex_symlink_into_codex_home() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("codex-home");
    let user = dir.0.join("home");
    std::fs::create_dir_all(&user).unwrap();
    let config_home = dir.0.join("codex-isolated");
    std::fs::create_dir_all(config_home.join("sub")).unwrap();
    std::os::unix::fs::symlink(config_home.join("sub"), user.join(".codex")).unwrap();
    let (app, _config) = codex_fixture(&dir, [("HOME", user.display().to_string())]);
    let key = akort_daemon_kernel::test_support::key("a1", "codex", "acct");
    let spec = LaunchSpec {
        env: [
            ("HOME".into(), user.display().to_string()),
            ("CODEX_HOME".into(), config_home.display().to_string()),
        ]
        .into(),
        ..LaunchSpec::default()
    };
    let refused = app.prepare(&key, &spec).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(msg)) if msg.contains("codex:")),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_live_pin_blocks_a_new_host_until_its_pid_is_proven_exited() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("codex-pin");
    let pinned = PinnedHome::Live {
        home: dir.0.join("home-a"),
        pid: 4242,
        start_identity: "start-a".into(),
    };
    for liveness in [Liveness::Alive, Liveness::Unknown] {
        let launcher = CodexLauncher {
            config: CodexConfig {
                binary: PathBuf::from("/bin/true"),
                state_dir: dir.0.join("state"),
                ..CodexConfig::default()
            },
            host: Arc::new(FixedHost(liveness)),
            account_homes: Mutex::new(HashMap::from([("acct".into(), pinned.clone())])),
            contexts: Mutex::new(HashMap::new()),
        };
        let refused = launcher.start("acct", "inst").await;
        assert!(
            matches!(&refused, Err(PoolError::Launch(msg)) if msg.contains("live-pinned")),
            "{liveness:?}: {:?}",
            refused.err()
        );
        assert_eq!(launcher.account_homes.lock().get("acct"), Some(&pinned));
        assert!(!dir.0.join("state/inst").exists(), "{liveness:?}");
    }
    let launcher = CodexLauncher {
        config: CodexConfig::default(),
        host: Arc::new(FixedHost(Liveness::Exited)),
        account_homes: Mutex::new(HashMap::from([("acct".into(), pinned)])),
        contexts: Mutex::new(HashMap::new()),
    };
    let mut homes = launcher.account_homes.lock();
    assert!(launcher.refuse_live_pin(&mut homes, "acct").is_ok());
    assert_eq!(
        homes.get("acct"),
        Some(&PinnedHome::Prepared(dir.0.join("home-a")))
    );
}

#[tokio::test]
async fn codex_launcher_start_refuses_live_claude_symlink_into_instance_dir() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("codex-home");
    let user = dir.0.join("home");
    std::fs::create_dir_all(&user).unwrap();
    let state_dir = dir.0.join("codex-state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let instance = agent_instance(&state_dir, "a1", "inst");
    std::fs::create_dir_all(instance.join("sub")).unwrap();
    std::os::unix::fs::symlink(instance.join("sub"), user.join(".claude")).unwrap();
    let launcher = CodexLauncher::new(
        CodexConfig {
            binary: PathBuf::from("/bin/true"),
            state_dir,
            env: [("HOME".into(), user.display().to_string())].into(),
            containment: uncontained(),
            ..CodexConfig::default()
        },
        Arc::new(ProcfsHost),
    );
    let key = akort_daemon_kernel::test_support::key("a1", "codex", "acct");
    let slot = host_slot("acct", "a1");
    let context = launcher
        .host_context(&key, &worktree_spec(&dir.0, BTreeMap::new()))
        .unwrap();
    launcher.contexts.lock().insert(slot.clone(), context);
    let refused = launcher.start(&slot, "inst").await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(msg)) if msg.contains("codex:")),
        "{:?}",
        refused.err()
    );
}

#[tokio::test]
async fn codex_home_symlink_into_live_codex_home_is_refused() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("codex-home");
    let user = dir.0.join("home");
    let live = user.join(".codex");
    std::fs::create_dir_all(live.join("sub")).unwrap();
    let isolated = dir.0.join("isolated");
    std::fs::create_dir_all(&isolated).unwrap();
    let linked = dir.0.join("linked");
    std::os::unix::fs::symlink(live.join("sub"), &linked).unwrap();
    let config = CodexConfig {
        state_dir: isolated.clone(),
        ..CodexConfig::default()
    };
    let launcher = CodexLauncher::new(config, Arc::new(ProcfsHost));
    let applied = launcher.resolve_and_verify_account_home(
        "acct",
        "acct",
        Some(&BTreeMap::from([
            ("HOME".into(), user.display().to_string()),
            (ENV_CODEX_HOME.into(), live.display().to_string()),
        ])),
        None,
    );
    assert!(
        matches!(&applied, Err(PoolError::LaunchRefused(msg)) if msg.contains("codex:")),
        "{applied:?}"
    );
    let linked_env = launcher.resolve_and_verify_account_home(
        "acct",
        "acct",
        Some(&BTreeMap::from([
            ("HOME".into(), user.display().to_string()),
            (ENV_CODEX_HOME.into(), linked.display().to_string()),
        ])),
        None,
    );
    assert!(
        matches!(&linked_env, Err(PoolError::LaunchRefused(msg)) if msg.contains("is a symlink")),
        "{linked_env:?}"
    );
}

#[tokio::test]
async fn production_layout_resolves_local_codex_account_home() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("codex-home");
    let user = dir.0.join("home");
    std::fs::create_dir_all(&user).unwrap();
    let state_dir = dir.0.join("state");
    let home = register_local_codex(&state_dir, &user, "acct").await;
    let launcher = CodexLauncher::new(
        CodexConfig {
            binary: PathBuf::from("/bin/true"),
            state_dir: state_dir.join("codex"),
            env: [("HOME".into(), user.display().to_string())].into(),
            ..CodexConfig::default()
        },
        Arc::new(ProcfsHost),
    );
    let resolved = launcher
        .resolve_and_verify_account_home(
            "acct",
            "acct",
            Some(&BTreeMap::from([(
                "HOME".into(),
                user.display().to_string(),
            )])),
            None,
        )
        .unwrap();
    assert_eq!(resolved, Some(home));
}

#[tokio::test]
async fn production_layout_refuses_live_codex_symlink_into_registered_account_home() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("codex-home");
    let user = dir.0.join("home");
    std::fs::create_dir_all(&user).unwrap();
    let state_dir = dir.0.join("state");
    let home = register_local_codex(&state_dir, &user, "acct").await;
    std::os::unix::fs::symlink(&home, user.join(".codex")).unwrap();
    let app = CodexAppServer::new(
        Arc::new(ProcfsHost),
        CodexConfig {
            binary: PathBuf::from("/bin/true"),
            state_dir: state_dir.join("codex"),
            env: [("HOME".into(), user.display().to_string())].into(),
            ..CodexConfig::default()
        },
    );
    let key = akort_daemon_kernel::test_support::key("a1", "codex", "acct");
    let spec = LaunchSpec {
        env: [("HOME".into(), user.display().to_string())].into(),
        ..LaunchSpec::default()
    };
    let refused = app.prepare(&key, &spec).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(msg)) if msg.contains("codex:")),
        "{refused:?}"
    );
}

#[tokio::test]
async fn production_layout_refuses_swapped_codex_account_home_pin() {
    let dir = akort_daemon_kernel::test_support::TempDir::new("codex-home");
    let user = dir.0.join("home");
    std::fs::create_dir_all(&user).unwrap();
    let state_dir = dir.0.join("state");
    let home = register_local_codex(&state_dir, &user, "acct").await;
    std::fs::remove_dir(&home).unwrap();
    std::fs::create_dir(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    let app = CodexAppServer::new(
        Arc::new(ProcfsHost),
        CodexConfig {
            binary: PathBuf::from("/bin/true"),
            state_dir: state_dir.join("codex"),
            env: [("HOME".into(), user.display().to_string())].into(),
            ..CodexConfig::default()
        },
    );
    let key = akort_daemon_kernel::test_support::key("a1", "codex", "acct");
    let spec = LaunchSpec {
        env: [("HOME".into(), user.display().to_string())].into(),
        ..LaunchSpec::default()
    };
    let refused = app.prepare(&key, &spec).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(msg)) if msg.contains("was replaced")),
        "{refused:?}"
    );
}
