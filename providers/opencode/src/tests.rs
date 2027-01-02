use super::*;

#[test]
fn host_uri_round_trips_and_rejects_foreign_shapes() {
    assert_eq!(
        parse_host_uri("http://127.0.0.1:4096#0190-ab"),
        Some((
            Endpoint::Tcp("http://127.0.0.1:4096".into()),
            "0190-ab".into()
        ))
    );
    let sock = PathBuf::from(format!(
        "/state/agent-home/a/oc/{}/control.sock",
        instance_dir_name("0190-ab")
    ));
    let uri = Endpoint::Unix(sock.clone()).uri("0190-ab");
    assert_eq!(
        parse_host_uri(&uri),
        Some((Endpoint::Unix(sock), "0190-ab".into()))
    );
    for bad in [
        "unix:///state/agent-home/a/oc/0123456789ab/control.sock#0190-ab".to_owned(),
        uri.replace("/oc/", "/xx/"),
        uri.replace("control.sock", "other.sock"),
        uri.replace("/state/", "/state/../"),
        uri.replace("unix:///", "unix://"),
    ] {
        assert_eq!(parse_host_uri(&bad), None, "{bad}");
    }
    for bad in [
        "http://127.0.0.1:4096",
        "http://127.0.0.1:4096#",
        "http://example.com:4096#x",
        "https://127.0.0.1:4096#x",
        "http://127.0.0.1:4096#../etc",
        "uds:///run/x.sock#x",
    ] {
        assert_eq!(parse_host_uri(bad), None, "{bad}");
    }
}

#[test]
fn ids_are_deterministic_prefixed_and_distinct() {
    let a = SessionBinding {
        resume_attempt_id: "a".into(),
        session_gen: 1,
        session_bind_token: "bind:1".into(),
        control_channel_uri: None,
    };
    let b = SessionBinding {
        session_bind_token: "bind:2".into(),
        ..a.clone()
    };
    assert_eq!(session_id_for(&a), session_id_for(&a.clone()));
    assert_ne!(session_id_for(&a), session_id_for(&b));
    assert!(session_id_for(&a).starts_with("ses_"));
    let m = message_id_for("ses_1", "intent");
    assert!(m.starts_with("msg_"));
    assert_eq!(m, message_id_for("ses_1", "intent"));
    assert_ne!(m, message_id_for("ses_2", "intent"));
}

/// A backend whose host liveness is unprovable: `is_alive` is false, yet stop cannot prove exit.
#[derive(Default)]
struct UnprovableBackend(std::sync::atomic::AtomicU32);

impl ServeBackend for UnprovableBackend {
    fn start<'a>(
        &'a self,
        _: &'a Path,
        _: u16,
        _: &'a str,
        _: &'a BTreeMap<String, String>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async { Err(PoolError::Launch("unused".into())) })
    }

    fn identify(&self, _: u32) -> Option<HostPid> {
        None
    }

    fn is_alive(&self, _: &HostPid) -> bool {
        false
    }

    fn liveness(&self, _: &HostPid) -> Liveness {
        Liveness::Unknown
    }

    fn stop<'a>(&'a self, _: &'a HostPid) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(PoolError::Unverified("liveness unknown".into()))
        })
    }
}

