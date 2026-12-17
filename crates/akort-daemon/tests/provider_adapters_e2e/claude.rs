use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon::clock::ManualClock;
use akort_daemon::containment::{
    ContainmentMode, ContainmentPolicy, ENV_AGENT_TOKEN, ensure_agent_home_dir,
    ensure_agent_socket_dir, probe_containment_available,
};
use akort_daemon::fixture::at;
use akort_daemon::harness::adapters::claude::McpBridge;
use akort_daemon::harness::hibernation::{Hibernator, WakeOutcome};
use akort_daemon::harness::memory::FakeSampler;
use akort_daemon::harness::pool::{
    AdapterRegistry, CancelOutcome, ClaudeCli, ClaudeConfig, LaunchSpec, PoolError, Prepared,
    ReattachRefused, Reattached, RuntimeAdapter, RuntimeClass, SessionBinding, SessionKey,
    SessionLaunch, TerminateOutcome, ToolCallEvent, TurnAccepted, TurnAttempt, TurnObserver,
    TurnOutcome, TurnReconcile, TurnRequest, terminate_verified,
};
use akort_daemon::harness::session_store::{self as store, HandleState};
use akort_daemon::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_daemon::harness::{ProviderSignal, QuotaWindowKind, classify};
use akort_daemon::mcp::advisories::{CallUsage, CommandSample, UsageSample};
use akort_daemon::process::{Liveness, ProcessHost, ProcfsHost};
use akort_daemon::state::DaemonState;
use akort_daemon::v1::ErrorClass;
use akort_daemon::{AkortDaemon, DaemonConfig, Io, v1};
use parking_lot::Mutex;
use tokio::net::UnixListener;
use tokio::sync::Notify;

const AGENT: &str = "agent-claude-e2e";
const FAKE_CLAUDE: &str = include_str!("fixtures/claude/fake-claude.sh");

#[test]
fn registered_in_production() {
    let registry = AdapterRegistry::production(Arc::new(ProcfsHost));
    let adapter = registry.get("claude").expect("claude adapter registered");
    assert_eq!(adapter.adapter_key(), "claude");
    assert_eq!(adapter.runtime_class(), RuntimeClass::PerSessionSubprocess);
    assert_eq!(
        adapter.low_memory(),
        akort_daemon::v1::CapabilitySupport::Unavailable
    );
    assert!(!adapter.reconnectable());
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        // Short root keeps agent-sockets/<agent>/mcp.sock under SUN_LEN.
        let path = PathBuf::from(format!("/tmp/akc-{label}-{}", &id[id.len() - 10..]));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    Text(String, String),
    Tool(String, ToolCallEvent),
    Usage(String, UsageSample),
    Signal(String, ProviderSignal),
    Settled(String, TurnOutcome),
}

#[derive(Default)]
struct Recorder {
    seen: Mutex<Vec<Seen>>,
    changed: Notify,
}

impl Recorder {
    fn push(&self, seen: Seen) {
        self.seen.lock().push(seen);
        self.changed.notify_waiters();
    }

    fn take(&self) -> Vec<Seen> {
        std::mem::take(&mut *self.seen.lock())
    }

    async fn until(&self, done: impl Fn(&[Seen]) -> bool) {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let changed = self.changed.notified();
                if done(&self.seen.lock()) {
                    return;
                }
                changed.await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "observer never saw the expected events: {:?}",
                self.seen.lock()
            )
        });
    }

    async fn settled(&self, turn_id: &str) {
        self.until(|seen| {
            seen.iter()
                .any(|s| matches!(s, Seen::Settled(id, _) if id == turn_id))
        })
        .await;
    }
}

impl TurnObserver for Recorder {
    fn on_usage<'a>(&'a self, _: &'a str, _: UsageSample) -> Io<'a, ()> {
        panic!("claude must report usage through on_attempt_usage");
    }

    fn on_attempt_usage<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        sample: UsageSample,
    ) -> Io<'a, ()> {
        assert_eq!(agent_id, AGENT);
        self.push(Seen::Usage(attempt.turn_id.clone(), sample));
        Box::pin(async {})
    }

    fn on_provider_error<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        signal: ProviderSignal,
    ) -> Io<'a, ()> {
        assert_eq!(agent_id, AGENT);
        self.push(Seen::Signal(attempt.turn_id.clone(), signal));
        Box::pin(async {})
    }

    fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _: &'a str, _: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_text<'a>(&'a self, _: &'a str, attempt: &'a TurnAttempt, delta: &'a str) -> Io<'a, ()> {
        self.push(Seen::Text(attempt.turn_id.clone(), delta.to_owned()));
        Box::pin(async {})
    }

    fn on_tool_call<'a>(
        &'a self,
        _: &'a str,
        attempt: &'a TurnAttempt,
        call: ToolCallEvent,
    ) -> Io<'a, ()> {
        self.push(Seen::Tool(attempt.turn_id.clone(), call));
        Box::pin(async {})
    }

    fn on_turn_settled<'a>(
        &'a self,
        _: &'a str,
        attempt: &'a TurnAttempt,
        outcome: TurnOutcome,
    ) -> Io<'a, ()> {
        self.push(Seen::Settled(attempt.turn_id.clone(), outcome));
        Box::pin(async {})
    }
}

