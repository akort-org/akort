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

mod resume;
mod sandbox;
mod terminate;
mod turns;

const ACCOUNT: &str = "acct-codex";
const MOCK_APP_SERVER: &str = include_str!("fixtures/codex/mock-app-server.py");

#[tokio::test]
async fn a_codex_that_could_work_past_akort_is_not_started() {
    let all = [
        "agents.enabled",
        "features.goals",
        "tools.experimental_request_user_input.enabled",
    ];
    let cases = [
        ("MOCK_KEEPS_ON", "", &all[..0]),
        ("MOCK_KEEPS_ON", "agents.enabled", &all[..1]),
        ("MOCK_KEEPS_ON", "features.goals", &all[1..2]),
        ("MOCK_KEEPS_ON", all[2], &all[2..]),
        ("MOCK_KEEPS_ON", "agents.enabled,features.goals", &all[..2]),
        ("MOCK_NO_CONFIG_READ", "1", &all[..]),
    ];
    for (name, value, on) in cases {
        let scratch = Scratch::new("own");
        let adapter = scratch.adapter_with(&Arc::default(), |config| {
            config.env.insert(name.into(), value.into());
        });
        let prepared = adapter.prepare(&key("agent-own"), &scratch.spec()).await;
        if on.is_empty() {
            let uri = prepared.unwrap().control_channel_uri.unwrap();
            let cli = std::fs::read(socket_dir(&uri).join("cli.json")).unwrap();
            let cli: Value = serde_json::from_slice(&cli).unwrap();
            assert!(
                all.iter().all(|setting| cli["overrides"][setting] == false),
                "{cli}"
            );
            continue;
        }
        let Err(PoolError::LaunchRefused(words)) = &prepared else {
            panic!("{name}={value}: {prepared:?}");
        };
        assert!(words.starts_with("Codex 0.200.0 does not keep "), "{words}");
        for setting in all {
            assert_eq!(words.contains(setting), on.contains(&setting), "{words}");
        }
        let hosts: Vec<u32> = scratch
            .host_dirs()
            .iter()
            .filter_map(|dir| host_pid_in(dir))
            .collect();
        assert!(
            hosts.len() == 1 && !mock_alive(hosts[0]),
            "the refused host still runs: {hosts:?}"
        );
    }
    println!("variants: 6");
}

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
            akort_daemon_kernel::test_support::without_rig(format!(
                "bwrap containment unavailable ({reason}); using the explicit allow-uncontained test policy"
            ));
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

/// As the real 0.144.0: it ends at the first setting that it does not know, and tells its version when asked.
#[tokio::test]
async fn a_codex_that_is_too_old_is_refused_by_name_and_any_other_early_end_names_the_log() {
    let mut variants = 0;
    for (told, old) in [
        ("echo codex-cli 0.144.0", true),
        ("echo codex-cli 0.99.9", true),
        ("echo something else", false),
        ("echo Update 9.9.9 is here; echo codex-cli 0.144.0", true),
        ("echo codex-cli 0.145.0", false),
        ("echo codex-cli 1.0.0", false),
        ("exit 3", false),
    ] {
        let scratch = Scratch::new("old");
        let program = scratch.0.join("codex");
        let body = format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then {told}; exit; fi\necho 'unknown configuration field' >&2\nexit 1\n"
        );
        common::write_program(&program, body);
        let adapter = scratch.adapter_with(&Arc::default(), |config| config.binary = program);
        let refused = adapter.prepare(&key("agent-old"), &scratch.spec()).await;
        match (&refused, old) {
            (Err(PoolError::LaunchRefused(words)), true) => {
                assert!(
                    words.starts_with("Akort needs Codex 0.145.0 or newer."),
                    "{words}"
                );
            }
            (Err(PoolError::NeverRan(why)), false) => {
                let why = why.to_string();
                assert!(why.contains("exited before it was ready"), "{why}");
            }
            _ => panic!("{told}: {refused:?}"),
        }
        variants += 1;
    }
    assert_eq!(variants, 7);
    println!("variants: {variants}");
}

fn expected_echo(text: &str) -> String {
    text.split_whitespace()
        .enumerate()
        .map(|(i, word)| format!("{word}#{i} "))
        .collect()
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