#[tokio::test]
async fn stop_never_assumes_exit_when_liveness_is_unprovable() {
    let dir = std::env::temp_dir().join(format!("akort-opencode-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let backend = Arc::new(UnprovableBackend::default());
    let launcher = OpenCodeLauncher::new(OpenCodeConfig::default(), backend.clone());
    let handle = Arc::new(
        launcher
            .host(
                Endpoint::Tcp("http://127.0.0.1:1".into()),
                dir.clone(),
                "pw",
            )
            .unwrap(),
    );
    assert!(!launcher.is_alive(&handle));
    assert!(matches!(
        launcher.stop(&handle).await,
        Err(PoolError::Unverified(_))
    ));
    assert_eq!(backend.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(dir.exists(), "an unproven host keeps its instance dir");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A contained host that is not seen alive; `exits` is whether its stop proves it gone.
struct SilentBackend {
    exits: bool,
}

impl ServeBackend for SilentBackend {
    fn start<'a>(
        &'a self,
        _: &'a Path,
        _: u16,
        _: &'a str,
        _: &'a BTreeMap<String, String>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async { Err(PoolError::Launch("unused".into())) })
    }

    fn uses_contained_launch(&self) -> bool {
        true
    }

    fn start_for_agent<'a>(
        &'a self,
        serve: &'a AgentServe<'a>,
    ) -> Io<'a, Result<ServeListener, PoolError>> {
        let control_sock = serve.workdir.join("sock").join(CONTROL_SOCKET_FILE);
        Box::pin(async {
            Ok(ServeListener::Unix {
                control_sock,
                pid: HostPid {
                    pid: 4242,
                    start_identity: "boot:1".into(),
                },
            })
        })
    }

    fn identify(&self, _: u32) -> Option<HostPid> {
        None
    }

    fn is_alive(&self, _: &HostPid) -> bool {
        false
    }

    fn liveness(&self, _: &HostPid) -> Liveness {
        match self.exits {
            true => Liveness::Exited,
            false => Liveness::Unknown,
        }
    }

    fn stop<'a>(&'a self, _: &'a HostPid) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async {
            match self.exits {
                true => Ok(()),
                false => Err(PoolError::Unverified("liveness unknown".into())),
            }
        })
    }
}

#[tokio::test]
async fn a_host_that_never_got_ready_is_over_only_once_its_exit_is_proven() {
    let stray = PoolError::MayStillRun(Some(StrayProcess {
        pid: 4242,
        start_identity: "boot:1".into(),
    }));
    let gone = PoolError::NeverRan(NotRun::NotReady("opencode"));
    for (exits, expected) in [(false, stray), (true, gone)] {
        let state_dir =
            std::env::temp_dir().join(format!("akort-opencode-{}", uuid::Uuid::now_v7()));
        let config = OpenCodeConfig {
            state_dir: state_dir.clone(),
            ..OpenCodeConfig::default()
        };
        let launcher = OpenCodeLauncher::new(config, Arc::new(SilentBackend { exits }));
        let runtime_home = state_dir.join("home");
        create_private_dir(&runtime_home).unwrap();
        let agent = AgentHost {
            account_key: "acct".into(),
            agent_id: "agent".into(),
            worktree: state_dir.clone(),
            runtime_home,
            account_home: None,
            mcp_endpoint: None,
            role: None,
            folder_env: BTreeMap::new(),
            checkout_dirs: Vec::new(),
            start: HostStart::shared(None, false),
        };
        let failed = launcher.start_contained(&agent, "instance").await.err();
        assert_eq!(failed, Some(expected));
        assert_eq!(
            state_dir.join("instance").exists(),
            !exits,
            "a host that may run keeps its records"
        );
        let _ = std::fs::remove_dir_all(&state_dir);
    }
}

#[test]
fn a_launch_refusal_names_the_status_and_never_the_body() {
    let reply = HttpReply {
        status: StatusCode::BAD_REQUEST,
        body: Bytes::from_static(b"bad key sk-secret"),
    };
    assert_eq!(
        reply.launch_ok("create session"),
        Err(PoolError::LaunchRefused(
            "create session: HTTP 400 Bad Request".into()
        ))
    );
    let reply = HttpReply {
        status: StatusCode::BAD_GATEWAY,
        body: Bytes::from_static(b"bad key sk-secret"),
    };
    assert_eq!(
        reply.launch_ok("list agents"),
        Err(PoolError::Launch(
            "list agents: HTTP 502 Bad Gateway".into()
        ))
    );
}

#[tokio::test]
async fn a_missing_binary_refuses_the_launch_permanently() {
    let state_dir = std::env::temp_dir().join(format!("akort-opencode-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(state_dir.join("ws")).unwrap();
    let adapter = OpenCodeServe::new(
        Arc::new(ProcfsHost),
        OpenCodeConfig {
            binary: state_dir.join("no-such-opencode"),
            state_dir: state_dir.clone(),
            ..OpenCodeConfig::default()
        },
    );
    let key = SessionKey {
        agent_id: "agent".into(),
        harness_key: "opencode".into(),
        provider_key: "opencode".into(),
        account_key: "acct".into(),
    };
    let spec = LaunchSpec {
        cwd: state_dir.join("ws"),
        ..LaunchSpec::default()
    };
    let refused = adapter.prepare(&key, &spec).await;
    let _ = std::fs::remove_dir_all(&state_dir);
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(message)) if message.contains("spawning")),
        "{refused:?}"
    );
}