/// Delegates to the real adapter and records the durable handle state at terminate and resume.
struct StateProbe {
    inner: Arc<ClaudeCli>,
    daemon: Arc<AkortDaemon>,
    states: Mutex<Vec<(&'static str, HandleState)>>,
}

impl StateProbe {
    async fn record(&self, step: &'static str, key: &SessionKey) {
        let key = key.clone();
        let state = self
            .daemon
            .query_ledger(move |sql| Ok(store::load(sql, &key)))
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .state;
        self.states.lock().push((step, state));
    }
}

impl RuntimeAdapter for StateProbe {
    fn adapter_key(&self) -> &'static str {
        self.inner.adapter_key()
    }

    fn runtime_class(&self) -> RuntimeClass {
        self.inner.runtime_class()
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        self.inner.spawn(key, spec, binding)
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            self.record("resume", key).await;
            self.inner
                .resume(key, spec, external_session_id, binding)
                .await
        })
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        self.inner.reattach(key, binding)
    }

    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async move {
            self.record("terminate", &key()).await;
            self.inner.terminate(launch).await
        })
    }
}

struct FixedSpec(LaunchSpec);

impl LaunchSpecSource for FixedSpec {
    fn launch_spec(&self, _: &DaemonState, _: &SessionKey) -> Result<LaunchSpec, WorkspaceError> {
        Ok(self.0.clone())
    }
}

fn fresh_binding() -> SessionBinding {
    SessionBinding::fresh(Prepared {
        control_channel_uri: None,
    })
}

fn key() -> SessionKey {
    SessionKey {
        agent_id: AGENT.into(),
        harness_key: "claude".into(),
        provider_key: "anthropic".into(),
        account_key: "acct".into(),
    }
}

/// The per-turn usage `fake-claude.sh` reports; the fake omits `model`, so none is reported.
fn fake_call(intent: &str) -> CallUsage {
    CallUsage {
        call_key: intent.into(),
        model_key: "".into(),
        uncached_input_tokens: 100,
        cached_read_tokens: 30,
        cache_write_5m_tokens: 20,
        output_tokens: 7,
        ..CallUsage::default()
    }
}

fn turn(intent: &str, turn_id: &str, text: &str) -> TurnRequest {
    TurnRequest {
        attempt: TurnAttempt {
            intent_key: intent.into(),
            turn_id: turn_id.into(),
            turn_generation: 1,
        },
        thread_id: "thread-claude-e2e".into(),
        text: text.into(),
        replay: None,
    }
}

struct Rig {
    _root: TempDir,
    worktree: PathBuf,
    daemon: Arc<AkortDaemon>,
    claude: Arc<ClaudeCli>,
    recorder: Arc<Recorder>,
    spec: LaunchSpec,
    home: PathBuf,
    state_dir: PathBuf,
    _mcp: UnixListener,
    mode: ContainmentMode,
}

