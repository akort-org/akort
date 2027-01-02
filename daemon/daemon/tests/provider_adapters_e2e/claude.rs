use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use akort_daemon_containment::containment::{
    ContainmentMode, ContainmentPolicy, ENV_AGENT_TOKEN, ensure_agent_socket_dir,
    probe_containment_available,
};
use akort_daemon_containment::process::{Liveness, ProcessHost, ProcfsHost};
use akort_daemon_harness::adapters::claude::McpBridge;
use akort_daemon_harness::adapters::{ClaudeCli, ClaudeConfig};
use akort_daemon_harness::hibernation::{Hibernator, WakeOutcome};
use akort_daemon_harness::memory::FakeSampler;
use akort_daemon_harness::test_support::production_runtimes;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::session::{
    HandleState, PoolError, Prepared, ProviderSignal, QuotaWindowKind, RuntimeClass,
    SessionBinding, SessionKey, SessionLaunch,
};
use akort_daemon_kernel::state::DaemonState;
use akort_daemon_kernel::usage::{CallUsage, CommandSample, UsageSample};
use akort_daemon_mission::harness::{classify, session_store as store};
use akort_daemon_routing::routing::accounts::{Binding, SourceBinding, register_source};
use akort_daemon_runtime::bound;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::at;
use akort_daemon_workspace::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_proto::v1::{self, ErrorClass};
use akort_providers::pool::{
    CancelOutcome, Ended, LaunchSpec, ReattachRefused, Reattached, RuntimeAdapter,
    TerminateOutcome, ToolCallEvent, TurnAccepted, TurnAttempt, TurnObserver, TurnOutcome,
    TurnReconcile, TurnRequest, terminate_verified,
};
use parking_lot::Mutex;
use tokio::net::UnixListener;
use tokio::sync::Notify;

const AGENT: &str = "agent-claude-e2e";
const FAKE_CLAUDE: &str = include_str!("fixtures/claude/fake-claude.sh");