#[test]
fn launch_io_errors_split_refusals_from_transient_failures() {
    use std::io::{Error, ErrorKind};
    for kind in [ErrorKind::NotFound, ErrorKind::PermissionDenied] {
        assert!(matches!(
            launch_io_error("x".into(), &Error::from(kind)),
            PoolError::LaunchRefused(_)
        ));
    }
    assert!(matches!(
        launch_io_error("x".into(), &Error::from(ErrorKind::Interrupted)),
        PoolError::Launch(_)
    ));
}

#[test]
fn rpc_client_errors_refuse_but_server_and_throttle_errors_stay_transient() {
    let reply = |status| HttpReply {
        status,
        body: Bytes::from_static(b"{}"),
    };
    assert!(matches!(
        reply(StatusCode::BAD_REQUEST).launch_ok("create"),
        Err(PoolError::LaunchRefused(_))
    ));
    assert!(matches!(
        reply(StatusCode::BAD_GATEWAY).launch_ok("create"),
        Err(PoolError::Launch(_))
    ));
    assert!(matches!(
        reply(StatusCode::BAD_REQUEST).turn_ok("prompt"),
        Err(PoolError::TurnRejected(_))
    ));
    for status in [
        StatusCode::BAD_GATEWAY,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::REQUEST_TIMEOUT,
    ] {
        assert!(matches!(
            reply(status).turn_ok("prompt"),
            Err(PoolError::Launch(_))
        ));
    }
}

#[test]
fn sse_decoder_handles_split_chunks_and_comments() {
    let mut sse = SseDecoder::default();
    assert!(sse.push(b"data: {\"a\"").is_empty());
    assert_eq!(sse.push(b":1}\r\n\r\n: heartbeat\n\n"), vec!["{\"a\":1}"]);
}

fn slot_with_active(message_id: &str) -> SessionSlot {
    let host = Arc::new(HostInstance {
        control_channel_uri: "http://127.0.0.1:1#x".into(),
        handle: Arc::new(OpenCodeHost {
            endpoint: Endpoint::Tcp("http://127.0.0.1:1".into()),
            authorization: HeaderValue::from_static("Basic x"),
            dir: PathBuf::new(),
            pid: HostPid {
                pid: 0,
                start_identity: String::new(),
            },
            client: new_client(),
            timeout: Duration::from_secs(1),
            worktree: None,
            socket_dir: None,
            shared_runtime_home: None,
            oauth_lease: None,
        }),
    });
    SessionSlot {
        agent_id: "agent".into(),
        identity: SampleSession::default(),
        host_slot: "acct".into(),
        binding: SessionBinding {
            resume_attempt_id: "a".into(),
            session_gen: 1,
            session_bind_token: "bind:1".into(),
            control_channel_uri: None,
        },
        host,
        started: Instant::now(),
        turn: Mutex::new(TurnState {
            active: Some(ActiveTurn {
                attempt: TurnAttempt {
                    intent_key: "i".into(),
                    turn_id: "t".into(),
                    turn_generation: 1,
                },
                message_id: message_id.into(),
                delivered: false,
                speculative: false,
                stream: None,
            }),
            ..TurnState::default()
        }),
        delivering: tokio::sync::Mutex::new(()),
        permissions: Permissions::opened(),
    }
}