impl Rig {
    async fn new() -> Self {
        let root = TempDir::new("e2e");
        let (state_dir, worktree, bin) = (root.0.join("s"), root.0.join("w"), root.0.join("bin"));
        for dir in [&state_dir, &worktree, &bin] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let binary = bin.join("claude");
        std::fs::write(&binary, FAKE_CLAUDE).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sock_dir = ensure_agent_socket_dir(&state_dir, AGENT).unwrap();
        let mcp = UnixListener::bind(sock_dir.join("mcp.sock")).unwrap();
        let home = ensure_agent_home_dir(&state_dir, AGENT).unwrap();

        let daemon = AkortDaemon::open(
            DaemonConfig::new(&state_dir).with_clock(Arc::new(ManualClock::new(at(10, 50)))),
        )
        .unwrap();

        let contained = ContainmentPolicy::new().with_extra_ro_path(&bin);
        let (policy, mode) = match probe_containment_available(&contained) {
            Ok(_) => (contained, ContainmentMode::Contained),
            Err(reason) => {
                println!(
                    "claude e2e: bwrap containment unavailable ({reason}); using the explicit allow-uncontained test policy"
                );
                (
                    contained.with_allow_uncontained_local_workers(true),
                    ContainmentMode::UncontainedOverride,
                )
            }
        };
        println!("claude e2e: containment mode {mode:?}");
        let recorder = Arc::new(Recorder::default());
        let claude = Arc::new(
            ClaudeCli::new(
                Arc::new(ProcfsHost),
                ClaudeConfig {
                    binary: binary.clone(),
                    state_dir: Some(state_dir.clone()),
                    containment: policy,
                    mcp_bridge: Some(McpBridge {
                        command: "/bin/true".into(),
                        args: vec!["bridge".into()],
                    }),
                    ..ClaudeConfig::default()
                },
            )
            .with_observer(recorder.clone()),
        );
        let spec = LaunchSpec {
            cwd: worktree.clone(),
            model: Some("claude-haiku-5-5".into()),
            env: [
                (
                    "FAKE_CLAUDE_LOG".to_owned(),
                    path_str(&worktree.join("claude.log")),
                ),
                (ENV_AGENT_TOKEN.to_owned(), "agent-token-secret".to_owned()),
            ]
            .into(),
            scope_join: None,
        };
        Self {
            _root: root,
            worktree,
            daemon,
            claude,
            recorder,
            spec,
            home,
            state_dir,
            _mcp: mcp,
            mode,
        }
    }

    fn config_dirs(&self) -> Vec<PathBuf> {
        self.log()
            .lines()
            .filter_map(|line| line.strip_prefix("config_dir "))
            .map(PathBuf::from)
            .collect()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.worktree.join("claude.log")).unwrap_or_default()
    }

    /// Each launch's argv, in launch order.
    fn launches(&self) -> Vec<Vec<String>> {
        self.log()
            .split("--- argv\n")
            .skip(1)
            .map(|chunk| {
                chunk
                    .split("--- end\n")
                    .next()
                    .unwrap()
                    .lines()
                    .map(str::to_owned)
                    .collect()
            })
            .collect()
    }

    async fn deliver(&self, launch: &SessionLaunch, request: &TurnRequest) -> TurnAccepted {
        self.claude.deliver_turn(launch, request).await.unwrap()
    }

    fn install_script(&self, script: &str) {
        let binary = self.worktree.parent().unwrap().join("bin/claude");
        std::fs::write(&binary, script).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn flag<'a>(argv: &'a [String], name: &str) -> Option<&'a str> {
    argv.iter()
        .position(|arg| arg == name)
        .and_then(|at| argv.get(at + 1))
        .map(String::as_str)
}

fn assert_gone(launch: &SessionLaunch) {
    assert_eq!(
        ProcfsHost.inspect(
            launch.pid.unwrap(),
            launch.start_identity.as_deref().unwrap()
        ),
        Liveness::Exited,
        "claude process must be gone and reaped"
    );
}

