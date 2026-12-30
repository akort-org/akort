use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use akort_daemon_authz::agent_tokens::next_pin_generation;
use akort_daemon_containment::containment::{
    ContainmentMode, ContainmentPolicy, ENV_AGENT_TOKEN, ENV_MCP_SOCK, probe_containment_available,
};
use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_harness::adapters::claude::McpBridge;
use akort_daemon_harness::adapters::{CodexAppServer, CodexConfig};
use akort_daemon_harness::agent_sockets::{AgentSockets, WithAgentSockets};
use akort_daemon_harness::test_support::production_runtimes;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::session::{
    PoolError, Prepared, ProviderSignal, RuntimeClass, SessionBinding, SessionKey, SessionLaunch,
    new_bind_token,
};
use akort_daemon_kernel::usage::{CommandSample, UsageSample};
use akort_daemon_mcp::mcp::{ExternalMcpPool, McpGateway, McpTokenAuthority, MintTokenSpec};
use akort_daemon_mission::harness::classify;
use akort_daemon_routing::routing::accounts::{SourceBinding, register_source};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::{at, ids};
use akort_proto::v1::{self, ErrorClass};
use akort_providers::agent_endpoint::agent_mcp_endpoint;
use akort_providers::pool::{
    CancelOutcome, LaunchSpec, ReattachRefused, RuntimeAdapter, TerminateOutcome, TurnAccepted,
    TurnAttempt, TurnObserver, TurnOutcome, TurnReconcile, TurnRequest,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::common;

const ACCOUNT: &str = "acct-codex";
const MOCK_APP_SERVER: &str = include_str!("fixtures/codex/mock-app-server.py");

#[test]
fn registered_in_production() {
    let registry = production_runtimes(Arc::new(ProcfsHost));
    let adapter = registry.get("codex").expect("codex adapter registered");
    assert_eq!(adapter.adapter_key(), "codex");
    assert_eq!(adapter.runtime_class(), RuntimeClass::Multiplexed);
    assert_eq!(
        super::low_memory_support("codex"),
        v1::CapabilitySupport::Supported
    );
    assert!(adapter.reconnectable());
}

/// Real bubblewrap when this host has it, else the explicit override the claude e2e also falls back to.
fn containment() -> (ContainmentPolicy, ContainmentMode) {
    static PROBED: OnceLock<ContainmentMode> = OnceLock::new();
    let policy = ContainmentPolicy::new();
    let mode = *PROBED.get_or_init(|| match probe_containment_available(&policy) {
        Ok(_) => ContainmentMode::Contained,
        Err(reason) => {
            println!(
                "codex e2e: bwrap containment unavailable ({reason}); using the explicit allow-uncontained test policy"
            );
            ContainmentMode::UncontainedOverride
        }
    });
    match mode {
        ContainmentMode::Contained => (policy, mode),
        ContainmentMode::UncontainedOverride => {
            (policy.with_allow_uncontained_local_workers(true), mode)
        }
    }
}

/// A scratch root (`s` daemon state, `w` worktree) whose mock hosts are killed on drop; hosts would otherwise outlive the test.
struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let path = PathBuf::from(format!("/tmp/akx-{label}-{}", &id[id.len() - 10..]));
        std::fs::create_dir_all(path.join("w")).unwrap();
        let scratch = Self(path);
        common::write_program(&scratch.mock(), MOCK_APP_SERVER);
        scratch
    }

    /// Outside any checkout, because containment refuses to mount a worker CLI from inside one.
    fn mock(&self) -> PathBuf {
        self.0.join("mock-app-server.py")
    }

    fn state_dir(&self) -> PathBuf {
        self.0.join("s")
    }

    fn config(&self) -> CodexConfig {
        CodexConfig {
            binary: self.mock(),
            state_dir: self.state_dir().join("codex"),
            startup_timeout: Duration::from_secs(20),
            request_timeout: Duration::from_secs(10),
            containment: containment().0,
            ..CodexConfig::default()
        }
    }

    fn adapter(&self, recorder: &Arc<Recorder>) -> CodexAppServer {
        CodexAppServer::new(Arc::new(ProcfsHost), self.config()).with_observer(recorder.clone())
    }

    fn adapter_with(
        &self,
        recorder: &Arc<Recorder>,
        tweak: impl FnOnce(&mut CodexConfig),
    ) -> CodexAppServer {
        let mut config = self.config();
        tweak(&mut config);
        CodexAppServer::new(Arc::new(ProcfsHost), config).with_observer(recorder.clone())
    }

    fn spec(&self) -> LaunchSpec {
        LaunchSpec {
            cwd: self.0.join("w"),
            ..LaunchSpec::default()
        }
    }

    /// Every host's daemon-private instance dir, `s/codex/<instance_id>`, across all agents.
    fn host_dirs(&self) -> Vec<PathBuf> {
        entries(self.state_dir().join("codex"))
    }

    /// Every sandbox-visible socket dir, `s/agent-home/<agent>/cx/<id>`, across all agents.
    fn socket_dirs(&self) -> Vec<PathBuf> {
        entries(self.state_dir().join("agent-home"))
            .into_iter()
            .flat_map(|agent| entries(agent.join("cx")))
            .filter(|dir| dir.join("app.sock").exists())
            .collect()
    }

    /// The daemon-private instance dir `uri`'s `#<instance_id>` names.
    fn meta_dir(&self, uri: &str) -> PathBuf {
        let (_, instance_id) = uri
            .rsplit_once('#')
            .expect("a codex host URI names its instance");
        self.state_dir().join("codex").join(instance_id)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for dir in self.host_dirs() {
            let record = host_record(&dir);
            let socket = record["socket"].as_str().map(PathBuf::from);
            if let (Some(pid), Some(socket)) = (host_pid_in(&dir), socket) {
                kill_mock(pid, socket.parent().unwrap());
            }
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn entries(dir: PathBuf) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect()
}

/// The sandbox-visible dir holding `uri`'s control socket, where the mock host writes its own logs.
fn socket_dir(uri: &str) -> PathBuf {
    let base = uri.split_once('#').map_or(uri, |(base, _)| base);
    Path::new(base.strip_prefix("unix://").unwrap())
        .parent()
        .unwrap()
        .to_path_buf()
}

fn host_record(dir: &Path) -> serde_json::Value {
    std::fs::read(dir.join("host.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// The host's own pid as akortd recorded it: the bubblewrap leader when contained, never a pid-namespace-local one.
fn host_pid_in(dir: &Path) -> Option<u32> {
    host_record(dir)["pid"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok())
}

fn mock_alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        !stat
            .rsplit_once(')')
            .unwrap()
            .1
            .trim_start()
            .starts_with('Z')
    })
}

/// SIGKILLs a mock this test started, only after its argv proves it serves `dir`'s socket.
fn kill_mock(pid: u32, dir: &Path) {
    signal_mock(pid, dir, rustix::process::Signal::KILL);
}

/// SIGSTOPs the host leader (this process's child) and blocks until it is stopped, so a later SIGTERM stays pending.
fn stop_mock(pid: u32, dir: &Path) {
    use rustix::process::{Pid, PidfdFlags, WaitId, WaitIdOptions, pidfd_open, waitid};
    signal_mock(pid, dir, rustix::process::Signal::STOP);
    let pidfd = pidfd_open(Pid::from_raw(pid as i32).unwrap(), PidfdFlags::empty()).unwrap();
    waitid(
        WaitId::PidFd(std::os::fd::AsFd::as_fd(&pidfd)),
        WaitIdOptions::STOPPED | WaitIdOptions::NOWAIT,
    )
    .unwrap();
}

fn signal_mock(pid: u32, dir: &Path, signal: rustix::process::Signal) {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let socket = dir.join("app.sock");
    if !String::from_utf8_lossy(&cmdline).contains(&*socket.to_string_lossy()) {
        return;
    }
    if let Some(pid) = rustix::process::Pid::from_raw(pid as i32) {
        let _ = rustix::process::kill_process(pid, signal);
    }
}

fn turn_starts(uri: &str, intent_key: &str) -> usize {
    std::fs::read_to_string(socket_dir(uri).join("requests.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|request| {
            request["method"] == "turn/start"
                && request["params"]["clientUserMessageId"] == intent_key
        })
        .count()
}

fn requests(uri: &str, method: &str) -> Vec<serde_json::Value> {
    std::fs::read_to_string(socket_dir(uri).join("requests.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|request| request["method"] == method)
        .collect()
}

fn key(agent_id: &str) -> SessionKey {
    SessionKey {
        agent_id: agent_id.into(),
        harness_key: "codex".into(),
        provider_key: "openai".into(),
        account_key: ACCOUNT.into(),
    }
}

fn attempt(name: &str) -> TurnAttempt {
    TurnAttempt {
        intent_key: format!("intent-{name}"),
        turn_id: format!("turn-{name}"),
        turn_generation: 1,
    }
}

fn turn(attempt: &TurnAttempt, text: &str) -> TurnRequest {
    TurnRequest {
        attempt: attempt.clone(),
        thread_id: "thread".into(),
        text: text.into(),
        replay: None,
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    Text(String, String),
    Tool(String, String),
    Command(String),
    FileEdit(String, u64),
    Usage(UsageSample),
    /// Usage reported through `on_attempt_usage`, with the attempt's turn id.
    AttemptUsage(String),
    ProviderError(String, ProviderSignal),
    Settled(String, TurnOutcome),
}

struct Recorder {
    seen: Mutex<Vec<(String, Seen)>>,
    changed: Notify,
    /// While closed, `on_text` records the delta and then waits, stalling the session's pump.
    gate: tokio::sync::watch::Sender<bool>,
    /// Stands in for the committed per-thread totals the ledger keeps; shared by recorders of one daemon lifetime.
    marks: Arc<Mutex<std::collections::BTreeMap<(String, String), u64>>>,
}

impl Recorder {
    /// A recorder of a restarted daemon: nothing seen yet, the committed totals kept.
    fn reopened(&self) -> Arc<Self> {
        Arc::new(Self {
            marks: self.marks.clone(),
            ..Self::default()
        })
    }
}

impl Default for Recorder {
    fn default() -> Self {
        Self {
            seen: Mutex::default(),
            changed: Notify::new(),
            gate: tokio::sync::watch::channel(true).0,
            marks: Arc::default(),
        }
    }
}

impl Recorder {
    fn push(&self, agent_id: &str, seen: Seen) {
        self.seen.lock().push((agent_id.to_owned(), seen));
        self.changed.notify_waiters();
    }

    fn seen(&self) -> Vec<(String, Seen)> {
        self.seen.lock().clone()
    }

    async fn until(&self, done: impl Fn(&[(String, Seen)]) -> bool) {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let changed = self.changed.notified();
                if done(&self.seen.lock()) {
                    return;
                }
                changed.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("observer never saw the expected events: {:?}", self.seen()));
    }

    async fn settled(&self, turn_id: &str) -> TurnOutcome {
        self.until(|seen| {
            seen.iter()
                .any(|(_, s)| matches!(s, Seen::Settled(id, _) if id == turn_id))
        })
        .await;
        self.seen()
            .into_iter()
            .find_map(|(_, s)| match s {
                Seen::Settled(id, outcome) if id == turn_id => Some(outcome),
                _ => None,
            })
            .unwrap()
    }

    async fn first_text(&self, turn_id: &str) {
        self.until(|seen| {
            seen.iter()
                .any(|(_, s)| matches!(s, Seen::Text(id, _) if id == turn_id))
        })
        .await;
    }

    fn text_of(&self, turn_id: &str) -> String {
        self.seen()
            .into_iter()
            .filter_map(|(_, s)| match s {
                Seen::Text(id, delta) if id == turn_id => Some(delta),
                _ => None,
            })
            .collect()
    }

    fn settles_of(&self, turn_id: &str) -> usize {
        self.seen()
            .iter()
            .filter(|(_, s)| matches!(s, Seen::Settled(id, _) if id == turn_id))
            .count()
    }
}

impl TurnObserver for Recorder {
    fn on_usage<'a>(&'a self, agent_id: &'a str, sample: UsageSample) -> Io<'a, ()> {
        Box::pin(async move { self.push(agent_id, Seen::Usage(sample)) })
    }

    fn on_attempt_usage<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        sample: UsageSample,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            self.push(agent_id, Seen::AttemptUsage(attempt.turn_id.clone()));
            self.push(agent_id, Seen::Usage(sample));
        })
    }

    fn on_thread_watermark<'a>(
        &'a self,
        _agent_id: &'a str,
        _attempt: &'a TurnAttempt,
        account_key: &'a str,
        thread_id: &'a str,
        total: u64,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            let mut marks = self.marks.lock();
            let mark = marks
                .entry((account_key.into(), thread_id.into()))
                .or_default();
            *mark = (*mark).max(total);
        })
    }

    fn thread_watermark<'a>(&'a self, account_key: &'a str, thread_id: &'a str) -> Io<'a, u64> {
        Box::pin(async move {
            self.marks
                .lock()
                .get(&(account_key.to_owned(), thread_id.to_owned()))
                .copied()
                .unwrap_or(0)
        })
    }

    fn on_provider_error<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        signal: ProviderSignal,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            self.push(
                agent_id,
                Seen::ProviderError(attempt.turn_id.clone(), signal),
            )
        })
    }

    fn on_file_edit<'a>(
        &'a self,
        agent_id: &'a str,
        path: &'a str,
        changed_loc: u64,
    ) -> Io<'a, ()> {
        Box::pin(async move { self.push(agent_id, Seen::FileEdit(path.into(), changed_loc)) })
    }

    fn on_command<'a>(&'a self, agent_id: &'a str, sample: CommandSample) -> Io<'a, ()> {
        Box::pin(async move { self.push(agent_id, Seen::Command(sample.command)) })
    }

    fn on_text<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        delta: &'a str,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            self.push(agent_id, Seen::Text(attempt.turn_id.clone(), delta.into()));
            let _ = self.gate.subscribe().wait_for(|open| *open).await;
        })
    }

    fn on_tool_call<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        call: akort_providers::pool::ToolCallEvent,
    ) -> Io<'a, ()> {
        Box::pin(async move { self.push(agent_id, Seen::Tool(attempt.turn_id.clone(), call.name)) })
    }

    fn on_turn_settled<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        outcome: TurnOutcome,
    ) -> Io<'a, ()> {
        Box::pin(
            async move { self.push(agent_id, Seen::Settled(attempt.turn_id.clone(), outcome)) },
        )
    }
}