#[test]
fn usage_names_the_step_and_model_the_host_reported() {
    let slot = slot_with_active("msg_ours");
    slot.apply_from(
        0,
        "session.inbox.delivered",
        &json!({ "inboxID": "msg_ours" }),
    );
    let ended = |id: &str| json!({ "assistantMessageID": id, "cost": 0, "tokens": { "input": 10, "output": 2 } });
    assert!(
        slot.apply_from(0, "session.step.ended", &ended("msg_s1"))
            .is_none(),
        "a step first seen ending has no model, so it reports nothing"
    );
    slot.apply_from(
        0,
        "session.step.started",
        &json!({ "assistantMessageID": "msg_s2", "model": { "providerID": "anthropic", "id": "sonnet" } }),
    );
    let Some(Effect::Usage(_, sample)) = slot.apply_from(0, "session.step.ended", &ended("msg_s2"))
    else {
        panic!("a step seen starting reports usage");
    };
    let call = sample.call.unwrap();
    assert_eq!(
        (call.call_key.as_str(), call.model_key.as_str()),
        ("i#msg_s2", "anthropic/sonnet")
    );
    assert_eq!(sample.cumulative_input_tokens, 10);
    assert!(
        slot.apply_from(0, "session.step.ended", &ended("msg_s2"))
            .is_none()
    );
}

#[test]
fn a_speculative_or_foreign_generation_turn_hears_nothing() {
    let slot = slot_with_active("msg_ours");
    let text = json!({ "delta": "x" });
    {
        let mut turn = slot.turn.lock();
        let active = turn.active.as_mut().unwrap();
        active.delivered = true;
        active.speculative = true;
        active.stream = Some(1);
    }
    assert!(slot.apply_from(1, "session.text.delta", &text).is_none());
    assert!(
        slot.apply_from(1, "session.execution.succeeded", &json!({}))
            .is_none()
    );
    assert!(slot.stream_lost(1).is_none());
    assert!(
        slot.turn.lock().active.is_none(),
        "a lost stream discards a speculative turn without a word"
    );

    slot.turn.lock().active = Some(ActiveTurn {
        attempt: TurnAttempt {
            intent_key: "i".into(),
            turn_id: "t".into(),
            turn_generation: 1,
        },
        message_id: "msg_ours".into(),
        delivered: true,
        speculative: false,
        stream: Some(1),
    });
    assert!(slot.apply_from(9, "session.text.delta", &text).is_none());
    assert!(matches!(
        slot.apply_from(1, "session.text.delta", &text),
        Some(Effect::Text(..))
    ));
    assert!(slot.stream_lost(9).is_none());
    assert!(matches!(
        slot.stream_lost(1),
        Some(Effect::Settled(_, TurnOutcome::Failed(_), None))
    ));
}

fn speculative_slot_on_stream_one() -> (Arc<Shared>, Arc<SessionSlot>, TurnAttempt, String) {
    let shared = Arc::new(Shared::default());
    let slot = Arc::new(slot_with_active("msg_ours"));
    let attempt = {
        let mut turn = slot.turn.lock();
        let active = turn.active.as_mut().unwrap();
        active.speculative = true;
        active.stream = Some(1);
        active.attempt.clone()
    };
    let uri = slot.host.control_channel_uri.clone();
    shared.sessions.lock().insert("ses".into(), slot.clone());
    shared.live_streams.lock().insert(uri.clone(), 1);
    (shared, slot, attempt, uri)
}

#[test]
fn promotion_and_stream_loss_never_interleave() {
    let (shared, slot, attempt, uri) = speculative_slot_on_stream_one();
    let (reached, reached_rx) = std::sync::mpsc::channel::<()>();
    let losing = std::sync::Mutex::new(None);
    let promoted = shared.promote(&slot, &attempt, 1, true, || {
        let (shared, uri) = (shared.clone(), uri.clone());
        let loss = std::thread::spawn(move || {
            shared.lose_stream(&uri, 1, || {
                let _ = reached.send(());
            })
        });
        assert!(
            reached_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "the stream was lost between the generation check and the promotion"
        );
        *losing.lock().unwrap() = Some(loss);
    });
    let effects = losing.lock().unwrap().take().unwrap().join().unwrap();
    assert!(promoted);
    assert!(
        matches!(
            effects.as_slice(),
            [(_, Effect::Settled(_, TurnOutcome::Failed(_), None))]
        ),
        "an adopted turn on a lost stream fails: it was adopted before the loss"
    );

    let (shared, slot, attempt, uri) = speculative_slot_on_stream_one();
    assert!(shared.lose_stream(&uri, 1, || {}).is_empty());
    assert!(slot.turn.lock().active.is_none());
    assert!(!shared.promote(&slot, &attempt, 1, true, || {}));
}