#[tokio::test]
async fn streams_turns_and_survives_hibernation_with_native_resume() {
    let rig = Rig::new().await;
    let k = key();
    let binding = fresh_binding();
    let launch = rig.claude.spawn(&k, &rig.spec, &binding).await.unwrap();
    binding
        .check(RuntimeClass::PerSessionSubprocess, &launch)
        .unwrap();
    assert_eq!(rig.claude.containment_mode(&launch), Some(rig.mode));
    assert!(launch.pid.is_some() && launch.start_identity.is_some());
    assert_eq!(launch.control_channel_uri, None);
    let session_id = launch.external_session_id.clone();

    let first = turn("intent-1", "turn-1", "hello");
    let accepted = rig.deliver(&launch, &first).await;
    assert!(!accepted.runtime_ack_id.is_empty());
    assert_eq!(
        rig.deliver(&launch, &first).await,
        accepted,
        "same intent is deduped"
    );
    rig.recorder.settled("turn-1").await;
    // The fake records argv before answering, so it is on disk once turn-1 settled.
    let argv = &rig.launches()[0];
    for expected in ["-p", "--verbose", "--strict-mcp-config"] {
        assert!(
            argv.iter().any(|arg| arg == expected),
            "{expected} in {argv:?}"
        );
    }
    assert_eq!(flag(argv, "--input-format"), Some("stream-json"));
    assert_eq!(flag(argv, "--output-format"), Some("stream-json"));
    assert_eq!(flag(argv, "--model"), Some("claude-haiku-5-5"));
    assert_eq!(flag(argv, "--session-id"), Some(session_id.as_str()));
    assert_eq!(flag(argv, "--resume"), None);
    let mcp: serde_json::Value = serde_json::from_str(flag(argv, "--mcp-config").unwrap()).unwrap();
    let server = &mcp["mcpServers"]["akort"];
    assert_eq!(server["command"], "/bin/true");
    let sock = server["args"][1].as_str().unwrap();
    assert!(
        sock.ends_with(&format!("agent-sockets/{AGENT}/mcp.sock")),
        "{sock}"
    );
    assert!(
        !argv.iter().any(|arg| arg.contains("agent-token-secret")),
        "bearer token must not reach argv"
    );
    assert_eq!(
        rig.recorder.take(),
        vec![
            Seen::Text("turn-1".into(), "echo[1]: hello".into()),
            Seen::Tool(
                "turn-1".into(),
                ToolCallEvent {
                    id: "toolu_1".into(),
                    name: "mcp__akort__status".into(),
                    arguments_json: r#"{"turn":1}"#.into(),
                }
            ),
            Seen::Usage(
                "turn-1".into(),
                UsageSample {
                    context_tokens: 150,
                    cumulative_input_tokens: 150,
                    elapsed: Duration::from_millis(1200),
                    session: Some(k.sample_session(binding.session_gen)),
                    call: Some(fake_call("intent-1")),
                }
            ),
            Seen::Settled("turn-1".into(), TurnOutcome::Completed),
        ]
    );

    let slow = turn("intent-2", "turn-2", "SLOW work");
    rig.deliver(&launch, &slow).await;
    rig.recorder
        .until(|seen| {
            seen.iter()
                .any(|s| matches!(s, Seen::Tool(id, _) if id == "turn-2"))
        })
        .await;
    rig.claude
        .cancel_turn(&launch, &slow.attempt)
        .await
        .unwrap();
    rig.recorder.settled("turn-2").await;
    assert_eq!(
        rig.recorder.take().last(),
        Some(&Seen::Settled("turn-2".into(), TurnOutcome::Cancelled))
    );

    rig.deliver(&launch, &turn("intent-3", "turn-3", "FAIL now"))
        .await;
    rig.recorder.settled("turn-3").await;
    assert_eq!(
        rig.recorder.take().last(),
        Some(&Seen::Settled(
            "turn-3".into(),
            TurnOutcome::Failed("boom".into())
        ))
    );
    assert_eq!(
        rig.claude.reconcile_turn(&launch, "intent-1").await,
        TurnReconcile::Accepted(accepted)
    );
    assert_eq!(
        rig.claude.reconcile_turn(&launch, "intent-never").await,
        TurnReconcile::NotExecuted
    );

    store::write(&rig.daemon, {
        let (k, recorded) = (k.clone(), launch.clone());
        move |tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", AGENT, 1)),
                state: Some(v1::AgentState::Waiting as i32),
                ..Default::default()
            });
            store::put_live_pin(tx, &k);
            store::create_warm(tx, &k, &recorded, 0)
        }
    })
    .await
    .unwrap();
    let probe = Arc::new(StateProbe {
        inner: rig.claude.clone(),
        daemon: rig.daemon.clone(),
        states: Mutex::new(Vec::new()),
    });
    let spec = rig.spec.clone();
    let hibernator = Hibernator::new(
        rig.daemon.clone(),
        Arc::new(FakeSampler::new(10.0)),
        Arc::new(ManualClock::new(at(10, 50))),
        Arc::new(ProcfsHost),
    )
    .with_adapter("claude", probe.clone())
    .with_launch_specs(Arc::new(FixedSpec(spec)));

    let hibernated = hibernator.hibernate(&k).await.unwrap();
    assert_eq!(hibernated.state, HandleState::Hibernated);
    assert_gone(&launch);
    assert!(
        rig.log().contains(&format!("eof {session_id}")),
        "exited on stdin EOF"
    );
    let stored = rig.home.join("fake-sessions").join(&session_id);
    assert!(
        stored.is_file(),
        "session store survives exit in CLAUDE_CONFIG_DIR"
    );
    assert_eq!(rig.claude.containment_mode(&launch), None);
    assert!(matches!(
        rig.claude.reconcile_turn(&launch, "intent-1").await,
        TurnReconcile::Unknown(_)
    ));

    let WakeOutcome::Resumed {
        launch: resumed, ..
    } = hibernator.wake(&k).await.unwrap()
    else {
        panic!("wake must resume the hibernated session");
    };
    assert_eq!(
        *probe.states.lock(),
        vec![
            ("terminate", HandleState::Hibernating),
            ("resume", HandleState::Resuming),
        ]
    );
    let key_now = k.clone();
    let handle = rig
        .daemon
        .query_ledger(move |sql| Ok(store::load(sql, &key_now)))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(handle.state, HandleState::Warm);
    assert_eq!(resumed.external_session_id, session_id);
    assert_ne!(resumed.pid, launch.pid);
    rig.deliver(&resumed, &turn("intent-4", "turn-4", "again"))
        .await;
    rig.recorder.settled("turn-4").await;
    let argv = &rig.launches()[1];
    assert_eq!(flag(argv, "--resume"), Some(session_id.as_str()));
    assert_eq!(flag(argv, "--session-id"), None);
    assert!(argv.iter().any(|arg| arg == "--strict-mcp-config"));
    assert_eq!(
        rig.config_dirs(),
        vec![rig.home.clone(), rig.home.clone()],
        "both launches use the per-agent CLAUDE_CONFIG_DIR"
    );

    let seen = rig.recorder.take();
    assert_eq!(
        seen.first(),
        Some(&Seen::Text("turn-4".into(), "echo[4]: again".into())),
        "resumed session continues the stored transcript"
    );
    assert!(handle.session_gen > binding.session_gen);
    assert!(
        seen.contains(&Seen::Usage(
            "turn-4".into(),
            UsageSample {
                context_tokens: 150,
                cumulative_input_tokens: 150,
                elapsed: Duration::from_millis(1200),
                session: Some(k.sample_session(handle.session_gen)),
                call: Some(fake_call("intent-4")),
            }
        )),
        "the resumed launch reports its own session_gen: {seen:?}"
    );

    assert_eq!(
        rig.claude.terminate(&resumed).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert_gone(&resumed);
}