async fn spawn_session(
    adapter: &CodexAppServer,
    scratch: &Scratch,
    key: &SessionKey,
    tweak: impl FnOnce(SessionBinding) -> SessionBinding,
) -> (SessionBinding, SessionLaunch) {
    let prepared = adapter.prepare(key, &scratch.spec()).await.unwrap();
    let binding = tweak(SessionBinding::fresh(prepared));
    let launch = adapter.spawn(key, &scratch.spec(), &binding).await.unwrap();
    binding.check(RuntimeClass::Multiplexed, &launch).unwrap();
    (binding, launch)
}

fn expected_echo(text: &str) -> String {
    text.split_whitespace()
        .enumerate()
        .map(|(i, word)| format!("{word}#{i} "))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_agents_run_in_separate_hosts_with_interleaved_streams() {
    let scratch = Scratch::new("cx-mux");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let (a, b) = (key("agent-a"), key("agent-b"));
    let (binding_a, la) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let (_, lb) = spawn_session(&adapter, &scratch, &b, |b| b).await;
    assert_ne!(
        la.control_channel_uri, lb.control_channel_uri,
        "two agents never share one sandboxed host"
    );
    assert_ne!(la.external_session_id, lb.external_session_id);
    assert_eq!(
        (
            la.pid,
            la.start_identity.as_ref(),
            la.process_group_token.as_ref()
        ),
        (None, None, None)
    );
    assert_eq!(scratch.host_dirs().len(), 2, "one host per agent");
    assert_eq!(adapter.containment_mode(&la), Some(containment().1));
    let (_, la2) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    assert_eq!(
        la2.control_channel_uri, la.control_channel_uri,
        "one agent's sessions multiplex its own host"
    );
    assert_ne!(la2.external_session_id, la.external_session_id);
    assert_eq!(scratch.host_dirs().len(), 2);
    for (agent, launch) in [("agent-a", &la), ("agent-b", &lb)] {
        let dir = socket_dir(launch.control_channel_uri.as_deref().unwrap());
        assert!(
            dir.starts_with(scratch.state_dir().join("agent-home").join(agent)),
            "{dir:?} is not in {agent}'s home"
        );
    }

    let text_a = "alpha beta gamma delta epsilon zeta eta theta tool";
    let text_b = "one two three four five six seven eight edit";
    let (ta, tb) = (attempt("a1"), attempt("b1"));
    let (turn_a, turn_b) = (turn(&ta, text_a), turn(&tb, text_b));
    let (acked_a, acked_b) = tokio::join!(
        adapter.deliver_turn(&la, &turn_a),
        adapter.deliver_turn(&lb, &turn_b),
    );
    let (acked_a, acked_b) = (acked_a.unwrap(), acked_b.unwrap());
    assert_ne!(acked_a.runtime_ack_id, acked_b.runtime_ack_id);
    assert_eq!(recorder.settled("turn-a1").await, TurnOutcome::Completed);
    assert_eq!(recorder.settled("turn-b1").await, TurnOutcome::Completed);

    assert_eq!(recorder.text_of("turn-a1"), expected_echo(text_a));
    assert_eq!(recorder.text_of("turn-b1"), expected_echo(text_b));
    let seen = recorder.seen();
    let text_agents: Vec<&str> = seen
        .iter()
        .filter(|(_, s)| matches!(s, Seen::Text(..)))
        .map(|(agent, _)| agent.as_str())
        .collect();
    for (agent, s) in &seen {
        if let Seen::Text(turn_id, _) = s {
            assert_eq!(
                agent,
                if turn_id == "turn-a1" {
                    "agent-a"
                } else {
                    "agent-b"
                }
            );
        }
    }
    let switches = text_agents.windows(2).filter(|w| w[0] != w[1]).count();
    assert!(switches >= 2, "streams did not interleave: {text_agents:?}");
    assert!(seen.contains(&(
        "agent-a".into(),
        Seen::Tool("turn-a1".into(), "shell".into())
    )));
    assert!(seen.contains(&("agent-a".into(), Seen::Command("echo hi".into()))));
    assert!(seen.contains(&("agent-b".into(), Seen::FileEdit("src/lib.rs".into(), 3))));
    for agent in ["agent-a", "agent-b"] {
        assert!(
            seen.iter().any(|(who, s)| who == agent
                && matches!(s, Seen::Usage(u) if u.context_tokens > 100 && u.cumulative_input_tokens >= u.context_tokens)),
            "no usage for {agent}: {seen:?}"
        );
    }
    let usage_a = seen
        .iter()
        .find_map(|(who, s)| match s {
            Seen::Usage(u) if who == "agent-a" => Some(u.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        usage_a.session,
        Some(a.sample_session(binding_a.session_gen))
    );
    let call = usage_a.call.expect("codex reports per-call tokens");
    assert_eq!(call.call_key, "intent-a1");
    assert_eq!(call.uncached_input_tokens, 100 + text_a.len() as u64);
    assert_eq!(call.output_tokens, text_a.split_whitespace().count() as u64);

    let retried = adapter.deliver_turn(&la, &turn(&ta, text_a)).await.unwrap();
    assert_eq!(retried, acked_a);
    let uri = la.control_channel_uri.as_deref().unwrap();
    assert_eq!(
        turn_starts(uri, "intent-a1"),
        1,
        "a retried intent was replayed"
    );
    assert_eq!(
        adapter.reconcile_turn(&la, "intent-a1").await,
        TurnReconcile::Accepted(acked_a)
    );
    assert_eq!(
        adapter.reconcile_turn(&la, "intent-never").await,
        TurnReconcile::NotExecuted
    );
    assert_eq!(recorder.settles_of("turn-a1"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeated_usage_snapshot_is_counted_once_across_turns() {
    let scratch = Scratch::new("cx-resend");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let mut calls = Vec::new();
    for (name, text) in [("r1", "hello resend"), ("r2", "again")] {
        let attempt = attempt(name);
        adapter
            .deliver_turn(&launch, &turn(&attempt, text))
            .await
            .unwrap();
        let turn_id = format!("turn-{name}");
        assert_eq!(recorder.settled(&turn_id).await, TurnOutcome::Completed);
        let call = recorder
            .seen
            .lock()
            .iter()
            .filter_map(|(_, seen)| match seen {
                Seen::Usage(usage) => usage.call.clone(),
                _ => None,
            })
            .find(|call| call.call_key == attempt.intent_key)
            .expect("usage for the turn");
        calls.push((
            call.uncached_input_tokens,
            call.cached_read_tokens,
            call.output_tokens,
        ));
    }
    assert_eq!(
        calls,
        [(100 + 12, 0, 2), (100 + 5, 0, 1)],
        "the resent snapshot (same last, unchanged total) adds nothing, in its turn or the next"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_interrupts_the_running_turn() {
    let scratch = Scratch::new("cx-cancel");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let slow = attempt("slow");
    adapter
        .deliver_turn(&launch, &turn(&slow, "slow stream"))
        .await
        .unwrap();
    recorder.first_text("turn-slow").await;
    adapter.cancel_turn(&launch, &slow).await.unwrap();
    assert_eq!(recorder.settled("turn-slow").await, TurnOutcome::Cancelled);
    let unknown = attempt("never-delivered");
    adapter.cancel_turn(&launch, &unknown).await.unwrap();

    let next = attempt("after");
    adapter
        .deliver_turn(&launch, &turn(&next, "still here"))
        .await
        .unwrap();
    assert_eq!(recorder.settled("turn-after").await, TurnOutcome::Completed);
    assert_eq!(recorder.settles_of("turn-slow"), 1);
    assert_eq!(
        adapter.cancel_turn(&launch, &next).await,
        Ok(()),
        "cancelling a settled turn is a benign race"
    );

    let rejected = attempt("rejected");
    let refused = adapter
        .deliver_turn(&launch, &turn(&rejected, "reject this"))
        .await;
    assert!(
        matches!(refused, Err(PoolError::TurnRejected(_))),
        "{refused:?}"
    );
    assert_eq!(
        adapter.reconcile_turn(&launch, "intent-rejected").await,
        TurnReconcile::NotExecuted
    );

    let pinned = attempt("pinned");
    adapter
        .deliver_turn(&launch, &turn(&pinned, "slow pinned"))
        .await
        .unwrap();
    recorder.first_text("turn-pinned").await;
    let refused = adapter.cancel_turn(&launch, &pinned).await;
    assert!(
        matches!(refused, Err(PoolError::TurnRejected(_))),
        "{refused:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_adapter_reattaches_to_the_still_running_host() {
    let scratch = Scratch::new("cx-reattach");
    let a = key("agent-a");
    let first_recorder = Arc::new(Recorder::default());
    let first = scratch.adapter(&first_recorder);
    let (binding, launch) = spawn_session(&first, &scratch, &a, |b| SessionBinding {
        resume_attempt_id: "resume-7".into(),
        session_gen: 4,
        ..b
    })
    .await;
    first
        .deliver_turn(&launch, &turn(&attempt("before"), "before restart"))
        .await
        .unwrap();
    assert_eq!(
        first_recorder.settled("turn-before").await,
        TurnOutcome::Completed
    );
    let uri = launch.control_channel_uri.clone().unwrap();
    let pid = host_pid_in(&scratch.meta_dir(&uri)).unwrap();
    drop(first);
    assert!(mock_alive(pid), "the detached host must outlive the daemon");

    let probe = scratch.adapter(&Arc::new(Recorder::default()));
    let unknown_token = SessionBinding {
        session_bind_token: new_bind_token(),
        ..binding.clone()
    };
    assert_eq!(
        probe.reattach(&a, &unknown_token).await,
        Err(ReattachRefused::Mismatch),
        "a host listing without the token never proves absence"
    );
    let silent_host = SessionBinding {
        control_channel_uri: Some("unix:///nonexistent/akort/app.sock".into()),
        ..binding.clone()
    };
    assert_eq!(
        probe.reattach(&a, &silent_host).await,
        Err(ReattachRefused::Mismatch),
        "a host that does not answer never proves absence"
    );
    let refusals = [
        SessionBinding {
            session_gen: 5,
            ..binding.clone()
        },
        SessionBinding {
            resume_attempt_id: "resume-other".into(),
            ..binding.clone()
        },
    ];
    for wrong in &refusals {
        assert_eq!(
            probe.reattach(&a, wrong).await,
            Err(ReattachRefused::Mismatch),
            "{wrong:?}"
        );
    }
    let no_channel = SessionBinding {
        control_channel_uri: None,
        ..binding.clone()
    };
    assert_eq!(
        probe.reattach(&a, &no_channel).await,
        Err(ReattachRefused::NotReconnectable)
    );
    drop(probe);

    let recorder = Arc::new(Recorder::default());
    let fresh = scratch.adapter(&recorder);
    let reattached = fresh.reattach(&a, &binding).await.unwrap();
    assert_eq!(reattached.session_gen, 4);
    assert_eq!(reattached.launch, launch);
    binding
        .check(RuntimeClass::Multiplexed, &reattached.launch)
        .unwrap();
    for wrong in &refusals[1..] {
        assert_eq!(
            fresh.reattach(&a, wrong).await,
            Err(ReattachRefused::Mismatch),
            "{wrong:?}"
        );
    }
    assert_eq!(
        scratch.host_dirs().len(),
        1,
        "reattach must not start a second host"
    );
    assert_eq!(host_pid_in(&scratch.meta_dir(&uri)), Some(pid));

    let after = attempt("after");
    fresh
        .deliver_turn(&reattached.launch, &turn(&after, "after restart"))
        .await
        .unwrap();
    assert_eq!(recorder.settled("turn-after").await, TurnOutcome::Completed);
    assert_eq!(
        recorder.text_of("turn-after"),
        expected_echo("after restart")
    );
    assert!(matches!(
        fresh
            .reconcile_turn(&reattached.launch, "intent-before")
            .await,
        TurnReconcile::Unknown(_)
    ));
    assert_eq!(
        fresh.prepare(&a, &scratch.spec()).await.unwrap(),
        Prepared {
            control_channel_uri: Some(uri)
        }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crashed_host_restarts_on_a_new_uri_and_refuses_the_old_binding() {
    let scratch = Scratch::new("cx-crash");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (binding, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let old_uri = launch.control_channel_uri.clone().unwrap();
    adapter
        .deliver_turn(&launch, &turn(&attempt("doomed"), "slow doomed"))
        .await
        .unwrap();
    recorder.first_text("turn-doomed").await;
    let dir = socket_dir(&old_uri);
    kill_mock(host_pid_in(&scratch.meta_dir(&old_uri)).unwrap(), &dir);
    assert!(matches!(
        recorder.settled("turn-doomed").await,
        TurnOutcome::Failed(_)
    ));
    let late = adapter
        .deliver_turn(&launch, &turn(&attempt("late"), "late"))
        .await;
    assert!(
        matches!(late, Err(PoolError::Launch(_))),
        "a dead host is transient: {late:?}"
    );

    let new_uri = adapter
        .prepare(&a, &scratch.spec())
        .await
        .unwrap()
        .control_channel_uri
        .unwrap();
    assert_ne!(new_uri, old_uri);
    assert_eq!(
        adapter.reattach(&a, &binding).await,
        Err(ReattachRefused::Mismatch)
    );
    let fresh = scratch.adapter(&Arc::new(Recorder::default()));
    assert_eq!(
        fresh.reattach(&a, &binding).await,
        Err(ReattachRefused::Mismatch)
    );
    let stale_spawn = adapter
        .spawn(
            &a,
            &scratch.spec(),
            &SessionBinding {
                session_bind_token: new_bind_token(),
                ..binding.clone()
            },
        )
        .await;
    assert!(
        stale_spawn.is_err(),
        "a binding prepared on the dead host must not spawn"
    );

    let (_, relaunched) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    assert_eq!(
        relaunched.control_channel_uri.as_deref(),
        Some(new_uri.as_str())
    );
    adapter
        .deliver_turn(&relaunched, &turn(&attempt("reborn"), "reborn host"))
        .await
        .unwrap();
    assert_eq!(
        recorder.settled("turn-reborn").await,
        TurnOutcome::Completed
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replacement_never_starts_while_the_old_host_runs() {
    let scratch = Scratch::new("cx-stuck");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter_with(&recorder, |config| {
        config.exit_grace = Duration::from_millis(300);
    });
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let old_uri = launch.control_channel_uri.clone().unwrap();
    let dir = socket_dir(&old_uri);
    let old = host_pid_in(&scratch.meta_dir(&old_uri)).unwrap();
    let hung = adapter
        .deliver_turn(&launch, &turn(&attempt("hangup"), "hangup"))
        .await;
    assert!(hung.is_err(), "the host hung up without replying: {hung:?}");
    // A contained host always dies on SIGTERM, so a stopped leader stands in for one that never exits.
    stop_mock(old, &dir);

    let blocked = adapter.prepare(&a, &scratch.spec()).await;
    assert!(
        matches!(&blocked, Err(PoolError::Launch(message)) if message.contains("exit")),
        "a replacement must wait for the old host to exit: {blocked:?}"
    );
    assert_eq!(scratch.host_dirs().len(), 1);
    assert!(
        mock_alive(old),
        "the stopped host cannot act on SIGTERM, so it still runs"
    );

    kill_mock(old, &dir);
    let new_uri = adapter
        .prepare(&a, &scratch.spec())
        .await
        .unwrap()
        .control_channel_uri
        .unwrap();
    assert_ne!(new_uri, old_uri);
    assert_eq!(scratch.host_dirs().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reattach_after_a_dropped_socket_keeps_the_same_live_host() {
    let scratch = Scratch::new("cx-relink");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (binding, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let uri = launch.control_channel_uri.clone().unwrap();
    let pid = host_pid_in(&scratch.meta_dir(&uri)).unwrap();
    let hung = adapter
        .deliver_turn(&launch, &turn(&attempt("hangup"), "hangup"))
        .await;
    assert!(hung.is_err(), "the host hung up without replying: {hung:?}");
    assert!(mock_alive(pid), "only the client socket dropped");

    let reattached = adapter.reattach(&a, &binding).await.unwrap();
    assert_eq!(
        reattached.launch.control_channel_uri.as_deref(),
        Some(uri.as_str())
    );
    assert!(
        mock_alive(pid),
        "reattach must never stop the host it relinked to"
    );
    assert_eq!(host_pid_in(&scratch.meta_dir(&uri)), Some(pid));
    assert_eq!(scratch.host_dirs().len(), 1);

    adapter
        .deliver_turn(
            &reattached.launch,
            &turn(&attempt("relinked"), "relinked host"),
        )
        .await
        .unwrap();
    assert_eq!(
        recorder.settled("turn-relinked").await,
        TurnOutcome::Completed
    );
    assert_eq!(
        recorder.text_of("turn-relinked"),
        expected_echo("relinked host")
    );
    assert!(mock_alive(pid));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_detached_terminate_is_not_running_only_on_the_hosts_proof() {
    let scratch = Scratch::new("cx-detached");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let (a, b) = (key("agent-a"), key("agent-b"));
    let (binding_a, la) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let (_, lb) = spawn_session(&adapter, &scratch, &b, |b| b).await;

    let detached = scratch.adapter(&Arc::new(Recorder::default()));
    assert_eq!(
        detached.terminate(&la).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert_eq!(
        scratch
            .adapter(&Arc::new(Recorder::default()))
            .reattach(&a, &binding_a)
            .await,
        Err(ReattachRefused::Absent)
    );
    let uri = lb.control_channel_uri.clone().unwrap();
    std::fs::remove_dir_all(scratch.meta_dir(&uri).join("bindings")).unwrap();
    assert!(
        matches!(
            detached.terminate(&lb).await,
            Err(PoolError::BindingMismatch(_))
        ),
        "a loaded thread whose record is gone is never NotRunning"
    );
}

/// The binding record file for `token` in the host's instance dir, found by its embedded token.
fn record_path(scratch: &Scratch, uri: &str, token: &str) -> PathBuf {
    std::fs::read_dir(scratch.meta_dir(uri).join("bindings"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            std::fs::read(path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .is_some_and(|record| record["session_bind_token"] == token)
        })
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attached_terminate_never_turns_an_unlisted_thread_into_absence() {
    let scratch = Scratch::new("cx-unlisted");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (binding, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let uri = launch.control_channel_uri.clone().unwrap();
    let path = record_path(&scratch, &uri, &binding.session_bind_token);
    let original = std::fs::read(&path).unwrap();
    let mut unlisted: serde_json::Value = serde_json::from_slice(&original).unwrap();
    unlisted["thread_id"] = "thread-the-host-no-longer-lists".into();
    std::fs::write(&path, serde_json::to_vec(&unlisted).unwrap()).unwrap();

    assert!(
        matches!(
            adapter.terminate(&launch).await,
            Err(PoolError::BindingMismatch(_))
        ),
        "a held binding whose session the host does not list is never NotRunning"
    );
    std::fs::write(&path, &original).unwrap();
    let fresh = scratch.adapter(&Arc::new(Recorder::default()));
    assert!(
        fresh.reattach(&a, &binding).await.is_ok(),
        "no unbound record was written"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_rpc_error_after_creation_never_proves_absence() {
    let scratch = Scratch::new("cx-starterr");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter_with(&recorder, |config| {
        config
            .env
            .insert("MOCK_START_ERROR_AFTER_CREATE".into(), "1".into());
    });
    let agent = key("agent-a");
    let spec = scratch.spec();
    let binding = SessionBinding::fresh(adapter.prepare(&agent, &spec).await.unwrap());
    let uri = binding.control_channel_uri.clone().unwrap();
    assert!(matches!(
        adapter.spawn(&agent, &spec, &binding).await,
        Err(PoolError::Launch(detail)) if detail.contains("internal error after registration")
    ));
    let marker = socket_dir(&uri).join("omit-thread-list");
    let created = std::fs::read_to_string(&marker).unwrap();

    assert_eq!(
        scratch.adapter(&recorder).reattach(&agent, &binding).await,
        Err(ReattachRefused::Mismatch),
        "an unlisted thread after an ambiguous RPC error is held, never absent"
    );
    std::fs::remove_file(&marker).unwrap();
    let live = scratch
        .adapter(&recorder)
        .reattach(&agent, &binding)
        .await
        .unwrap();
    assert_eq!(live.launch.external_session_id, created);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_record_whose_embedded_token_mismatches_is_never_absence() {
    let scratch = Scratch::new("cx-foreign");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (binding_a, la) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let (_, lb) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    assert_eq!(
        adapter.terminate(&lb).await,
        Ok(TerminateOutcome::NotRunning)
    );
    let uri = la.control_channel_uri.clone().unwrap();
    let foreign = std::fs::read(record_path(&scratch, &uri, &lb.session_bind_token)).unwrap();
    std::fs::write(record_path(&scratch, &uri, &la.session_bind_token), foreign).unwrap();

    let detached = scratch.adapter(&Arc::new(Recorder::default()));
    assert!(
        matches!(
            detached.terminate(&la).await,
            Err(PoolError::BindingMismatch(_))
        ),
        "another token's unbound record never proves this one gone"
    );
    assert_eq!(
        scratch
            .adapter(&Arc::new(Recorder::default()))
            .reattach(&a, &binding_a)
            .await,
        Err(ReattachRefused::Mismatch)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_loaded_thread_without_its_binding_record_is_never_absent() {
    let scratch = Scratch::new("cx-norecord");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (binding, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let uri = launch.control_channel_uri.clone().unwrap();
    std::fs::remove_dir_all(scratch.meta_dir(&uri).join("bindings")).unwrap();

    assert!(
        matches!(
            adapter.terminate(&launch).await,
            Err(PoolError::BindingMismatch(_))
        ),
        "an unbind the host cannot confirm never reports NotRunning"
    );
    let fresh = scratch.adapter(&Arc::new(Recorder::default()));
    assert_eq!(
        fresh.reattach(&a, &binding).await,
        Err(ReattachRefused::Mismatch),
        "the host still runs a thread tagged with the token"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminate_unbinds_one_session_and_resume_reloads_its_thread() {
    let scratch = Scratch::new("cx-term");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (binding_a, la) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let (binding_b, lb) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let uri = la.control_channel_uri.clone().unwrap();
    assert_eq!(lb.control_channel_uri.as_deref(), Some(uri.as_str()));
    let pid = host_pid_in(&scratch.meta_dir(&uri)).unwrap();

    assert_eq!(
        adapter.terminate(&la).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert!(
        mock_alive(pid),
        "terminate must never stop the agent's host"
    );
    assert!(
        adapter
            .deliver_turn(&la, &turn(&attempt("gone"), "gone"))
            .await
            .is_err()
    );
    assert!(matches!(
        adapter.reconcile_turn(&la, "intent-gone").await,
        TurnReconcile::Unknown(_)
    ));
    adapter
        .deliver_turn(&lb, &turn(&attempt("b"), "b lives"))
        .await
        .unwrap();
    assert_eq!(recorder.settled("turn-b").await, TurnOutcome::Completed);

    let fresh = scratch.adapter(&Arc::new(Recorder::default()));
    assert_eq!(
        fresh.reattach(&a, &binding_a).await,
        Err(ReattachRefused::Absent),
        "a verified unbind leaves the live host without the token"
    );
    assert!(fresh.reattach(&a, &binding_b).await.is_ok());
    drop(fresh);

    let prepared = adapter.prepare(&a, &scratch.spec()).await.unwrap();
    let resumed_binding = SessionBinding {
        session_gen: 2,
        ..SessionBinding::fresh(prepared)
    };
    let resumed = adapter
        .resume(
            &a,
            &scratch.spec(),
            &la.external_session_id,
            &resumed_binding,
        )
        .await
        .unwrap();
    resumed_binding
        .check(RuntimeClass::Multiplexed, &resumed)
        .unwrap();
    assert_eq!(resumed.external_session_id, la.external_session_id);
    let back = attempt("back");
    let accepted: TurnAccepted = adapter
        .deliver_turn(&resumed, &turn(&back, "back again"))
        .await
        .unwrap();
    assert_eq!(recorder.settled("turn-back").await, TurnOutcome::Completed);
    assert_eq!(
        adapter.reconcile_turn(&resumed, "intent-back").await,
        TurnReconcile::Accepted(accepted)
    );
    assert!(matches!(
        adapter.reconcile_turn(&resumed, "intent-other").await,
        TurnReconcile::Unknown(_)
    ));
    let prepared = adapter.prepare(&a, &scratch.spec()).await.unwrap();
    let lost = SessionBinding {
        session_gen: 3,
        ..SessionBinding::fresh(prepared)
    };
    let missing = adapter
        .resume(&a, &scratch.spec(), "no-such-thread", &lost)
        .await;
    assert!(
        matches!(missing, Err(PoolError::ResumeUnsupported(_))),
        "{missing:?}"
    );
    assert!(
        adapter.spawn(&a, &scratch.spec(), &lost).await.is_ok(),
        "handoff fallback spawns on the same binding"
    );
    assert_eq!(scratch.host_dirs().len(), 1);
}

fn usage_call(recorder: &Recorder, intent_key: &str) -> akort_daemon_kernel::usage::CallUsage {
    recorder
        .seen()
        .into_iter()
        .find_map(|(_, seen)| match seen {
            Seen::Usage(usage) => usage.call.filter(|call| call.call_key == intent_key),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no usage for {intent_key}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_is_reported_under_its_attempt() {
    let scratch = Scratch::new("cx-attempt-usage");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    for name in ["u1", "u2"] {
        adapter
            .deliver_turn(&launch, &turn(&attempt(name), "count me"))
            .await
            .unwrap();
        assert_eq!(
            recorder.settled(&format!("turn-{name}")).await,
            TurnOutcome::Completed
        );
    }
    let attempts: Vec<String> = recorder
        .seen()
        .into_iter()
        .filter_map(|(_, seen)| match seen {
            Seen::AttemptUsage(turn_id) => Some(turn_id),
            _ => None,
        })
        .collect();
    assert_eq!(attempts, ["turn-u1", "turn-u2"]);
    assert_eq!(usage_call(&recorder, "intent-u2").output_tokens, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_errors_are_classified_with_their_retry_evidence() {
    let scratch = Scratch::new("cx-errors");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let cases = [
        ("usage", ErrorClass::MacroQuotaExhausted),
        ("rate", ErrorClass::MicroRateLimit),
        ("net", ErrorClass::TransientNetwork),
        ("auth", ErrorClass::FatalConfig),
        ("overload", ErrorClass::ProviderOutage),
    ];
    for (kind, class) in cases {
        let attempt = attempt(kind);
        adapter
            .deliver_turn(&launch, &turn(&attempt, &format!("go fail:{kind}")))
            .await
            .unwrap();
        let outcome = recorder.settled(&attempt.turn_id).await;
        assert!(
            matches!(outcome, TurnOutcome::Failed(_)),
            "{kind}: {outcome:?}"
        );
        let seen = recorder.seen();
        let error_at = seen
            .iter()
            .position(|(_, s)| matches!(s, Seen::ProviderError(id, _) if *id == attempt.turn_id))
            .unwrap_or_else(|| panic!("{kind}: no provider error: {seen:?}"));
        let settled_at = seen
            .iter()
            .position(|(_, s)| matches!(s, Seen::Settled(id, _) if *id == attempt.turn_id))
            .unwrap();
        assert!(
            error_at < settled_at,
            "{kind}: the signal precedes the terminal event"
        );
        let Seen::ProviderError(_, signal) = &seen[error_at].1 else {
            unreachable!()
        };
        assert_eq!(classify(signal), class, "{kind}: {signal:?}");
        assert!(signal.reason_code.starts_with("codex:"));
        match kind {
            "usage" => {
                assert_eq!(signal.retry_after_ms, Some(51 * 3_600_000 + 300_000));
                assert!(signal.resets_at.is_some());
            }
            "rate" => assert_eq!(signal.retry_after_ms, Some(20_000)),
            _ => assert_eq!(signal.retry_after_ms, None),
        }
    }
    let healthy = attempt("healthy");
    adapter
        .deliver_turn(&launch, &turn(&healthy, "all good"))
        .await
        .unwrap();
    recorder.settled("turn-healthy").await;
    assert!(
        !recorder
            .seen()
            .iter()
            .any(|(_, s)| matches!(s, Seen::ProviderError(id, _) if id == "turn-healthy")),
        "a completed turn is no provider error"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_injects_into_the_running_turn_when_the_version_is_pinned() {
    let scratch = Scratch::new("cx-steer");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let uri = launch.control_channel_uri.clone().unwrap();
    let running = attempt("steered");
    adapter
        .deliver_turn(&launch, &turn(&running, "slow stream"))
        .await
        .unwrap();
    recorder.first_text("turn-steered").await;

    adapter
        .steer_turn(&launch, &running, "redirect now")
        .await
        .unwrap();
    recorder
        .until(|seen| {
            seen.iter().any(|(_, s)| {
                matches!(s, Seen::Text(id, delta) if id == "turn-steered" && delta.contains("steer<redirect now>"))
            })
        })
        .await;
    let steers = requests(&uri, "turn/steer");
    assert_eq!(steers.len(), 1);
    assert_eq!(
        Some(
            steers[0]["params"]["expectedTurnId"]
                .as_str()
                .unwrap()
                .to_owned()
        ),
        adapter.turn_identity(&launch, &running).await
    );

    let never = attempt("never-delivered");
    assert!(matches!(
        adapter.steer_turn(&launch, &never, "x").await,
        Err(PoolError::TurnRejected(_))
    ));
    adapter.cancel_turn(&launch, &running).await.unwrap();
    assert_eq!(
        recorder.settled("turn-steered").await,
        TurnOutcome::Cancelled
    );
    assert!(
        matches!(
            adapter.steer_turn(&launch, &running, "too late").await,
            Err(PoolError::TurnRejected(_))
        ),
        "a settled turn cannot be steered"
    );
    assert_eq!(requests(&uri, "turn/steer").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steer_is_unsupported_without_a_pin_or_below_it() {
    let scratch = Scratch::new("cx-nosteer");
    for pin in [None, Some((9, 0, 0))] {
        let recorder = Arc::new(Recorder::default());
        let adapter = scratch.adapter_with(&recorder, |config| config.steer_since = pin);
        let a = key("agent-a");
        let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
        let running = attempt("plain");
        adapter
            .deliver_turn(&launch, &turn(&running, "slow stream"))
            .await
            .unwrap();
        recorder.first_text("turn-plain").await;
        assert_eq!(
            adapter.steer_turn(&launch, &running, "redirect").await,
            Err(PoolError::Unsupported("steer_turn")),
            "pin {pin:?}"
        );
        let uri = launch.control_channel_uri.clone().unwrap();
        assert!(requests(&uri, "turn/steer").is_empty());
        adapter.cancel_turn(&launch, &running).await.unwrap();
        assert_eq!(recorder.settled("turn-plain").await, TurnOutcome::Cancelled);
        adapter.terminate(&launch).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_of_a_persisted_turn_id_after_reopen_is_proved_never_assumed() {
    let scratch = Scratch::new("cx-reopen-cancel");
    let a = key("agent-a");
    let first_recorder = Arc::new(Recorder::default());
    let first = scratch.adapter(&first_recorder);
    let (binding, launch) = spawn_session(&first, &scratch, &a, |b| b).await;
    let uri = launch.control_channel_uri.clone().unwrap();
    let (done, live) = (attempt("done"), attempt("live"));
    first
        .deliver_turn(&launch, &turn(&done, "quick"))
        .await
        .unwrap();
    assert_eq!(
        first_recorder.settled("turn-done").await,
        TurnOutcome::Completed
    );
    first
        .deliver_turn(&launch, &turn(&live, "slow stream"))
        .await
        .unwrap();
    first_recorder.first_text("turn-live").await;
    let done_id = first.turn_identity(&launch, &done).await.unwrap();
    let live_id = first.turn_identity(&launch, &live).await.unwrap();
    assert_ne!(done_id, live_id);
    assert_eq!(first.turn_identity(&launch, &attempt("other")).await, None);
    drop(first);

    let reopened = scratch.adapter(&Arc::new(Recorder::default()));
    assert_eq!(
        reopened
            .cancel_provider_turn(&launch, &live, &live_id)
            .await,
        CancelOutcome::Unknown,
        "no live session in this daemon"
    );
    assert_eq!(reopened.turn_identity(&launch, &live).await, None);

    reopened.reattach(&a, &binding).await.unwrap();
    assert_eq!(
        reopened.turn_identity(&launch, &live).await,
        None,
        "the reopened book is empty"
    );
    assert_eq!(
        reopened
            .cancel_provider_turn(&launch, &live, "no-such-turn")
            .await,
        CancelOutcome::Unknown
    );
    assert_eq!(
        reopened
            .cancel_provider_turn(&launch, &done, &done_id)
            .await,
        CancelOutcome::AlreadyTerminal
    );
    assert!(
        requests(&uri, "turn/interrupt").is_empty(),
        "nothing unproven or ended was interrupted"
    );

    assert_eq!(
        reopened
            .cancel_provider_turn(&launch, &live, &live_id)
            .await,
        CancelOutcome::Cancelled
    );
    let interrupts = requests(&uri, "turn/interrupt");
    assert_eq!(interrupts.len(), 1);
    assert_eq!(interrupts[0]["params"]["turnId"], live_id.as_str());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_tracking_adopts_a_persisted_turn_after_reopen() {
    let scratch = Scratch::new("cx-track");
    let a = key("agent-a");
    let first_recorder = Arc::new(Recorder::default());
    let first = scratch.adapter(&first_recorder);
    let (binding, launch) = spawn_session(&first, &scratch, &a, |b| b).await;
    let (quick, tracked) = (attempt("quick"), attempt("tracked"));
    first
        .deliver_turn(&launch, &turn(&quick, "quick"))
        .await
        .unwrap();
    assert_eq!(
        first_recorder.settled("turn-quick").await,
        TurnOutcome::Completed
    );
    first
        .deliver_turn(&launch, &turn(&tracked, "slow stream"))
        .await
        .unwrap();
    first_recorder.first_text("turn-tracked").await;
    let quick_id = first.turn_identity(&launch, &quick).await.unwrap();
    let tracked_id = first.turn_identity(&launch, &tracked).await.unwrap();
    drop(first);

    let recorder = Arc::new(Recorder::default());
    let reopened = scratch.adapter(&recorder);
    reopened.reattach(&a, &binding).await.unwrap();
    assert!(matches!(
        reopened.resume_tracking(&launch, &tracked, None).await,
        Err(PoolError::Unsupported(_))
    ));
    assert!(matches!(
        reopened
            .resume_tracking(&launch, &tracked, Some("no-such-turn"))
            .await,
        Err(PoolError::Launch(_))
    ));

    reopened
        .resume_tracking(&launch, &tracked, Some(&tracked_id))
        .await
        .unwrap();
    reopened
        .resume_tracking(&launch, &tracked, Some(&tracked_id))
        .await
        .unwrap();
    assert!(matches!(
        reopened
            .resume_tracking(&launch, &tracked, Some(&quick_id))
            .await,
        Err(PoolError::BindingMismatch(_))
    ));
    assert_eq!(
        reopened.turn_identity(&launch, &tracked).await.as_deref(),
        Some(tracked_id.as_str())
    );
    assert!(matches!(
        reopened.reconcile_turn(&launch, "intent-tracked").await,
        TurnReconcile::Accepted(_)
    ));

    reopened
        .resume_tracking(&launch, &quick, Some(&quick_id))
        .await
        .unwrap();
    assert_eq!(recorder.settled("turn-quick").await, TurnOutcome::Completed);
    reopened
        .resume_tracking(&launch, &quick, Some(&quick_id))
        .await
        .unwrap();
    assert_eq!(recorder.settles_of("turn-quick"), 1);

    reopened.cancel_turn(&launch, &tracked).await.unwrap();
    assert_eq!(
        recorder.settled("turn-tracked").await,
        TurnOutcome::Cancelled
    );
    assert_eq!(recorder.settles_of("turn-tracked"), 1);
}

async fn second_turn_usage(
    recorder: &Recorder,
    adapter: &CodexAppServer,
    launch: &SessionLaunch,
) -> akort_daemon_kernel::usage::CallUsage {
    let second = attempt("again");
    adapter
        .deliver_turn(launch, &turn(&second, "again replay"))
        .await
        .unwrap();
    assert_eq!(recorder.settled("turn-again").await, TurnOutcome::Completed);
    usage_call(recorder, "intent-again")
}

fn replay_off(config: &mut CodexConfig) {
    config.env.insert("MOCK_RESUME_REPLAY".into(), "0".into());
}

/// The second turn repeats the first one's snapshot under its own id (a replay arriving late); only its own call counts.
fn assert_own_call_only(call: &akort_daemon_kernel::usage::CallUsage) {
    assert_eq!(
        (call.uncached_input_tokens, call.output_tokens),
        (100 + "again replay".len() as u64, 2)
    );
}

async fn native_resume_baseline(replays_on_resume: bool) {
    let scratch = Scratch::new("cx-base-resume");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter_with(&recorder, |config| {
        if !replays_on_resume {
            replay_off(config)
        }
    });
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    adapter
        .deliver_turn(&launch, &turn(&attempt("first"), "first"))
        .await
        .unwrap();
    assert_eq!(recorder.settled("turn-first").await, TurnOutcome::Completed);
    adapter.terminate(&launch).await.unwrap();

    let prepared = adapter.prepare(&a, &scratch.spec()).await.unwrap();
    let binding = SessionBinding {
        session_gen: 2,
        ..SessionBinding::fresh(prepared)
    };
    let resumed = adapter
        .resume(&a, &scratch.spec(), &launch.external_session_id, &binding)
        .await
        .unwrap();
    assert_own_call_only(&second_turn_usage(&recorder, &adapter, &resumed).await);
}

async fn reattach_baseline(replays_on_resume: bool) {
    let scratch = Scratch::new("cx-base-reattach");
    let a = key("agent-a");
    let first_recorder = Arc::new(Recorder::default());
    let tweak = |config: &mut CodexConfig| {
        if !replays_on_resume {
            replay_off(config)
        }
    };
    let first = scratch.adapter_with(&first_recorder, tweak);
    let (binding, launch) = spawn_session(&first, &scratch, &a, |b| b).await;
    first
        .deliver_turn(&launch, &turn(&attempt("first"), "first"))
        .await
        .unwrap();
    assert_eq!(
        first_recorder.settled("turn-first").await,
        TurnOutcome::Completed
    );
    drop(first);

    let recorder = first_recorder.reopened();
    let reopened = scratch.adapter_with(&recorder, tweak);
    let reattached = reopened.reattach(&a, &binding).await.unwrap();
    assert_own_call_only(&second_turn_usage(&recorder, &reopened, &reattached.launch).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_usage_baseline_kept() {
    native_resume_baseline(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_usage_baseline_kept_without_a_replay() {
    native_resume_baseline(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reattached_usage_baseline_kept() {
    reattach_baseline(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reattached_usage_baseline_kept_without_a_replay() {
    reattach_baseline(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreported_executed_model_is_empty_never_the_requested_model() {
    let scratch = Scratch::new("cx-unreported-model");
    let script = scratch.0.join("mock-without-model.py");
    let source = MOCK_APP_SERVER.replacen("\"model\": params.get(\"model\") or \"mock\", ", "", 1);
    assert_ne!(
        source, MOCK_APP_SERVER,
        "mock must report a model by default"
    );
    common::write_program(&script, source);
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter_with(&recorder, |config| config.binary = script);
    let a = key("agent-a");
    let spec = LaunchSpec {
        model: Some("gpt-6.2".into()),
        ..scratch.spec()
    };
    let binding = SessionBinding::fresh(adapter.prepare(&a, &spec).await.unwrap());
    let launch = adapter.spawn(&a, &spec, &binding).await.unwrap();
    binding.check(RuntimeClass::Multiplexed, &launch).unwrap();
    let running = attempt("model");
    adapter
        .deliver_turn(&launch, &turn(&running, "say hi"))
        .await
        .unwrap();
    assert_eq!(recorder.settled("turn-model").await, TurnOutcome::Completed);
    let uri = launch.control_channel_uri.clone().unwrap();
    assert_eq!(
        requests(&uri, "thread/start")[0]["params"]["model"],
        "gpt-6.2"
    );
    let call = usage_call(&recorder, "intent-model");
    assert_eq!(call.model_key, "", "requested gpt-6.2 is never echoed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_notification_burst_past_the_bound_never_starves_a_reply() {
    let scratch = Scratch::new("cx-burst");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter_with(&recorder, |config| {
        config.ingress_bytes = 16 * 1024;
        config.ingress_spill_bytes = 512 * 1024;
    });
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let running = attempt("burst");
    recorder.gate.send_replace(false);
    adapter
        .deliver_turn(&launch, &turn(&running, "slow burst"))
        .await
        .unwrap();
    recorder.first_text("turn-burst").await;

    // The pump is stalled and the 128 KiB burst is past the 16 KiB bound, yet this reply still arrives.
    adapter
        .steer_turn(&launch, &running, "redirect")
        .await
        .expect("a reply queued behind the burst is still read");

    recorder.gate.send_replace(true);
    recorder
        .until(|seen| {
            ["steer<redirect>", "burst#15"].iter().all(|marker| {
                seen.iter().any(|(_, s)| {
                    matches!(s, Seen::Text(id, delta) if id == "turn-burst" && delta.contains(marker))
                })
            })
        })
        .await;
    let text = recorder.text_of("turn-burst");
    let burst: Vec<&str> = text
        .split(' ')
        .filter(|word| word.starts_with("burst#"))
        .collect();
    assert_eq!(
        burst.iter().take(16).copied().collect::<Vec<_>>(),
        (0..16).map(|i| format!("burst#{i}")).collect::<Vec<_>>(),
        "no delta of the burst was lost or reordered"
    );
    assert_eq!(text.matches('x').count(), 16 * 8192);
    adapter.cancel_turn(&launch, &running).await.unwrap();
    assert_eq!(recorder.settled("turn-burst").await, TurnOutcome::Cancelled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_past_the_spill_bound_drops_the_connection_not_events() {
    let scratch = Scratch::new("cx-spill");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter_with(&recorder, |config| {
        config.ingress_bytes = 16 * 1024;
        config.ingress_spill_bytes = 32 * 1024;
        config.exit_grace = Duration::from_millis(50);
    });
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let running = attempt("flood");
    recorder.gate.send_replace(false);
    adapter
        .deliver_turn(&launch, &turn(&running, "slow burst"))
        .await
        .unwrap();
    recorder.first_text("turn-flood").await;
    let steered = adapter.steer_turn(&launch, &running, "redirect").await;
    assert!(
        steered.is_err(),
        "the reply cannot outrun a flood past the spill bound: {steered:?}"
    );
    recorder.gate.send_replace(true);
    let _ = adapter.terminate(&launch).await;
    assert!(
        !recorder
            .seen()
            .iter()
            .any(|(_, s)| matches!(s, Seen::Settled(..))),
        "a dropped connection proves nothing about the turn"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminate_with_a_running_turn_reports_no_terminal() {
    let scratch = Scratch::new("cx-term-open");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let uri = launch.control_channel_uri.clone().unwrap();
    let pid = host_pid_in(&scratch.meta_dir(&uri)).unwrap();
    let open = attempt("open");
    adapter
        .deliver_turn(&launch, &turn(&open, "slow stream"))
        .await
        .unwrap();
    recorder.first_text("turn-open").await;
    // Terminate only unsubscribes and joins the pump; the shared host keeps running the turn.
    adapter.terminate(&launch).await.unwrap();
    assert!(mock_alive(pid));
    assert_eq!(recorder.settles_of("turn-open"), 0);
    assert!(requests(&uri, "turn/interrupt").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_turn_status_is_never_terminal() {
    let scratch = Scratch::new("cx-status");
    let a = key("agent-a");
    let first_recorder = Arc::new(Recorder::default());
    let first = scratch.adapter(&first_recorder);
    let (binding, launch) = spawn_session(&first, &scratch, &a, |b| b).await;
    let uri = launch.control_channel_uri.clone().unwrap();
    let (weird, after) = (attempt("weird"), attempt("after"));
    first
        .deliver_turn(&launch, &turn(&weird, "status:mystery"))
        .await
        .unwrap();
    first
        .deliver_turn(&launch, &turn(&after, "plain"))
        .await
        .unwrap();
    assert_eq!(
        first_recorder.settled("turn-after").await,
        TurnOutcome::Completed
    );
    assert_eq!(
        first_recorder.settles_of("turn-weird"),
        0,
        "the unknown status ended nothing"
    );
    let weird_id = first.turn_identity(&launch, &weird).await.unwrap();
    assert_eq!(
        first.cancel_provider_turn(&launch, &weird, &weird_id).await,
        CancelOutcome::Unknown
    );
    drop(first);

    let recorder = Arc::new(Recorder::default());
    let reopened = scratch.adapter(&recorder);
    reopened.reattach(&a, &binding).await.unwrap();
    assert!(matches!(
        reopened
            .resume_tracking(&launch, &weird, Some(&weird_id))
            .await,
        Err(PoolError::Launch(_))
    ));
    assert_eq!(reopened.turn_identity(&launch, &weird).await, None);
    assert_eq!(
        reopened
            .cancel_provider_turn(&launch, &weird, &weird_id)
            .await,
        CancelOutcome::Unknown
    );
    assert!(requests(&uri, "turn/interrupt").is_empty());
    assert_eq!(recorder.settles_of("turn-weird"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_turn_start_is_classified_before_acceptance() {
    let scratch = Scratch::new("cx-reject");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let limited = attempt("limited");
    let refused = adapter
        .deliver_turn(&launch, &turn(&limited, "go reject:usage"))
        .await;
    assert!(
        matches!(&refused, Err(PoolError::Refused { error, .. }) if matches!(**error, PoolError::TurnRejected(_))),
        "a turn/start error response is a typed refusal: {refused:?}"
    );
    let signal = recorder
        .seen()
        .into_iter()
        .find_map(|(_, seen)| match seen {
            Seen::ProviderError(id, signal) if id == "turn-limited" => Some(signal),
            _ => None,
        })
        .expect("the rejection is reported through on_provider_error");
    assert_eq!(classify(&signal), ErrorClass::MacroQuotaExhausted);
    assert_eq!(signal.retry_after_ms, Some(51 * 3_600_000 + 300_000));
    assert_eq!(
        recorder.settles_of("turn-limited"),
        0,
        "it was never accepted"
    );
    assert_eq!(
        adapter.reconcile_turn(&launch, "intent-limited").await,
        TurnReconcile::NotExecuted
    );

    let plain = attempt("plain");
    let refused = adapter
        .deliver_turn(&launch, &turn(&plain, "reject this"))
        .await;
    assert!(matches!(refused, Err(PoolError::TurnRejected(_))));
    assert!(
        !recorder
            .seen()
            .iter()
            .any(|(_, s)| matches!(s, Seen::ProviderError(id, _) if id == "turn-plain")),
        "a rejection without provider evidence is not a provider error"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_records_stay_outside_the_sandbox_and_decoys_there_change_nothing() {
    let scratch = Scratch::new("cx-private");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (binding, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let uri = launch.control_channel_uri.clone().unwrap();
    let (meta, sandboxed) = (scratch.meta_dir(&uri), socket_dir(&uri));
    let agent_home = scratch.state_dir().join("agent-home");
    assert!(meta.join("host.json").is_file());
    assert!(meta.join("bindings").is_dir());
    assert!(meta.join("app-server.log").is_file());
    assert!(
        !meta.starts_with(&agent_home),
        "{meta:?} is sandbox-reachable"
    );
    assert!(sandboxed.starts_with(agent_home.join("agent-a")));
    assert_eq!(scratch.socket_dirs(), std::slice::from_ref(&sandboxed));
    let mock_outputs = ["requests.jsonl", "cli.json", "mcp.jsonl", "bridge.stderr"];
    for entry in entries(sandboxed.clone()) {
        let name = entry.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(
            name == "app.sock" || mock_outputs.contains(&name.as_str()),
            "{name} in the sandbox-writable socket dir"
        );
    }
    let real_record = std::fs::read(meta.join("host.json")).unwrap();

    // What a compromised worker can do to the one dir it can write: forge records and plant symlinks.
    let victim = scratch.0.join("victim");
    std::fs::create_dir_all(&victim).unwrap();
    let decoy = json!({
        "socket": sandboxed.join("app.sock"),
        "pid": std::process::id(),
        "start_identity": "forged",
        "account_key": ACCOUNT,
        "agent_id": "agent-a",
        "contained": false,
        "worktree": "/",
    });
    std::fs::write(sandboxed.join("host.json"), decoy.to_string()).unwrap();
    std::os::unix::fs::symlink(&victim, sandboxed.join("bindings")).unwrap();
    let forged_unbind = json!({
        "resume_attempt_id": binding.resume_attempt_id,
        "session_gen": binding.session_gen,
        "session_bind_token": binding.session_bind_token,
        "control_channel_uri": uri,
        "thread_id": launch.external_session_id,
        "unbound": true,
    });
    for name in std::fs::read_dir(meta.join("bindings")).unwrap().flatten() {
        std::fs::write(victim.join(name.file_name()), forged_unbind.to_string()).unwrap();
    }
    let planted: Vec<PathBuf> = entries(victim.clone());

    let fresh = scratch.adapter(&Arc::new(Recorder::default()));
    let reattached = fresh.reattach(&a, &binding).await.unwrap();
    assert_eq!(
        reattached.launch, launch,
        "the forged unbind and host record are never read"
    );
    let unscoped = SessionBinding {
        control_channel_uri: Some(uri.split_once('#').unwrap().0.to_owned()),
        ..binding.clone()
    };
    assert_eq!(
        fresh.reattach(&a, &unscoped).await,
        Err(ReattachRefused::Mismatch),
        "a URI without its instance id never reads records beside the socket"
    );
    drop(fresh);

    let detached = scratch.adapter(&Arc::new(Recorder::default()));
    assert_eq!(
        detached.terminate(&launch).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert_eq!(
        scratch
            .adapter(&Arc::new(Recorder::default()))
            .reattach(&a, &binding)
            .await,
        Err(ReattachRefused::Absent)
    );
    let stored: Value = serde_json::from_slice(
        &std::fs::read(record_path(&scratch, &uri, &binding.session_bind_token)).unwrap(),
    )
    .unwrap();
    assert_eq!(
        stored["unbound"], true,
        "the unbind landed in the private dir"
    );
    assert_eq!(
        entries(victim.clone()),
        planted,
        "nothing was written through the symlink"
    );
    for planted in &planted {
        assert_eq!(
            serde_json::from_slice::<Value>(&std::fs::read(planted).unwrap()).unwrap(),
            forged_unbind
        );
    }
    assert_eq!(
        std::fs::read(meta.join("host.json")).unwrap(),
        real_record,
        "the daemon's host record is untouched"
    );
    assert_eq!(
        std::fs::read_to_string(sandboxed.join("host.json")).unwrap(),
        decoy.to_string()
    );
    assert!(mock_alive(host_pid_in(&meta).unwrap()));
}

const MCP_AGENT: &str = "agent-cx-mcp";
const MCP_ROLE: &str = "reviewer";

fn canonical(path: PathBuf) -> PathBuf {
    std::fs::canonicalize(&path).unwrap_or_else(|error| panic!("canonicalize {path:?}: {error}"))
}

/// `AKORT_MCP_BRIDGE_BIN` wins; otherwise the executable path comes from cargo's own build artifact.
fn bridge_binary() -> PathBuf {
    static BRIDGE: OnceLock<PathBuf> = OnceLock::new();
    BRIDGE
        .get_or_init(|| {
            if let Some(path) = std::env::var_os("AKORT_MCP_BRIDGE_BIN") {
                let path = PathBuf::from(path);
                assert!(
                    path.is_file(),
                    "AKORT_MCP_BRIDGE_BIN {path:?} is not a file"
                );
                return canonical(path);
            }
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let output = std::process::Command::new(cargo)
                .args(["build", "-p", "akort-mcp-bridge", "--message-format=json"])
                .stderr(Stdio::inherit())
                .output()
                .expect("run cargo build for akort-mcp-bridge");
            assert!(
                output.status.success(),
                "cargo build -p akort-mcp-bridge failed"
            );
            let built = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|msg| msg["reason"] == "compiler-artifact")
                .filter(|msg| msg["target"]["name"] == "akort-mcp-bridge")
                .filter_map(|msg| msg["executable"].as_str().map(PathBuf::from))
                .next_back()
                .expect("cargo reported no akort-mcp-bridge executable; set AKORT_MCP_BRIDGE_BIN");
            canonical(built)
        })
        .clone()
}

async fn ensure_agent(daemon: &AkortDaemon, agent_id: &str) -> u64 {
    let agent_id = agent_id.to_owned();
    daemon
        .host(move |tx| {
            tx.remove::<v1::Pin>(&agent_id);
            let generation = next_pin_generation(tx, &agent_id, 1)?;
            tx.put(v1::Pin {
                r#ref: Some(tx.make_ref("pins", &agent_id, generation)),
                agent_id: agent_id.clone(),
                generation,
                ..Default::default()
            });
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &agent_id, 0)),
                parent_id: None,
                thread_id: format!("thread-{agent_id}"),
                title: agent_id.clone(),
                role_key: MCP_ROLE.into(),
                state: Some(v1::AgentState::Running as i32),
                overlay: None,
                pin_ref: None,
                stage_ref: None,
                child_count: 0,
                wave_id: None,
                execution_environment_id: ids::ENV_LOCAL.into(),
            });
            tx.internal().agents.insert(
                agent_id.clone(),
                akort_daemon_kernel::state::AgentMeta {
                    mission_id: ids::MISSION_LIVE.to_owned(),
                    turn_id: format!("turn-{agent_id}"),
                    ..Default::default()
                },
            );
            Ok(generation)
        })
        .await
        .expect("host")
        .expect("insert agent")
}

/// A real daemon, gateway and per-agent `mcp.sock` in front of a contained codex host configured with the real `akort-mcp-bridge`.
struct McpRig {
    scratch: Scratch,
    recorder: Arc<Recorder>,
    daemon: Arc<AkortDaemon>,
    sockets: Arc<AgentSockets>,
    codex: Arc<CodexAppServer>,
    adapter: Arc<WithAgentSockets>,
    bridge: PathBuf,
    bearer: String,
}

impl McpRig {
    async fn new(label: &str) -> Self {
        let scratch = Scratch::new(label);
        let state_dir = scratch.state_dir();
        std::fs::create_dir_all(&state_dir).unwrap();
        let daemon = akort_daemon_runtime::daemon::test_support::template::open(
            DaemonConfig::new(&state_dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open daemon");
        daemon
            .host(|tx| {
                register_source(tx, "codex", ACCOUNT, ACCOUNT, 100, SourceBinding::OwnHome)
                    .expect("source");
                Ok(())
            })
            .await
            .expect("host")
            .expect("register the account");
        let gateway = McpGateway::new(
            daemon.clone(),
            McpTokenAuthority::new().expect("authority"),
            ExternalMcpPool::new(),
        );
        let pin_generation = ensure_agent(&daemon, MCP_AGENT).await;
        let owner_epoch = daemon.read(|s| {
            s.internal
                .missions
                .get(ids::MISSION_LIVE)
                .expect("mission")
                .owner_epoch
        });
        let bearer = gateway
            .authority()
            .mint_agent_token(
                gateway.daemon(),
                MintTokenSpec {
                    agent_id: MCP_AGENT.into(),
                    role_key: MCP_ROLE.into(),
                    mission_id: ids::MISSION_LIVE.into(),
                    owner_epoch,
                    pin_generation,
                },
            )
            .await
            .expect("mint")
            .bearer()
            .to_owned();
        let sockets = AgentSockets::new(state_dir, gateway, None);
        let bridge = bridge_binary();
        let recorder = Arc::new(Recorder::default());
        let codex = Arc::new(scratch.adapter_with(&recorder, |config| {
            config.mcp_bridge = Some(McpBridge {
                command: bridge.display().to_string(),
                args: vec!["stdio".into()],
            });
        }));
        let adapter = Arc::new(WithAgentSockets::new(codex.clone(), sockets.clone()));
        Self {
            scratch,
            recorder,
            daemon,
            sockets,
            codex,
            adapter,
            bridge,
            bearer,
        }
    }

    /// The launch spec `spawn` and `resume` see: the agent's bearer, as hibernation injects it after `prepare`.
    fn spec(&self) -> LaunchSpec {
        LaunchSpec {
            env: [(ENV_AGENT_TOKEN.to_owned(), self.bearer.clone())].into(),
            ..self.scratch.spec()
        }
    }

    async fn bind(&self, session_gen: i64) -> SessionBinding {
        let prepared = self
            .adapter
            .prepare(&key(MCP_AGENT), &self.scratch.spec())
            .await
            .unwrap();
        SessionBinding {
            session_gen,
            resume_attempt_id: format!("attempt-{session_gen}"),
            ..SessionBinding::fresh(prepared)
        }
    }

    fn endpoint(&self) -> String {
        let endpoint = agent_mcp_endpoint(&self.scratch.state_dir(), MCP_AGENT).unwrap();
        canonical(PathBuf::from(endpoint)).display().to_string()
    }

    /// The host was started with `mcp_servers.akort` on its command line, never with the bearer in its environment.
    fn assert_host_configured(&self, uri: &str) {
        let cli: Value =
            serde_json::from_slice(&std::fs::read(socket_dir(uri).join("cli.json")).unwrap())
                .unwrap();
        assert_eq!(
            cli["overrides"],
            json!({
                "mcp_servers.akort.command": self.bridge.display().to_string(),
                "mcp_servers.akort.args": ["stdio", self.endpoint()],
            })
        );
        assert_eq!(
            cli["host_env_has_agent_token"], false,
            "the bearer reached the host's own environment"
        );
    }

    /// Every `method` the host received handed the thread the real bridge on this agent's `mcp.sock` with its bearer.
    fn assert_thread_configured(&self, uri: &str, method: &str) {
        let calls = requests(uri, method);
        assert!(!calls.is_empty(), "no {method} reached the host");
        for call in calls {
            assert_eq!(
                call["params"]["config"],
                json!({
                    "mcp_servers.akort.command": self.bridge.display().to_string(),
                    "mcp_servers.akort.args": ["stdio", self.endpoint()],
                    "mcp_servers.akort.env": { ENV_AGENT_TOKEN: self.bearer },
                    "features.multi_agent": false,
                }),
                "{method}"
            );
            let sandbox = match containment().1 {
                ContainmentMode::Contained => json!("danger-full-access"),
                ContainmentMode::UncontainedOverride => Value::Null,
            };
            assert_eq!(call["params"]["sandbox"], sandbox, "{method}");
        }
    }

    /// Drives one turn in which the host lists the tools and calls one through its own copy of the bridge.
    async fn call_through_bridge(&self, launch: &SessionLaunch, name: &str) {
        let request = turn(&attempt(name), r#"CALL_MCP:akort.docs:{"action":"index"}"#);
        self.adapter.deliver_turn(launch, &request).await.unwrap();
        assert_eq!(
            self.recorder.settled(&format!("turn-{name}")).await,
            TurnOutcome::Completed
        );
        let uri = launch.control_channel_uri.as_deref().unwrap();
        let log = std::fs::read_to_string(socket_dir(uri).join("mcp.jsonl")).unwrap_or_default();
        let result = log
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .rfind(|entry| entry["threadId"] == launch.external_session_id.as_str())
            .expect("the host logged no MCP exchange")["result"]
            .clone();
        assert!(
            result.get("error").is_none(),
            "MCP exchange failed: {result}; bridge stderr: {}",
            std::fs::read_to_string(socket_dir(uri).join("bridge.stderr")).unwrap_or_default()
        );
        assert_eq!(result["init"]["result"]["serverInfo"]["name"], "akortd");
        let tools: Vec<&str> = result["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for tool in [
            "akort.stage_update",
            "akort.review_submit",
            "akort.lane_verify",
            "akort.browser",
        ] {
            assert!(tools.contains(&tool), "{tool} missing from {tools:?}");
        }
        assert!(
            result["call"].get("error").is_none() && result["call"]["result"]["content"].is_array(),
            "tools/call through the bridge did not execute: {}",
            result["call"]
        );
    }

    async fn finish(self) {
        self.sockets.shutdown().await;
        self.daemon.shutdown();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawn_and_resume_hand_the_contained_host_a_working_akort_bridge() {
    let rig = McpRig::new("cx-mcp").await;
    let k = key(MCP_AGENT);
    let spec = rig.spec();
    let binding = rig.bind(1).await;
    let first = rig.adapter.spawn(&k, &spec, &binding).await.unwrap();
    assert_eq!(rig.codex.containment_mode(&first), Some(containment().1));
    let uri = first.control_channel_uri.clone().unwrap();
    rig.assert_host_configured(&uri);
    rig.assert_thread_configured(&uri, "thread/start");
    rig.call_through_bridge(&first, "via-start").await;

    assert_eq!(
        rig.adapter.terminate(&first).await,
        Ok(TerminateOutcome::NotRunning)
    );
    let binding = rig.bind(2).await;
    let resumed = rig
        .adapter
        .resume(&k, &spec, &first.external_session_id, &binding)
        .await
        .unwrap();
    assert_eq!(resumed.external_session_id, first.external_session_id);
    assert_eq!(resumed.control_channel_uri.as_deref(), Some(uri.as_str()));
    rig.assert_thread_configured(&uri, "thread/resume");
    rig.call_through_bridge(&resumed, "via-resume").await;
    rig.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bridged_launch_without_a_bearer_or_socket_is_refused_before_any_thread_opens() {
    let rig = McpRig::new("cx-mcp-refuse").await;
    let k = key(MCP_AGENT);
    let binding = rig.bind(1).await;
    let uri = binding.control_channel_uri.clone().unwrap();
    for bearer in [None, Some("")] {
        let mut spec = rig.spec();
        match bearer {
            Some(bearer) => spec
                .env
                .insert(ENV_AGENT_TOKEN.to_owned(), bearer.to_owned()),
            None => spec.env.remove(ENV_AGENT_TOKEN),
        };
        let spawned = rig.adapter.spawn(&k, &spec, &binding).await;
        assert!(
            matches!(&spawned, Err(PoolError::LaunchRefused(_))),
            "{spawned:?}"
        );
        let resumed = rig.adapter.resume(&k, &spec, "any-thread", &binding).await;
        assert!(
            matches!(&resumed, Err(PoolError::LaunchRefused(_))),
            "{resumed:?}"
        );
    }
    assert!(requests(&uri, "thread/start").is_empty());
    assert!(requests(&uri, "thread/resume").is_empty());
    rig.finish().await;

    let scratch = Scratch::new("cx-mcp-nosock");
    let adapter = scratch.adapter_with(&Arc::new(Recorder::default()), |config| {
        config.mcp_bridge = Some(McpBridge {
            command: "/opt/akort-mcp-bridge".into(),
            args: vec!["stdio".into()],
        });
    });
    let mut spec = scratch.spec();
    spec.env.insert(
        ENV_MCP_SOCK.to_owned(),
        scratch.0.join("absent/mcp.sock").display().to_string(),
    );
    let prepared = adapter.prepare(&key("agent-a"), &spec).await;
    assert!(
        matches!(&prepared, Err(PoolError::LaunchRefused(reason)) if reason.contains("MCP socket")),
        "{prepared:?}"
    );
    assert!(
        scratch.host_dirs().is_empty(),
        "no host starts without its agent's socket"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unavailable_sandbox_refuses_the_host_unless_explicitly_overridden() {
    let scratch = Scratch::new("cx-nobwrap");
    let recorder = Arc::new(Recorder::default());
    let a = key("agent-a");
    let missing = ContainmentPolicy::new().with_bwrap_binary("/nonexistent/bwrap");
    let closed = scratch.adapter_with(&recorder, |config| {
        config.containment = missing.clone();
    });
    let refused = closed.prepare(&a, &scratch.spec()).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains("containment")),
        "{refused:?}"
    );
    assert!(
        scratch
            .host_dirs()
            .iter()
            .all(|dir| host_pid_in(dir).is_none()),
        "no host process was started"
    );

    let no_forwarder = scratch.adapter_with(&recorder, |config| config.egress_proxy = true);
    let refused = no_forwarder.prepare(&a, &scratch.spec()).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains("bridge_path")),
        "{refused:?}"
    );

    let overridden = scratch.adapter_with(&recorder, |config| {
        config.containment = missing.with_allow_uncontained_local_workers(true);
    });
    let (_, launch) = spawn_session(&overridden, &scratch, &a, |b| b).await;
    assert_eq!(
        overridden.containment_mode(&launch),
        Some(ContainmentMode::UncontainedOverride)
    );
}