#[test]
fn query_values_are_percent_encoded() {
    assert_eq!(query_escape("ab-1._~"), "ab-1._~");
    assert_eq!(query_escape("a b/c:d=e&"), "a%20b%2Fc%3Ad%3De%26");
}

#[test]
fn events_before_our_message_is_delivered_are_not_attributed() {
    let slot = slot_with_active("msg_ours");
    let text = json!({ "delta": "x" });
    assert!(slot.apply_from(0, "session.text.delta", &text).is_none());
    assert!(
        slot.apply_from(0, "session.execution.succeeded", &json!({}))
            .is_none()
    );
    slot.apply_from(
        0,
        "session.inbox.delivered",
        &json!({ "inboxID": "msg_other" }),
    );
    assert!(slot.apply_from(0, "session.text.delta", &text).is_none());
    slot.apply_from(
        0,
        "session.inbox.delivered",
        &json!({ "inboxID": "msg_ours" }),
    );
    assert!(matches!(
        slot.apply_from(0, "session.text.delta", &text),
        Some(Effect::Text(_, delta)) if delta == "x"
    ));
    slot.apply_from(
        0,
        "session.tool.input.started",
        &json!({ "id": "c1", "name": "read" }),
    );
    assert!(matches!(
        slot.apply_from(0, "session.tool.called", &json!({ "id": "c1", "input": { "p": 1 } })),
        Some(Effect::Tool(_, call)) if call.name == "read" && call.arguments_json == r#"{"p":1}"#
    ));
    assert!(matches!(
        slot.apply_from(0, "session.execution.failed", &json!({ "error": { "message": "boom" } })),
        Some(Effect::Settled(_, TurnOutcome::Failed(message), None)) if message == "boom"
    ));
    assert!(
        slot.apply_from(0, "session.execution.succeeded", &json!({}))
            .is_none()
    );
}