#[tokio::test]
async fn context_tokens_track_the_latest_main_loop_request_not_the_turn_aggregate() {
    let rig = Rig::new().await;
    let k = key();
    let launch = rig
        .claude
        .spawn(&k, &rig.spec, &fresh_binding())
        .await
        .unwrap();
    rig.deliver(&launch, &turn("intent-m", "turn-m", "MULTI"))
        .await;
    rig.recorder.settled("turn-m").await;
    let usage = rig
        .recorder
        .take()
        .into_iter()
        .find_map(|seen| match seen {
            Seen::Usage(turn_id, usage) => {
                assert_eq!(turn_id, "turn-m");
                Some(usage)
            }
            _ => None,
        })
        .expect("the multi-step turn reports usage");
    assert_eq!(
        usage.context_tokens, 108_000,
        "the last main-loop request (1k + 2k write + 105k read), not the 208k aggregate or the 180k subagent"
    );
    assert!(usage.context_tokens < 190_000);
    assert_eq!(usage.cumulative_input_tokens, 208_000);
    assert_eq!(
        usage.call,
        Some(CallUsage {
            call_key: "intent-m".into(),
            model_key: "".into(),
            uncached_input_tokens: 91_000,
            cached_read_tokens: 115_000,
            cache_write_5m_tokens: 2_000,
            output_tokens: 50,
            ..CallUsage::default()
        }),
        "the usage_calls payload keeps the billed turn aggregate"
    );
    rig.claude.terminate(&launch).await.unwrap();
}

/// Runs one turn to its settlement and returns the provider signals and settle outcome it produced.
async fn signals_of(text: &str) -> (Vec<ProviderSignal>, TurnOutcome) {
    let rig = Rig::new().await;
    let launch = rig
        .claude
        .spawn(&key(), &rig.spec, &fresh_binding())
        .await
        .unwrap();
    rig.deliver(&launch, &turn("intent-e", "turn-e", text))
        .await;
    rig.recorder.settled("turn-e").await;
    rig.claude.terminate(&launch).await.unwrap();
    let seen = rig.recorder.take();
    let signals = seen
        .iter()
        .filter_map(|seen| match seen {
            Seen::Signal(turn_id, signal) => {
                assert_eq!(turn_id, "turn-e");
                Some(signal.clone())
            }
            _ => None,
        })
        .collect();
    let Some(Seen::Settled(_, outcome)) = seen.last().cloned() else {
        panic!("the turn settles last: {seen:?}");
    };
    (signals, outcome)
}