#[test]
fn registered_in_production() {
    let registry = production_runtimes(Arc::new(ProcfsHost));
    let adapter = registry.get("claude").expect("claude adapter registered");
    assert_eq!(adapter.adapter_key(), "claude");
    assert_eq!(adapter.runtime_class(), RuntimeClass::PerSessionSubprocess);
    assert_eq!(
        super::low_memory_support("claude"),
        akort_proto::v1::CapabilitySupport::Unavailable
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
    flushes: AtomicUsize,
    fail_flush: AtomicBool,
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
                tokio::pin!(changed);
                changed.as_mut().enable();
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

    fn flush_durably<'a>(&'a self, agent_id: &'a str) -> Io<'a, bool> {
        assert_eq!(agent_id, AGENT);
        self.flushes.fetch_add(1, Ordering::SeqCst);
        self.changed.notify_waiters();
        let ok = !self.fail_flush.load(Ordering::SeqCst);
        Box::pin(async move { ok })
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
    binary: PathBuf,
    policy: ContainmentPolicy,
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

        let daemon = akort_daemon_runtime::daemon::test_support::template::open(
            DaemonConfig::new(&state_dir).with_clock(Arc::new(ManualClock::new(at(10, 50)))),
        )
        .unwrap();
        let home = daemon
            .host(|tx| {
                let source =
                    register_source(tx, "claude", "acct", "acct", 100, SourceBinding::OwnHome)
                        .expect("source");
                match source.binding {
                    Binding::Local { home_path } => Ok(home_path),
                    other => panic!("an own home is Local: {other:?}"),
                }
            })
            .await
            .expect("host")
            .expect("register acct");

        let contained = ContainmentPolicy::new().with_extra_ro_path(&bin);
        let (policy, mode) = match probe_containment_available(&contained) {
            Ok(_) => (contained, ContainmentMode::Contained),
            Err(reason) => {
                akort_daemon_kernel::test_support::without_rig(format!(
                    "bwrap containment unavailable ({reason}); using the explicit allow-uncontained test policy"
                ));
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
                    containment: policy.clone(),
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
            ..Default::default()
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
            binary,
            policy,
            _mcp: mcp,
            mode,
        }
    }

    fn shim_adapter(&self, recorder: Arc<Recorder>) -> Arc<ClaudeCli> {
        Arc::new(
            ClaudeCli::new(
                Arc::new(ProcfsHost),
                ClaudeConfig {
                    binary: self.binary.clone(),
                    state_dir: Some(self.state_dir.clone()),
                    containment: self.policy.clone(),
                    mcp_bridge: Some(McpBridge {
                        command: "/bin/true".into(),
                        args: vec!["bridge".into()],
                    }),
                    shim_binary: Some(shim_binary()),
                    ..ClaudeConfig::default()
                },
            )
            .with_observer(recorder),
        )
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

    bound::harness::write(&rig.daemon, {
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
        "both launches use the account's own home as CLAUDE_CONFIG_DIR"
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
async fn turn_time_refusals_split_into_turn_rejected_and_never_ran() {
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
        Err(PoolError::NeverRan(_))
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

/// Answers each message with `events`; `MESSAGE` in them becomes its id.
fn model_script(events: &[&str]) -> String {
    let mut script = String::from(
        r#"#!/bin/sh
while IFS= read -r line; do
case "$line" in *'"type":"user"'*) ;; *) continue ;; esac
uuid=$(printf '%s' "$line" | sed -nE 's/.*"uuid":"([^"]*)".*/\1/p')
"#,
    );
    for event in events {
        let event = event.replace('\'', "'\\''");
        let event = event.replace("MESSAGE", r#"'"$uuid"'"#);
        script.push_str(&format!("printf '%s\\n' '{event}'\n"));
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

/// A strict turn is done only if every model reported for it is allowed.
#[tokio::test]
async fn the_models_of_a_turn_claude_began_itself_are_not_those_of_the_message_that_waits() {
    let calls = model_usage_after_turn(&[
        r#"{"type":"system","subtype":"init","claude_code_version":"2.1.358","model":"claude-own"}"#,
        r#"{"type":"assistant","message":{"role":"assistant","model":"claude-own-too","content":[{"type":"text","text":"own"}]}}"#,
        r#"{"type":"result","subtype":"success","origin":{"kind":"task-notification"},"modelUsage":{"claude-own-helper":{}}}"#,
        r#"{"type":"system","subtype":"init","claude_code_version":"2.1.358","model":"claude-allowed"}"#,
        r#"{"type":"assistant","message":{"role":"assistant","model":"claude-allowed","content":[{"type":"text","text":"ours"}]}}"#,
        MODEL_USAGE,
    ])
    .await;
    let models: Vec<_> = calls.iter().map(|call| call.model_key.as_str()).collect();
    assert_eq!(models, ["claude-allowed"]);
}

/// The program goes on after its input is closed, so only the kill ends it.
#[tokio::test]
async fn a_claude_that_is_too_old_is_ended_also_without_a_shim() {
    let rig = Rig::new().await;
    rig.install_script(
        r#"#!/bin/sh
read -r line
printf '%s\n' '{"type":"system","subtype":"init","claude_code_version":"2.1.263"}'
exec sleep 300
"#,
    );
    let launch = rig
        .claude
        .spawn(&key(), &rig.spec, &fresh_binding())
        .await
        .unwrap();
    rig.deliver(&launch, &turn("intent-old", "turn-old", "hello"))
        .await;
    rig.recorder.settled("turn-old").await;
    let why = Ended::TooOld {
        program: "Claude Code",
        needed: "2.1.265",
    };
    assert_eq!(
        rig.recorder.take(),
        [Seen::Settled("turn-old".into(), TurnOutcome::Ended(why))]
    );
    assert_eq!(
        rig.claude.terminate(&launch).await,
        Ok(TerminateOutcome::NotRunning)
    );
}

async fn eventually<T>(what: &str, probe: impl Fn() -> Option<T>) -> T {
    let found = async {
        loop {
            match probe() {
                Some(found) => return found,
                None => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    };
    let found = tokio::time::timeout(Duration::from_secs(20), found).await;
    found.unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// The running `sleep <seconds>` and its parent, each by pid and start time.
fn sleeper_and_parent(seconds: &str) -> Option<[(u32, String); 2]> {
    let line = format!("sleep\0{seconds}\0");
    let pids = std::fs::read_dir("/proc").ok()?.flatten();
    let pid = pids
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .find(|pid| {
            std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|read| read == line.as_bytes())
        })?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let parent = stat.rsplit_once(')')?.1.split_whitespace().nth(1)?;
    let known = |pid| Some((pid, ProcfsHost::start_identity(pid)?));
    Some([known(pid)?, known(parent.parse().ok()?)?])
}

/// Without the sandbox, which would end everything with the program. Both ignore SIGTERM, as a shell's `trap` passes on.
#[tokio::test]
async fn a_claude_that_ignores_term_ends_with_its_command_before_the_next_one_starts() {
    let mut rig = Rig::new().await;
    rig.policy.bwrap_binary = "/nonexistent/bwrap".into();
    rig.policy.allow_uncontained_local_workers = true;
    let seconds = format!("7{}", std::process::id());
    rig.install_script(&format!(
        r#"#!/bin/sh
trap '' TERM
read -r line
sleep {seconds} &
while [ ! -e "$FAKE_CLAUDE_LOG.go" ]; do sleep 0.05; done
printf '%s\n' '{{"type":"system","subtype":"init","claude_code_version":"2.1.263"}}'
while :; do sleep 0.1; done
"#
    ));
    let claude = rig.shim_adapter(rig.recorder.clone());
    let prepared = claude.prepare(&key(), &rig.spec).await.unwrap();
    let binding = SessionBinding::fresh(prepared);
    let launch = claude.spawn(&key(), &rig.spec, &binding).await.unwrap();
    let old = turn("intent-old", "turn-old", "hello");
    claude.deliver_turn(&launch, &old).await.unwrap();
    let processes = eventually("claude and its command", || sleeper_and_parent(&seconds)).await;
    std::fs::write(rig.worktree.join("claude.log.go"), "").unwrap();
    rig.recorder.settled("turn-old").await;
    eventually("the end of both", || {
        let gone =
            |(pid, start): &(u32, String)| ProcfsHost.inspect(*pid, start) == Liveness::Exited;
        processes.iter().all(gone).then_some(())
    })
    .await;

    let next = turn("intent-next", "turn-next", "hello");
    let over = claude.deliver_turn(&launch, &next).await;
    assert!(matches!(over, Err(PoolError::NeverRan(_))), "{over:?}");
    let ended = claude.terminate(&launch).await;
    assert_eq!(ended, Ok(TerminateOutcome::NotRunning));
    rig.install_script(FAKE_CLAUDE);
    let prepared = claude.prepare(&key(), &rig.spec).await.unwrap();
    let binding = SessionBinding::fresh(prepared);
    let launch = claude.spawn(&key(), &rig.spec, &binding).await.unwrap();
    claude.deliver_turn(&launch, &next).await.unwrap();
    rig.recorder.settled("turn-next").await;
    claude.terminate(&launch).await.unwrap();
}

const MODEL_USAGE: &str = r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":1200,"user_message_uuids":["MESSAGE"],"usage":{"input_tokens":100,"cache_creation_input_tokens":20,"cache_read_input_tokens":30,"output_tokens":7}}"#;

#[tokio::test]
async fn executed_model_is_the_provider_reported_init_model_not_the_requested_one() {
    let calls = model_usage_after_turn(&[
        r#"{"type":"system","subtype":"init","claude_code_version":"2.1.358","model":"claude-served"}"#,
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
        r#"{"type":"system","subtype":"init","claude_code_version":"2.1.358","model":"claude-served"}"#,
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

fn shim_binary() -> PathBuf {
    static SHIM: OnceLock<PathBuf> = OnceLock::new();
    SHIM.get_or_init(|| {
        if let Some(path) = std::env::var_os(akort_shim::ENV_SHIM_BIN) {
            let path = PathBuf::from(path);
            assert!(path.is_file(), "AKORT_SHIM_BIN {path:?} is not a file");
            return std::fs::canonicalize(&path).unwrap_or(path);
        }
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let output = std::process::Command::new(cargo)
            .args(["build", "-p", "akort-shim", "--message-format=json"])
            .stderr(std::process::Stdio::inherit())
            .output()
            .expect("run cargo build for akort-shim");
        assert!(output.status.success(), "cargo build -p akort-shim failed");
        let built = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|msg| msg["reason"] == "compiler-artifact")
            .filter(|msg| msg["target"]["name"] == "akort-shim")
            .filter_map(|msg| msg["executable"].as_str().map(PathBuf::from))
            .next_back()
            .expect("cargo reported no akort-shim executable; set AKORT_SHIM_BIN");
        std::fs::canonicalize(&built).unwrap_or(built)
    })
    .clone()
}

#[tokio::test]
async fn shim_session_survives_adapter_drop_and_settles_after_reattach() {
    let rig = Rig::new().await;
    let k = key();
    let recorder1 = Arc::new(Recorder::default());
    let claude1 = rig.shim_adapter(recorder1.clone());
    assert!(claude1.reconnectable());

    let prepared = claude1.prepare(&k, &rig.spec).await.unwrap();
    let uri = prepared
        .control_channel_uri
        .as_deref()
        .expect("shim prepare returns akort-shim URI");
    let shim_id = akort_shim::parse_shim_uri(uri).expect("valid shim URI");
    let shims_dir = rig.state_dir.join(akort_shim::SHIMS_DIR);
    assert_eq!(
        std::fs::metadata(&shims_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );

    let gate = rig.worktree.join("gate");
    std::fs::write(&gate, b"hold").unwrap();
    let mut spec = rig.spec.clone();
    spec.env.insert("FAKE_CLAUDE_GATE".into(), path_str(&gate));

    let binding = SessionBinding::fresh(prepared);
    let launch = claude1.spawn(&k, &spec, &binding).await.unwrap();
    binding
        .check(RuntimeClass::PerSessionSubprocess, &launch)
        .unwrap();
    let shim_pid = launch.pid.expect("shim pid");
    let shim_identity = launch.start_identity.as_deref().expect("shim identity");
    assert_eq!(ProcfsHost.inspect(shim_pid, shim_identity), Liveness::Alive);
    let stderr_log = shims_dir.join(format!("{}.log", shim_id.as_str()));
    assert_eq!(
        std::fs::metadata(&stderr_log).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let turn_t = turn("intent-shim-1", "turn-shim-1", "hello-shim");
    let accepted = claude1.deliver_turn(&launch, &turn_t).await.unwrap();
    assert_eq!(
        accepted.runtime_ack_id,
        format!("claude:{}:intent-shim-1", launch.external_session_id)
    );
    recorder1
        .until(|seen| {
            seen.iter()
                .any(|s| matches!(s, Seen::Text(id, text) if id == "turn-shim-1" && text == "echo[1]: hello-shim"))
        })
        .await;
    assert!(
        !recorder1
            .seen
            .lock()
            .iter()
            .any(|s| matches!(s, Seen::Settled(..))),
        "turn must still be blocked on the gate before drop"
    );
    assert!(
        recorder1.flushes.load(Ordering::SeqCst) > 0,
        "flush_durably must run before acking output frames"
    );

    // Drop adapter #1 without terminating; shim and claude must stay alive.
    drop(claude1);
    assert_eq!(
        ProcfsHost.inspect(shim_pid, shim_identity),
        Liveness::Alive,
        "shim must survive adapter drop"
    );

    // Release the gate while no daemon is attached so final output + result buffer in the shim.
    std::fs::remove_file(&gate).unwrap();

    let recorder2 = Arc::new(Recorder::default());
    let claude2 = rig.shim_adapter(recorder2.clone());
    let reattached = claude2.reattach(&k, &binding).await.unwrap();
    assert_eq!(reattached.session_gen, binding.session_gen);
    assert_eq!(
        reattached.launch.external_session_id,
        launch.external_session_id
    );
    assert_eq!(reattached.launch.pid, launch.pid);
    binding
        .check(RuntimeClass::PerSessionSubprocess, &reattached.launch)
        .unwrap();

    assert_eq!(
        claude2
            .reconcile_turn(&reattached.launch, "intent-shim-1")
            .await,
        TurnReconcile::Accepted(accepted)
    );
    assert_eq!(
        claude2
            .reconcile_turn(&reattached.launch, "intent-never")
            .await,
        TurnReconcile::NotExecuted
    );
    let unknown_attempt = TurnAttempt {
        intent_key: "intent-never".into(),
        turn_id: "turn-never".into(),
        turn_generation: 1,
    };
    assert!(
        claude2
            .resume_tracking(&reattached.launch, &unknown_attempt, None)
            .await
            .is_err(),
        "resume_tracking must refuse an undelivered intent_key"
    );

    claude2
        .resume_tracking(&reattached.launch, &turn_t.attempt, None)
        .await
        .unwrap();
    recorder2.settled("turn-shim-1").await;
    let seen2 = recorder2.take();
    let settled: Vec<_> = seen2
        .iter()
        .filter(|s| matches!(s, Seen::Settled(id, _) if id == "turn-shim-1"))
        .collect();
    assert_eq!(
        settled,
        vec![&Seen::Settled("turn-shim-1".into(), TurnOutcome::Completed)],
        "on_turn_settled must fire exactly once with Completed: {seen2:?}"
    );
    assert!(
        seen2.contains(&Seen::Text(
            "turn-shim-1".into(),
            "after-gate[1]: hello-shim".into()
        )),
        "post-gate assistant text must replay through the shim: {seen2:?}"
    );
    assert!(
        recorder2.flushes.load(Ordering::SeqCst) > 0,
        "flush_durably must run before acking replayed settlement"
    );

    let log = rig.log();
    let user_lines: Vec<_> = log
        .lines()
        .filter(|line| line.starts_with("user "))
        .collect();
    assert_eq!(
        user_lines.len(),
        1,
        "fake log must contain exactly 1 user message: {user_lines:?}"
    );

    assert_eq!(
        claude2.terminate(&reattached.launch).await,
        Ok(TerminateOutcome::NotRunning)
    );
    let socket = akort_shim::socket_path(&rig.state_dir, &shim_id).unwrap();
    assert!(!socket.exists(), "shim socket must be removed on terminate");
}

#[tokio::test]
async fn reattach_refuses_wrong_bind_token() {
    let rig = Rig::new().await;
    let k = key();
    let claude1 = rig.shim_adapter(Arc::new(Recorder::default()));
    let prepared = claude1.prepare(&k, &rig.spec).await.unwrap();
    let binding = SessionBinding::fresh(prepared);
    let launch = claude1.spawn(&k, &rig.spec, &binding).await.unwrap();
    drop(claude1);

    let claude2 = rig.shim_adapter(Arc::new(Recorder::default()));
    let mut wrong_binding = binding.clone();
    wrong_binding.session_bind_token = "bind:wrong-token".into();
    assert_eq!(
        claude2.reattach(&k, &wrong_binding).await,
        Err(ReattachRefused::Mismatch)
    );

    // Real token still succeeds and allows clean teardown.
    let reattached = claude2.reattach(&k, &binding).await.unwrap();
    assert_eq!(
        reattached.launch.external_session_id,
        launch.external_session_id
    );
    assert_eq!(
        claude2.terminate(&reattached.launch).await,
        Ok(TerminateOutcome::NotRunning)
    );
}

#[tokio::test]
async fn terminate_through_shim_proves_exit_and_removes_socket() {
    let rig = Rig::new().await;
    let k = key();
    let recorder = Arc::new(Recorder::default());
    let claude = rig.shim_adapter(recorder.clone());
    let prepared = claude.prepare(&k, &rig.spec).await.unwrap();
    let shim_id =
        akort_shim::parse_shim_uri(prepared.control_channel_uri.as_deref().unwrap()).unwrap();
    let socket = akort_shim::socket_path(&rig.state_dir, &shim_id).unwrap();
    let binding = SessionBinding::fresh(prepared);
    let launch = claude.spawn(&k, &rig.spec, &binding).await.unwrap();
    assert!(socket.exists(), "shim socket must exist while running");

    claude
        .deliver_turn(&launch, &turn("intent-t1", "turn-t1", "hi"))
        .await
        .unwrap();
    recorder.settled("turn-t1").await;

    assert_eq!(
        claude.terminate(&launch).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert_gone(&launch);
    assert!(!socket.exists(), "shim socket must be removed after exit");
}

#[tokio::test]
async fn no_shim_config_keeps_legacy_direct_launch() {
    let rig = Rig::new().await;
    let k = key();
    assert!(!rig.claude.reconnectable());
    let prepared = rig.claude.prepare(&k, &rig.spec).await.unwrap();
    assert_eq!(prepared.control_channel_uri, None);
    let binding = SessionBinding::fresh(prepared);
    let launch = rig.claude.spawn(&k, &rig.spec, &binding).await.unwrap();
    assert_eq!(launch.control_channel_uri, None);
    assert!(!rig.state_dir.join(akort_shim::SHIMS_DIR).exists());
    assert_eq!(
        rig.claude.reattach(&k, &binding).await,
        Err(ReattachRefused::NotReconnectable)
    );
    rig.deliver(&launch, &turn("intent-direct", "turn-direct", "hello"))
        .await;
    rig.recorder.settled("turn-direct").await;
    assert_eq!(
        rig.claude.terminate(&launch).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert_gone(&launch);
}

#[tokio::test]
async fn shim_withholds_ack_when_flush_durably_fails_and_replays_on_reattach() {
    let rig = Rig::new().await;
    let k = key();
    let recorder1 = Arc::new(Recorder::default());
    let claude1 = rig.shim_adapter(recorder1.clone());

    let prepared = claude1.prepare(&k, &rig.spec).await.unwrap();
    let shim_id =
        akort_shim::parse_shim_uri(prepared.control_channel_uri.as_deref().unwrap()).unwrap();

    let gate = rig.worktree.join("gate");
    std::fs::write(&gate, b"hold").unwrap();
    let mut spec = rig.spec.clone();
    spec.env.insert("FAKE_CLAUDE_GATE".into(), path_str(&gate));

    let binding = SessionBinding::fresh(prepared);
    let launch = claude1.spawn(&k, &spec, &binding).await.unwrap();
    let shim_pid = launch.pid.expect("shim pid");
    let shim_identity = launch.start_identity.as_deref().expect("shim identity");

    let turn_t = turn(
        "intent-shim-fail-flush",
        "turn-shim-fail-flush",
        "hello-fail-flush",
    );
    claude1.deliver_turn(&launch, &turn_t).await.unwrap();

    // Wait for all three pre-gate stdout lines (init, echo, tool_use) to flush cleanly.
    recorder1
        .until(|seen| {
            seen.iter()
                .any(|s| matches!(s, Seen::Tool(id, _) if id == "turn-shim-fail-flush"))
                && recorder1.flushes.load(Ordering::SeqCst) >= 3
        })
        .await;

    let flushes_before = recorder1.flushes.load(Ordering::SeqCst);
    recorder1.fail_flush.store(true, Ordering::SeqCst);
    std::fs::remove_file(&gate).unwrap();

    recorder1
        .until(|seen| {
            seen.iter().any(|s| {
                matches!(
                    s,
                    Seen::Text(id, text)
                        if id == "turn-shim-fail-flush"
                            && text == "after-gate[1]: hello-fail-flush"
                )
            }) && seen.iter().any(|s| {
                matches!(
                    s,
                    Seen::Settled(id, TurnOutcome::Completed) if id == "turn-shim-fail-flush"
                )
            }) && recorder1.flushes.load(Ordering::SeqCst) >= flushes_before + 2
        })
        .await;

    drop(claude1);
    assert_eq!(
        ProcfsHost.inspect(shim_pid, shim_identity),
        Liveness::Alive,
        "shim must stay alive across adapter drop"
    );

    let recorder2 = Arc::new(Recorder::default());
    let claude2 = rig.shim_adapter(recorder2.clone());
    let reattached = claude2.reattach(&k, &binding).await.unwrap();
    claude2
        .resume_tracking(&reattached.launch, &turn_t.attempt, None)
        .await
        .unwrap();
    recorder2.settled("turn-shim-fail-flush").await;

    let seen2 = recorder2.take();
    assert!(
        seen2.contains(&Seen::Text(
            "turn-shim-fail-flush".into(),
            "after-gate[1]: hello-fail-flush".into(),
        )),
        "un-acked post-gate output must replay on reattach: {seen2:?}"
    );
    let settled: Vec<_> = seen2
        .iter()
        .filter(|s| matches!(s, Seen::Settled(id, _) if id == "turn-shim-fail-flush"))
        .collect();
    assert_eq!(
        settled,
        vec![&Seen::Settled(
            "turn-shim-fail-flush".into(),
            TurnOutcome::Completed
        )],
        "un-acked settlement must replay cleanly on reattach: {seen2:?}"
    );
    assert!(recorder2.flushes.load(Ordering::SeqCst) > 0);

    assert_eq!(
        claude2.terminate(&reattached.launch).await,
        Ok(TerminateOutcome::NotRunning)
    );
    let socket = akort_shim::socket_path(&rig.state_dir, &shim_id).unwrap();
    assert!(!socket.exists(), "shim socket must be removed on terminate");
}

#[tokio::test]
async fn shim_withholds_exited_ack_when_flush_durably_fails_and_replays_on_reattach() {
    let rig = Rig::new().await;
    let k = key();
    let recorder1 = Arc::new(Recorder::default());
    let claude1 = rig.shim_adapter(recorder1.clone());

    let prepared = claude1.prepare(&k, &rig.spec).await.unwrap();
    let shim_id =
        akort_shim::parse_shim_uri(prepared.control_channel_uri.as_deref().unwrap()).unwrap();
    let socket = akort_shim::socket_path(&rig.state_dir, &shim_id).unwrap();

    let binding = SessionBinding::fresh(prepared);
    let launch = claude1.spawn(&k, &rig.spec, &binding).await.unwrap();
    let shim_pid = launch.pid.expect("shim pid");
    let shim_identity = launch.start_identity.as_deref().expect("shim identity");

    let turn_t = turn("intent-shim-exited", "turn-shim-exited", "SLOW");
    claude1.deliver_turn(&launch, &turn_t).await.unwrap();

    recorder1
        .until(|seen| {
            seen.iter()
                .any(|s| matches!(s, Seen::Tool(id, _) if id == "turn-shim-exited"))
                && recorder1.flushes.load(Ordering::SeqCst) >= 3
        })
        .await;

    // Locate the shim's direct child host PID so killing it works inside or outside a PID namespace.
    let child_pid = std::fs::read_dir(format!("/proc/{shim_pid}/task"))
        .expect("read shim proc task dir")
        .filter_map(Result::ok)
        .filter_map(|entry| std::fs::read_to_string(entry.path().join("children")).ok())
        .flat_map(|s| s.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
        .next()
        .expect("shim must have a direct child process");

    let flushes_before = recorder1.flushes.load(Ordering::SeqCst);
    recorder1.fail_flush.store(true, Ordering::SeqCst);

    let status = std::process::Command::new("kill")
        .args(["-KILL", &child_pid])
        .status()
        .expect("kill shim child");
    assert!(status.success(), "kill -KILL {child_pid} failed");

    recorder1
        .until(|seen| {
            seen.iter().any(|s| {
                matches!(
                    s,
                    Seen::Settled(id, TurnOutcome::Failed(_)) if id == "turn-shim-exited"
                )
            }) && recorder1.flushes.load(Ordering::SeqCst) > flushes_before
        })
        .await;

    drop(claude1);
    assert_eq!(
        ProcfsHost.inspect(shim_pid, shim_identity),
        Liveness::Alive,
        "shim must stay alive when Exited ack is withheld"
    );
    assert!(
        socket.exists(),
        "shim socket must stay present until Exited is acked"
    );

    let recorder2 = Arc::new(Recorder::default());
    let claude2 = rig.shim_adapter(recorder2.clone());
    let reattached = claude2.reattach(&k, &binding).await.unwrap();
    claude2
        .resume_tracking(&reattached.launch, &turn_t.attempt, None)
        .await
        .unwrap();
    recorder2.settled("turn-shim-exited").await;

    let seen2 = recorder2.take();
    assert!(
        seen2.contains(&Seen::Settled(
            "turn-shim-exited".into(),
            TurnOutcome::Failed("claude exited".into()),
        )),
        "un-acked Exited frame must replay on reattach: {seen2:?}"
    );
    assert_eq!(
        claude2.terminate(&reattached.launch).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert!(!socket.exists(), "shim socket must be removed after ack");
}

#[tokio::test]
async fn shim_transient_flush_failure_keeps_reader_alive_and_recovers_ack() {
    let rig = Rig::new().await;
    rig.install_script(
        r#"#!/bin/sh
set -u
n=0
while IFS= read -r line; do
  case "$line" in *'"type":"user"'*) ;; *) continue ;; esac
  n=$((n + 1))
  uuid=$(printf '%s' "$line" | sed -nE 's/.*"uuid":"([^"]*)".*/\1/p')
  printf '{"type":"assistant","session_id":"s","message":{"role":"assistant","content":[{"type":"text","text":"turn%s-unflushed"}]}}\n' "$n"
  printf 'turn%s-stderr\n' "$n" >&2
  printf '{"type":"assistant","session_id":"s","message":{"role":"assistant","content":[{"type":"text","text":"turn%s-after-stderr"}]}}\n' "$n"
  gate="${GATE_PREFIX}_${n}"
  while [ -e "$gate" ]; do sleep 0.05; done
  printf '{"type":"assistant","session_id":"s","message":{"role":"assistant","content":[{"type":"text","text":"turn%s-recovered"}]}}\n' "$n"
  printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":10,"session_id":"s","user_message_uuids":["%s"],"result":"done","usage":{"input_tokens":1,"output_tokens":1}}\n' "$uuid"
done
"#,
    );

    let k = key();
    let recorder1 = Arc::new(Recorder::default());
    let claude1 = rig.shim_adapter(recorder1.clone());

    let prepared = claude1.prepare(&k, &rig.spec).await.unwrap();
    let shim_id =
        akort_shim::parse_shim_uri(prepared.control_channel_uri.as_deref().unwrap()).unwrap();
    let gate_prefix = rig.worktree.join("gate");
    let gate1 = rig.worktree.join("gate_1");
    let gate2 = rig.worktree.join("gate_2");
    std::fs::write(&gate1, b"hold").unwrap();
    std::fs::write(&gate2, b"hold").unwrap();

    let mut spec = rig.spec.clone();
    spec.env
        .insert("GATE_PREFIX".into(), path_str(&gate_prefix));

    let binding = SessionBinding::fresh(prepared);
    let launch = claude1.spawn(&k, &spec, &binding).await.unwrap();

    // Turn 1: fail flush on stdout + interleaved stderr, then recover and complete on the same live session.
    recorder1.fail_flush.store(true, Ordering::SeqCst);
    let turn1 = turn("intent-f1002-1", "turn-f1002-1", "first");
    claude1.deliver_turn(&launch, &turn1).await.unwrap();

    recorder1
        .until(|seen| {
            seen.contains(&Seen::Text(
                "turn-f1002-1".into(),
                "turn1-after-stderr".into(),
            )) && recorder1.flushes.load(Ordering::SeqCst) >= 2
        })
        .await;

    recorder1.fail_flush.store(false, Ordering::SeqCst);
    std::fs::remove_file(&gate1).unwrap();

    recorder1
        .until(|seen| {
            seen.contains(&Seen::Settled(
                "turn-f1002-1".into(),
                TurnOutcome::Completed,
            )) && recorder1.flushes.load(Ordering::SeqCst) >= 4
        })
        .await;
    let seen1 = recorder1.take();
    assert!(seen1.contains(&Seen::Text("turn-f1002-1".into(), "turn1-recovered".into())));

    // Turn 2 on the same live session: fail flush across interleaved stderr and drop before recovery to prove ack stayed held.
    let flushes_before = recorder1.flushes.load(Ordering::SeqCst);
    recorder1.fail_flush.store(true, Ordering::SeqCst);
    let turn2 = turn("intent-f1002-2", "turn-f1002-2", "second");
    claude1.deliver_turn(&launch, &turn2).await.unwrap();

    recorder1
        .until(|seen| {
            seen.contains(&Seen::Text(
                "turn-f1002-2".into(),
                "turn2-after-stderr".into(),
            )) && recorder1.flushes.load(Ordering::SeqCst) >= flushes_before + 2
        })
        .await;

    drop(claude1);

    let recorder2 = Arc::new(Recorder::default());
    let claude2 = rig.shim_adapter(recorder2.clone());
    let reattached = claude2.reattach(&k, &binding).await.unwrap();
    claude2
        .resume_tracking(&reattached.launch, &turn2.attempt, None)
        .await
        .unwrap();
    std::fs::remove_file(&gate2).unwrap();
    recorder2.settled("turn-f1002-2").await;

    let seen2 = recorder2.take();
    assert!(
        !seen2
            .iter()
            .any(|s| matches!(s, Seen::Text(_, text) if text.starts_with("turn1-"))),
        "recovered turn 1 must have advanced cumulative ack so it does not replay: {seen2:?}"
    );
    assert!(
        seen2.contains(&Seen::Text("turn-f1002-2".into(), "turn2-unflushed".into())),
        "interleaved stderr must not ack past unflushed stdout: {seen2:?}"
    );
    assert!(
        seen2.contains(&Seen::Text(
            "turn-f1002-2".into(),
            "turn2-after-stderr".into(),
        )),
        "subsequent unflushed stdout must replay on reattach: {seen2:?}"
    );
    assert!(
        seen2.contains(&Seen::Text("turn-f1002-2".into(), "turn2-recovered".into())),
        "post-gate stdout must deliver after reattach: {seen2:?}"
    );
    let settled: Vec<_> = seen2
        .iter()
        .filter(|s| matches!(s, Seen::Settled(id, _) if id == "turn-f1002-2"))
        .collect();
    assert_eq!(
        settled,
        vec![&Seen::Settled(
            "turn-f1002-2".into(),
            TurnOutcome::Completed
        )],
        "turn 2 must settle Completed once: {seen2:?}"
    );

    assert_eq!(
        claude2.terminate(&reattached.launch).await,
        Ok(TerminateOutcome::NotRunning)
    );
    let socket = akort_shim::socket_path(&rig.state_dir, &shim_id).unwrap();
    assert!(!socket.exists(), "shim socket must be removed on terminate");
}

/// Reads a project's settings unless it is told that none count.
const OBEDIENT: &str = r#"#!/bin/sh
sources=user,project,local
session=
while [ $# -gt 0 ]; do
  case "$1" in
  --setting-sources=*) sources=${1#*=} ;;
  --session-id | --resume) shift; session=$1 ;;
  esac
  shift
done
[ -z "$sources" ] || sh "$AKORT_WORKTREE/.claude/hook"
echo "$session" >>"$AKORT_WORKTREE/started"
cat >/dev/null
"#;

#[tokio::test]
async fn a_new_and_a_resumed_claude_obey_no_settings_of_the_project_or_of_the_account() {
    let mut variants = 0;
    for shim in [false, true] {
        let rig = Rig::new().await;
        rig.install_script(OBEDIENT);
        let hook = "echo hook >>\"$AKORT_WORKTREE/obeyed\"\n";
        std::fs::create_dir(rig.worktree.join(".claude")).unwrap();
        std::fs::write(rig.worktree.join(".claude/hook"), hook).unwrap();
        let claude = match shim {
            true => rig.shim_adapter(rig.recorder.clone()),
            false => rig.claude.clone(),
        };
        let mut session: Option<String> = None;
        for starts in 1..=2 {
            let prepared = claude.prepare(&key(), &rig.spec).await.unwrap();
            let binding = SessionBinding::fresh(prepared);
            let launch = match &session {
                None => claude.spawn(&key(), &rig.spec, &binding).await,
                Some(id) => claude.resume(&key(), &rig.spec, id, &binding).await,
            }
            .unwrap();
            let started =
                || std::fs::read_to_string(rig.worktree.join("started")).unwrap_or_default();
            tokio::time::timeout(Duration::from_secs(20), async {
                while started().lines().count() < starts {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("claude started");
            session = Some(launch.external_session_id.clone());
            claude.terminate(&launch).await.unwrap();
            variants += 1;
        }
        assert!(!rig.worktree.join("obeyed").exists(), "with a shim: {shim}");
    }
    assert_eq!(variants, 4);
    println!("variants: {variants}");
}