#[cfg(windows)]
#[test]
fn write_durably_replaces_an_existing_file() {
    let dir = std::env::temp_dir().join(format!("akort-oc-durable-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    write_durably(&dir, "state.json", b"first").expect("first write");
    write_durably(&dir, "state.json", b"second").expect("replacing write");
    assert_eq!(
        std::fs::read(dir.join("state.json")).expect("read"),
        b"second"
    );
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .expect("list")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn contained_host_is_supervised_by_shim() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::sync::OnceLock;

    let policy = ContainmentPolicy::new();
    if let Err(reason) = probe_containment_available(&policy) {
        akort_daemon_kernel::test_support::without_rig(format!(
            "bubblewrap sandbox unavailable: {reason}"
        ));
        return;
    }
    fn build_bin(pkg: &str, env_var: &str) -> PathBuf {
        if let Some(path) = std::env::var_os(env_var) {
            let path = PathBuf::from(path);
            assert!(path.is_file(), "{env_var} {path:?} is not a file");
            return std::fs::canonicalize(&path).unwrap_or(path);
        }
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let output = std::process::Command::new(cargo)
            .args(["build", "-p", pkg, "--message-format=json"])
            .stderr(Stdio::inherit())
            .output()
            .unwrap_or_else(|err| panic!("run cargo build for {pkg}: {err}"));
        assert!(output.status.success(), "cargo build -p {pkg} failed");
        let built = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|msg| msg["reason"] == "compiler-artifact")
            .filter(|msg| msg["target"]["name"] == pkg)
            .filter_map(|msg| msg["executable"].as_str().map(PathBuf::from))
            .next_back()
            .unwrap_or_else(|| panic!("cargo reported no {pkg} executable"));
        std::fs::canonicalize(&built).unwrap_or(built)
    }
    static BINS: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
    let (shim_binary, bridge_binary) = BINS
        .get_or_init(|| {
            (
                build_bin("akort-shim", akort_shim::ENV_SHIM_BIN),
                build_bin("akort-mcp-bridge", "AKORT_MCP_BRIDGE_BIN"),
            )
        })
        .clone();

    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = PathBuf::from(format!("/tmp/akoc-{}", &id[id.len() - 8..]));
    let state_dir = root.join("s");
    let worktree = root.join("w");
    let workdir = state_dir.join("opencode/inst-shim");
    let bin = root.join("bin");
    for path in [&state_dir, &worktree, &workdir, &bin] {
        std::fs::create_dir_all(path).unwrap();
    }
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());

    let fake_opencode = bin.join("opencode");
    std::fs::write(&fake_opencode, "#!/bin/sh\nexec sleep 60\n").unwrap();
    std::fs::set_permissions(&fake_opencode, std::fs::Permissions::from_mode(0o755)).unwrap();

    let serve = ProcessServe::with_config(
        OpenCodeConfig {
            binary: fake_opencode,
            state_dir: state_dir.join("opencode"),
            daemon_state_dir: Some(state_dir.clone()),
            containment: policy.with_extra_ro_path(&bin),
            bridge_path: Some(bridge_binary),
            shim_binary: Some(shim_binary),
            ..OpenCodeConfig::default()
        },
        Arc::new(ProcfsHost),
    );
    let runtime_home = home::prepare_agent_runtime_home(&state_dir, "a1", "acct", &[]).unwrap();
    let env = BTreeMap::new();
    let listener = serve
        .start_for_agent(&AgentServe {
            agent_id: "a1",
            instance_id: "inst-shim",
            worktree: &worktree,
            workdir: &workdir,
            runtime_home: &runtime_home,
            port: 19001,
            password: "secret-password",
            env: &env,
            mcp_endpoint: None,
            checkout_dirs: &[],
        })
        .await
        .expect("contained opencode host starts under akort-shim");
    let ServeListener::Unix { pid, .. } = listener else {
        panic!("expected contained Unix listener, got {listener:?}");
    };
    let host_pid = pid.pid;
    let cmdline = std::fs::read(format!("/proc/{host_pid}/cmdline")).expect("host cmdline");
    let first_arg = cmdline
        .split(|&b| b == 0)
        .next()
        .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
        .unwrap_or_default();
    assert!(
        Path::new(&first_arg)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.starts_with(akort_shim::BINARY_NAME)),
        "expected akort-shim host pid {host_pid}, got cmdline {first_arg:?}"
    );

    let bwrap_child = std::fs::read_dir("/proc")
        .expect("read /proc")
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .find(|&child_pid| {
            let Ok(status) = std::fs::read_to_string(format!("/proc/{child_pid}/status")) else {
                return false;
            };
            let ppid = status
                .lines()
                .find_map(|line| line.strip_prefix("PPid:"))
                .and_then(|rest| rest.trim().parse::<u32>().ok());
            if ppid != Some(host_pid) {
                return false;
            }
            let comm =
                std::fs::read_to_string(format!("/proc/{child_pid}/comm")).unwrap_or_default();
            comm.trim() == "bwrap"
        });
    assert!(
        bwrap_child.is_some(),
        "expected a bwrap child whose PPid equals akort-shim pid {host_pid}"
    );

    serve
        .stop(&pid)
        .await
        .expect("stop shim-supervised opencode host");
    let sockets = akort_shim::client::ShimClient::list(&state_dir.join(akort_shim::SHIMS_DIR))
        .expect("list shim sockets");
    assert!(
        sockets.is_empty(),
        "shim socket should be cleaned up: {sockets:?}"
    );
}

#[test]
fn config_content_with_policy_suppresses_competing_and_read_only_tools() {
    let bridge = McpBridge {
        command: "/opt/akort-mcp-bridge".into(),
        args: vec!["stdio".into()],
    };
    let base = r#"{"model":"sonnet","default_agent":"other","agents":{"other":{}}}"#;
    for role in CanonicalRole::ALL {
        let mcp = Some((&bridge, "/tmp/mcp.sock"));
        let content = config_content_with_policy(Some(base), mcp, Some(role)).unwrap();
        let content: Value = serde_json::from_str(&content).unwrap();
        assert_eq!(content["model"], "sonnet");
        assert_eq!(content["mcp"]["akort"]["enabled"], true);
        assert_eq!(content["default_agent"], "build");
        let rules = json!({ "permissions": opencode_rules(Some(role)) });
        assert_eq!(content["agents"], json!({ "build": rules }));
    }
    let bare = config_content_with_policy(None, None, None).unwrap();
    assert!(!bare.contains("mcp"), "{bare}");
}