#[tokio::test]
async fn provider_errors_are_classified_per_attempt_and_the_turn_still_fails() {
    let (signals, outcome) = signals_of("ERR429 now").await;
    assert_eq!(
        outcome,
        TurnOutcome::Failed("API Error: 429 rate_limit_error".into())
    );
    let [signal] = signals.as_slice() else {
        panic!("one signal: {signals:?}");
    };
    assert_eq!(signal.http_status, Some(429));
    assert_eq!(signal.retry_after_ms, Some(2500));
    assert_eq!(classify(signal), ErrorClass::MicroRateLimit);

    let (signals, _) = signals_of("ERRLIMIT now").await;
    let [signal] = signals.as_slice() else {
        panic!("one signal: {signals:?}");
    };
    assert_eq!(signal.quota_window, Some(QuotaWindowKind::FiveHour));
    assert_eq!(
        signal.resets_at.map(|at| at.timestamp()),
        Some(1_900_000_000)
    );
    assert_eq!(classify(signal), ErrorClass::MacroQuotaExhausted);

    let (signals, _) = signals_of("ERR529 now").await;
    assert_eq!(classify(&signals[0]), ErrorClass::ProviderOutage);

    let (signals, _) = signals_of("ERRNET now").await;
    assert!(signals[0].network_failure && signals[0].http_status.is_none());
    assert_eq!(classify(&signals[0]), ErrorClass::TransientNetwork);

    let (signals, _) = signals_of("ERR401 now").await;
    assert!(signals[0].credential_rejected);
    assert_eq!(classify(&signals[0]), ErrorClass::FatalConfig);

    let (signals, outcome) = signals_of("ERRTOOL now").await;
    assert!(
        signals.is_empty(),
        "claude's own failures are not provider evidence"
    );
    assert_eq!(outcome, TurnOutcome::Failed("tool exploded".into()));

    let (signals, outcome) = signals_of("fine").await;
    assert!(signals.is_empty());
    assert_eq!(outcome, TurnOutcome::Completed);
}

async fn the_signal(text: &str) -> ProviderSignal {
    let (signals, outcome) = signals_of(text).await;
    assert!(matches!(outcome, TurnOutcome::Failed(_)), "{outcome:?}");
    let [signal] = <[ProviderSignal; 1]>::try_from(signals).expect("exactly one signal");
    signal
}

fn reset_epoch(signal: &ProviderSignal) -> Option<i64> {
    signal.resets_at.map(|at| at.timestamp())
}

#[tokio::test]
async fn rate_limit_event_supplies_the_quota_window_and_reset() {
    let five = the_signal("RLFIVE now").await;
    assert_eq!(five.quota_window, Some(QuotaWindowKind::FiveHour));
    assert_eq!(reset_epoch(&five), Some(1_900_000_000));
    assert_eq!(classify(&five), ErrorClass::MacroQuotaExhausted);

    let week = the_signal("RLWEEK now").await;
    assert_eq!(week.quota_window, Some(QuotaWindowKind::Weekly));
    assert_eq!(reset_epoch(&week), Some(1_900_100_000));
    assert_eq!(classify(&week), ErrorClass::MacroQuotaExhausted);

    let millis = the_signal("RLMS now").await;
    assert_eq!(reset_epoch(&millis), Some(1_900_000_000));

    let (_, outcome) = signals_of("RLFIVE now").await;
    assert_eq!(
        outcome,
        TurnOutcome::Failed("You have hit your limit".into()),
        "the failure message comes from result.errors[]"
    );
}

#[tokio::test]
async fn assistant_error_codes_classify_without_message_text() {
    let limited = the_signal("ASSISTRL now").await;
    assert_eq!(limited.http_status, Some(429));
    assert_eq!(limited.retry_after_ms, Some(4000));
    assert_eq!(limited.resets_at, None);
    assert_eq!(classify(&limited), ErrorClass::MicroRateLimit);

    for (code, class) in [
        ("authentication_failed", ErrorClass::FatalConfig),
        ("billing_error", ErrorClass::FatalConfig),
        ("invalid_request", ErrorClass::FatalConfig),
        ("server_error", ErrorClass::ProviderOutage),
    ] {
        let signal = the_signal(&format!("ASSISTERR_{code} now")).await;
        assert_eq!(classify(&signal), class, "{code}: {signal:?}");
    }
    for code in ["unknown", "max_output_tokens"] {
        let (signals, _) = signals_of(&format!("ASSISTERR_{code} now")).await;
        assert!(signals.is_empty(), "{code} is not provider evidence");
    }
}

#[tokio::test]
async fn result_errors_array_feeds_the_text_fallback() {
    let (signals, outcome) = signals_of("ERRARR now").await;
    assert_eq!(
        outcome,
        TurnOutcome::Failed("API Error: 529 overloaded_error".into())
    );
    assert_eq!(classify(&signals[0]), ErrorClass::ProviderOutage);
}

#[tokio::test]
async fn a_later_healthy_event_clears_the_attempts_retry_evidence() {
    for text in ["RECOVERA now", "RECOVERB now"] {
        let signal = the_signal(text).await;
        assert_eq!(signal.http_status, Some(529), "{text}");
        assert_eq!(signal.retry_after_ms, None, "{text}: stale retry delay");
        assert_eq!(signal.resets_at, None, "{text}: stale reset");
        assert_eq!(signal.quota_window, None, "{text}");
        assert_eq!(classify(&signal), ErrorClass::ProviderOutage, "{text}");
    }

    let kept = the_signal("KEEPSIDE now").await;
    assert_eq!(
        reset_epoch(&kept),
        Some(1_900_000_000),
        "a healthy subagent event does not clear main-loop evidence"
    );
}

#[tokio::test]
async fn usage_is_keyed_to_the_producing_attempt() {
    let rig = Rig::new().await;
    let launch = rig
        .claude
        .spawn(&key(), &rig.spec, &fresh_binding())
        .await
        .unwrap();
    rig.deliver(&launch, &turn("intent-a", "turn-a", "one"))
        .await;
    rig.deliver(&launch, &turn("intent-b", "turn-b", "two"))
        .await;
    rig.recorder.settled("turn-b").await;
    rig.claude.terminate(&launch).await.unwrap();
    let usage: Vec<_> = rig
        .recorder
        .take()
        .into_iter()
        .filter_map(|seen| match seen {
            Seen::Usage(turn_id, sample) => {
                Some((turn_id, sample.call.expect("call usage").call_key))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        usage,
        vec![
            ("turn-a".to_owned(), "intent-a".to_owned()),
            ("turn-b".to_owned(), "intent-b".to_owned()),
        ]
    );
}

#[tokio::test]
async fn steer_identity_and_provider_cancel_stay_unsupported_for_a_process_bound_session() {
    let rig = Rig::new().await;
    let launch = rig
        .claude
        .spawn(&key(), &rig.spec, &fresh_binding())
        .await
        .unwrap();
    let request = turn("intent-s", "turn-s", "SLOW work");
    rig.deliver(&launch, &request).await;
    assert!(matches!(
        rig.claude
            .steer_turn(&launch, &request.attempt, "redirect")
            .await,
        Err(PoolError::Unsupported(_))
    ));
    assert_eq!(
        rig.claude.turn_identity(&launch, &request.attempt).await,
        None
    );
    assert_eq!(
        rig.claude
            .cancel_provider_turn(&launch, &request.attempt, "any-id")
            .await,
        CancelOutcome::Unknown
    );
    assert!(matches!(
        rig.claude
            .resume_tracking(&launch, &request.attempt, None)
            .await,
        Err(PoolError::Unsupported(_))
    ));
    rig.claude.terminate(&launch).await.unwrap();
}

#[tokio::test]
async fn turn_time_refusals_split_into_turn_rejected_and_transient_launch() {
    let rig = Rig::new().await;
    let launch = rig
        .claude
        .spawn(&key(), &rig.spec, &fresh_binding())
        .await
        .unwrap();
    let slow = turn("intent-1", "turn-1", "SLOW work");
    rig.deliver(&launch, &slow).await;
    rig.recorder
        .until(|seen| {
            seen.iter()
                .any(|s| matches!(s, Seen::Tool(id, _) if id == "turn-1"))
        })
        .await;
    terminate_verified(&ProcfsHost, &launch).unwrap();
    rig.recorder.settled("turn-1").await;
    let after = turn("intent-2", "turn-2", "again");
    assert!(matches!(
        rig.claude.deliver_turn(&launch, &after).await,
        Err(PoolError::Launch(_))
    ));
    assert!(matches!(
        rig.claude.cancel_turn(&launch, &after.attempt).await,
        Ok(())
    ));

    rig.claude.terminate(&launch).await.unwrap();
    assert!(matches!(
        rig.claude.deliver_turn(&launch, &after).await,
        Err(PoolError::TurnRejected(_))
    ));
    assert!(matches!(
        rig.claude.cancel_turn(&launch, &after.attempt).await,
        Err(PoolError::TurnRejected(_))
    ));
}

#[tokio::test]
async fn egress_proxy_without_a_bridge_path_refuses_every_launch() {
    let rig = Rig::new().await;
    let adapter = ClaudeCli::new(
        Arc::new(ProcfsHost),
        ClaudeConfig {
            binary: rig.worktree.join("no-such-claude"),
            state_dir: Some(rig.state_dir.clone()),
            containment: ContainmentPolicy::new().with_allow_uncontained_local_workers(true),
            mcp_bridge: Some(McpBridge {
                command: "/bin/true".into(),
                args: Vec::new(),
            }),
            egress_proxy: true,
            bridge_path: None,
            ..ClaudeConfig::default()
        },
    );
    let refused = adapter.spawn(&key(), &rig.spec, &fresh_binding()).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(message)) if message.contains("bridge_path")),
        "{refused:?}"
    );
}