#[test]
fn a_changed_list_of_tools_needs_a_new_isolation_version() {
    let lists = [None, Some(CanonicalRole::Reviewer)].map(opencode_rules);
    let text = |rule: &Value, part: &str| rule[part].as_str().unwrap().to_owned();
    let lines: Vec<String> = lists
        .iter()
        .flatten()
        .map(|rule| {
            ["action", "resource", "effect"]
                .map(|part| text(rule, part))
                .join("|")
        })
        .collect();
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    assert_eq!(
        (HOST_ISOLATION_VERSION, digest_hex(&lines).as_str()),
        (4, "f351aa744d75b5ea5fe559df9ecab0d1"),
        "the tools of an OpenCode agent changed: raise HOST_ISOLATION_VERSION in lib.rs, or a running server keeps the old \
         list, and then write the new number and the new digest here, together"
    );
}

#[cfg(unix)]
#[test]
fn a_projects_text_or_skills_that_lead_outside_are_left_out_with_a_warning() {
    use std::os::unix::fs::symlink;
    type Make = fn(&Path, &Path) -> std::io::Result<()>;
    let cases: [(&str, Make, bool); 7] = [
        ("AGENTS.md", |at, out| symlink(out.join("text"), at), false),
        ("AGENTS.md", |at, _| std::fs::create_dir(at), false),
        ("AGENTS.md", |at, _| symlink("docs/text", at), true),
        (".claude/skills", |at, out| symlink(out, at), false),
        (".claude/skills", |at, _| symlink("../gone", at), false),
        (".claude/skills", |at, _| symlink("../docs", at), true),
        (
            ".claude",
            |at, out| std::fs::remove_dir(at).and_then(|()| symlink(out, at)),
            false,
        ),
    ];
    for (number, (name, make, named)) in cases.into_iter().enumerate() {
        let env = super::home_tests::TestEnv::new("opencode-texts-outside");
        let project = std::fs::canonicalize(&env.wt).unwrap();
        for folder in [project.join("docs"), project.join(".claude")] {
            std::fs::create_dir(folder).unwrap();
        }
        for folder in [&project.join("docs"), &env.user] {
            std::fs::write(folder.join("text"), "SECRET").unwrap();
        }
        make(&project.join(name), &env.user).unwrap();
        let log = env.root.join("log");
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(Arc::new(std::fs::File::create(&log).unwrap()))
            .finish();
        let settings = tracing::subscriber::with_default(subscriber, || {
            tracing::callsite::rebuild_interest_cache();
            with_project_texts("{}", &project).unwrap()
        });
        let path = match name {
            ".claude" => project.join(".claude/skills"),
            name => project.join(name),
        };
        let path = path.to_str().unwrap();
        assert_eq!(settings.contains(path), named, "{number}: {settings}");
        assert!(settings.contains(".agents/skills"), "{number}: {settings}");
        let log = std::fs::read_to_string(log).unwrap();
        assert_eq!(log.contains(path), !named, "{number}: {log}");
        assert!(!log.contains("SECRET"), "{number}: {log}");
    }
    println!("variants: 7");
}

#[test]
fn a_project_whose_path_opencode_would_rewrite_hands_in_no_texts() {
    let env = super::home_tests::TestEnv::new("opencode-texts-braces");
    let project = std::fs::canonicalize(&env.wt).unwrap().join("{project}");
    std::fs::create_dir_all(project.join(".agents/skills")).unwrap();
    std::fs::write(project.join("AGENTS.md"), "text").unwrap();
    let settings: Value =
        serde_json::from_str(&with_project_texts("{}", &project).unwrap()).unwrap();
    assert_eq!(settings["instructions"], json!([]));
    assert_eq!(settings["skills"]["paths"], json!([]));
}