#[tokio::test]
async fn spawn_refuses_permanently_without_bridge_state_dir_or_binary() {
    let rig = Rig::new().await;
    for config in [
        ClaudeConfig {
            mcp_bridge: None,
            state_dir: Some(rig.worktree.clone()),
            ..ClaudeConfig::default()
        },
        ClaudeConfig {
            mcp_bridge: Some(McpBridge {
                command: "/bin/true".into(),
                args: Vec::new(),
            }),
            ..ClaudeConfig::default()
        },
        ClaudeConfig {
            binary: rig.worktree.join("no-such-claude"),
            state_dir: Some(rig.state_dir.clone()),
            containment: ContainmentPolicy::new()
                .with_bwrap_binary(rig.worktree.join("no-such-bwrap"))
                .with_allow_uncontained_local_workers(true),
            mcp_bridge: Some(McpBridge {
                command: "/bin/true".into(),
                args: Vec::new(),
            }),
            ..ClaudeConfig::default()
        },
    ] {
        let adapter = ClaudeCli::new(Arc::new(ProcfsHost), config);
        assert!(matches!(
            adapter.spawn(&key(), &rig.spec, &fresh_binding()).await,
            Err(PoolError::LaunchRefused(_))
        ));
    }
    assert!(rig.launches().is_empty());
}

fn model_script(events: &[&str]) -> String {
    let mut script = String::from(
        "#!/bin/sh\nwhile IFS= read -r line; do\ncase \"$line\" in *'\"type\":\"user\"'*) ;; *) continue ;; esac\n",
    );
    for event in events {
        script.push_str(&format!(
            "printf '%s\\n' '{}'\n",
            event.replace('\'', "'\\''")
        ));
    }
    script.push_str("done\n");
    script
}

async fn model_usage_after_turn(events: &[&str]) -> Vec<CallUsage> {
    let rig = Rig::new().await;
    rig.install_script(&model_script(events));
    let launch = rig
        .claude
        .spawn(&key(), &rig.spec, &fresh_binding())
        .await
        .unwrap();
    rig.deliver(&launch, &turn("intent-model", "turn-model", "hello"))
        .await;
    rig.recorder.settled("turn-model").await;
    rig.claude.terminate(&launch).await.unwrap();
    rig.recorder
        .take()
        .into_iter()
        .filter_map(|seen| match seen {
            Seen::Usage(id, sample) => {
                assert_eq!(id, "turn-model");
                sample.call
            }
            _ => None,
        })
        .collect()
}

const MODEL_USAGE: &str = r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":1200,"usage":{"input_tokens":100,"cache_creation_input_tokens":20,"cache_read_input_tokens":30,"output_tokens":7}}"#;

#[tokio::test]
async fn executed_model_is_the_provider_reported_init_model_not_the_requested_one() {
    let calls = model_usage_after_turn(&[
        r#"{"type":"system","subtype":"init","model":"claude-served"}"#,
        MODEL_USAGE,
    ])
    .await;
    let calls: Vec<_> = calls
        .iter()
        .map(|call| {
            (
                call.call_key.as_str(),
                call.model_key.as_str(),
                call.output_tokens,
            )
        })
        .collect();
    assert_eq!(calls, vec![("intent-model", "claude-served", 7)]);
    assert_ne!(calls[0].1, "claude-haiku-5-5");
}

#[tokio::test]
async fn omitted_model_is_reported_empty_never_the_requested_one() {
    let calls = model_usage_after_turn(&[MODEL_USAGE]).await;
    let calls: Vec<_> = calls
        .iter()
        .map(|call| (call.call_key.as_str(), call.model_key.as_str()))
        .collect();
    assert_eq!(calls, vec![("intent-model", "")]);
    assert_ne!(calls[0].1, "claude-haiku-5-5");
}

#[tokio::test]
async fn assistant_model_distinct_from_init_is_also_reported() {
    let calls = model_usage_after_turn(&[
        r#"{"type":"system","subtype":"init","model":"claude-served"}"#,
        r#"{"type":"assistant","message":{"role":"assistant","model":"claude-substituted","content":[{"type":"text","text":"hi"}]}}"#,
        MODEL_USAGE,
    ])
    .await;
    let calls: Vec<_> = calls
        .iter()
        .map(|call| {
            (
                call.call_key.as_str(),
                call.model_key.as_str(),
                call.output_tokens,
            )
        })
        .collect();
    assert_eq!(
        calls,
        vec![
            ("intent-model#model-1", "claude-served", 0),
            ("intent-model", "claude-substituted", 7),
        ],
        "both the init and assistant models reach settle, main token sample last"
    );
}
