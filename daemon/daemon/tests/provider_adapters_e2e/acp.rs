use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use akort_daemon_authz::agent_tokens::next_pin_generation;
use akort_daemon_containment::containment::{ENV_AGENT_TOKEN, ENV_MCP_SOCK};
use akort_daemon_containment::process::{Liveness, ProcessHost, ProcfsHost};
use akort_daemon_harness::adapters::claude::McpBridge;
use akort_daemon_harness::adapters::{AcpConfig, AntigravityAcp};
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
use akort_proto::v1;
use akort_providers::agent_endpoint::agent_mcp_endpoint;
use akort_providers::pool::{
    CancelOutcome, HandoffReplay, LaunchSpec, ReattachRefused, ReplayMessage, ReplayRole,
    RuntimeAdapter, TerminateOutcome, ToolCallEvent, TurnAttempt, TurnObserver, TurnOutcome,
    TurnReconcile, TurnRequest, terminate_verified,
};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::Notify;

mod bridge;
mod cancel;
mod lifecycle;
mod models;

const ACCOUNT: &str = "acct-acp";

#[test]
fn registered_in_production() {
    let registry = production_runtimes(Arc::new(ProcfsHost));
    let adapter = registry
        .get("antigravity")
        .expect("antigravity adapter registered");
    assert_eq!(adapter.adapter_key(), "antigravity");
    assert_eq!(adapter.runtime_class(), RuntimeClass::Multiplexed);
    assert!(adapter.reconnectable());
}

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    Text(String, String),
    Tool(String, ToolCallEvent),
    Error(String, ProviderSignal),
    Usage(String, UsageSample),
    Settled(String, TurnOutcome),
}

#[derive(Default)]
struct Recorder {
    seen: Mutex<Vec<(String, Seen)>>,
    /// Every usage report of either kind; ACP reports usage only once the agent names its model.
    usage: Mutex<Vec<String>>,
    /// While set, `on_provider_error` announces itself on `error_entered` and waits for `error_release`.
    hold_errors: std::sync::atomic::AtomicBool,
    error_entered: Notify,
    error_release: Notify,
    changed: Notify,
}

impl Recorder {
    fn push(&self, agent_id: &str, seen: Seen) {
        self.seen.lock().push((agent_id.to_owned(), seen));
        self.changed.notify_waiters();
    }

    fn of(&self, agent_id: &str) -> Vec<Seen> {
        self.seen
            .lock()
            .iter()
            .filter(|(agent, _)| agent == agent_id)
            .map(|(_, seen)| seen.clone())
            .collect()
    }

    async fn until(&self, what: &str, done: impl Fn(&[(String, Seen)]) -> bool) {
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
        .unwrap_or_else(|_| panic!("timed out waiting for {what}: {:?}", self.seen.lock()));
    }

    /// The provider errors reported for `intent_key`, each required to precede its settle.
    fn errors_of(&self, intent_key: &str) -> Vec<ProviderSignal> {
        let seen = self.seen.lock();
        let settled_at = seen
            .iter()
            .position(|(_, seen)| matches!(seen, Seen::Settled(key, _) if key == intent_key));
        seen.iter()
            .enumerate()
            .filter_map(|(at, (_, seen))| match seen {
                Seen::Error(key, signal) if key == intent_key => {
                    assert!(
                        settled_at.is_none_or(|settled| at < settled),
                        "provider error after the settle of {intent_key}"
                    );
                    Some(signal.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// The usage reported for `intent_key`, each required to precede its settle.
    fn usage_of(&self, intent_key: &str) -> Vec<UsageSample> {
        let seen = self.seen.lock();
        let settled_at = seen
            .iter()
            .position(|(_, seen)| matches!(seen, Seen::Settled(key, _) if key == intent_key));
        seen.iter()
            .enumerate()
            .filter_map(|(at, (_, seen))| match seen {
                Seen::Usage(key, sample) if key == intent_key => {
                    assert!(
                        settled_at.is_some_and(|settled| at < settled),
                        "usage of {intent_key} not reported before its settle"
                    );
                    Some(sample.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// The model each settled `intent_key` reported, in report order.
    fn models_of(&self, intent_key: &str) -> Vec<String> {
        self.usage_of(intent_key)
            .into_iter()
            .filter_map(|sample| sample.call.map(|call| call.model_key))
            .collect()
    }

    async fn settled(&self, agent_id: &str, intent_key: &str) -> TurnOutcome {
        let wanted = |seen: &(String, Seen)| match &seen.1 {
            Seen::Settled(key, outcome) if seen.0 == agent_id && key == intent_key => {
                Some(outcome.clone())
            }
            _ => None,
        };
        self.until(intent_key, |seen| seen.iter().any(|s| wanted(s).is_some()))
            .await;
        self.seen.lock().iter().find_map(wanted).unwrap()
    }
}

impl TurnObserver for Recorder {
    fn on_usage<'a>(&'a self, agent_id: &'a str, _sample: UsageSample) -> Io<'a, ()> {
        Box::pin(async move { self.usage.lock().push(agent_id.to_owned()) })
    }

    fn on_attempt_usage<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        sample: UsageSample,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            self.usage.lock().push(agent_id.to_owned());
            self.push(agent_id, Seen::Usage(attempt.intent_key.clone(), sample));
        })
    }

    fn on_provider_error<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        signal: ProviderSignal,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            if self.hold_errors.load(std::sync::atomic::Ordering::SeqCst) {
                self.error_entered.notify_one();
                self.error_release.notified().await;
            }
            self.push(agent_id, Seen::Error(attempt.intent_key.clone(), signal))
        })
    }

    fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _: &'a str, _: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_text<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        delta: &'a str,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            self.push(
                agent_id,
                Seen::Text(attempt.intent_key.clone(), delta.to_owned()),
            )
        })
    }

    fn on_tool_call<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        call: ToolCallEvent,
    ) -> Io<'a, ()> {
        Box::pin(async move { self.push(agent_id, Seen::Tool(attempt.intent_key.clone(), call)) })
    }

    fn on_turn_settled<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        outcome: TurnOutcome,
    ) -> Io<'a, ()> {
        Box::pin(
            async move { self.push(agent_id, Seen::Settled(attempt.intent_key.clone(), outcome)) },
        )
    }
}

/// A scratch state dir; on drop, SIGTERMs every identity-verified host its tests left running.
struct World {
    root: PathBuf,
    recorder: Arc<Recorder>,
}

impl World {
    fn new(label: &str) -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/akacp-{label}-{}", &id[id.len() - 10..]));
        std::fs::create_dir_all(root.join("store")).unwrap();
        Self {
            root,
            recorder: Arc::default(),
        }
    }

    fn config(&self, flags: &[&str]) -> AcpConfig {
        let mock = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/provider_adapters_e2e/fixtures/acp/mock-acp.py");
        let mut args = vec![mock.display().to_string()];
        args.extend(flags.iter().map(|flag| (*flag).to_owned()));
        AcpConfig {
            adapter_key: "antigravity",
            binary: PathBuf::from("python3"),
            args,
            env: [
                ("MOCK_ACP_LOG", self.root.join("mock.log")),
                ("MOCK_ACP_STORE", self.root.join("store")),
            ]
            .into_iter()
            .map(|(name, path)| (name.to_owned(), path.display().to_string()))
            .collect(),
            state_dir: Some(self.root.join("state")),
            mcp_bridge: None,
            request_timeout: Duration::from_secs(20),
            term_grace: Duration::from_secs(5),
            cancel_deadline: Duration::from_secs(10),
        }
    }

    fn adapter(&self, flags: &[&str]) -> AntigravityAcp {
        AntigravityAcp::new(Arc::new(ProcfsHost), self.config(flags))
            .with_observer(self.recorder.clone())
    }

    fn spec(&self) -> LaunchSpec {
        LaunchSpec {
            cwd: self.root.clone(),
            ..LaunchSpec::default()
        }
    }

    /// Every message the mock read, with the pid of the host process that read it.
    fn received(&self) -> Vec<(u64, Value)> {
        std::fs::read_to_string(self.root.join("mock.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter_map(|entry| Some((entry["pid"].as_u64()?, entry.get("recv")?.clone())))
            .collect()
    }

    fn received_method(&self, method: &str) -> Vec<(u64, Value)> {
        self.received()
            .into_iter()
            .filter(|(_, message)| message["method"] == method)
            .collect()
    }

    fn permission_answers(&self) -> Vec<Value> {
        std::fs::read_to_string(self.root.join("mock.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter_map(|entry| entry.get("permission_answer").cloned())
            .collect()
    }

    fn host_records(&self) -> Vec<Value> {
        fn walk(dir: &Path, out: &mut Vec<Value>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.file_name().is_some_and(|name| name == "host.json") {
                    out.push(serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap());
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.root.join("state"), &mut out);
        out
    }
}

impl Drop for World {
    fn drop(&mut self) {
        for record in self.host_records() {
            let launch = SessionLaunch {
                pid: record["pid"].as_u64().map(|pid| pid as u32),
                start_identity: record["start_identity"].as_str().map(str::to_owned),
                external_session_id: "cleanup".into(),
                control_channel_uri: None,
                session_bind_token: String::new(),
                process_group_token: None,
            };
            let _ = terminate_verified(&ProcfsHost, &launch);
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn key(agent_id: &str) -> SessionKey {
    SessionKey {
        agent_id: agent_id.into(),
        harness_key: "antigravity".into(),
        provider_key: "google".into(),
        account_key: ACCOUNT.into(),
    }
}

fn turn(intent_key: &str, text: &str) -> TurnRequest {
    TurnRequest {
        attempt: TurnAttempt {
            intent_key: intent_key.into(),
            turn_id: format!("turn-{intent_key}"),
            turn_generation: 1,
        },
        thread_id: "thread".into(),
        text: text.into(),
        replay: None,
    }
}

async fn launch(
    adapter: &AntigravityAcp,
    world: &World,
    agent_id: &str,
) -> (SessionBinding, SessionLaunch) {
    let key = key(agent_id);
    let prepared = adapter.prepare(&key, &world.spec()).await.unwrap();
    let binding = SessionBinding::fresh(prepared);
    let launch = adapter.spawn(&key, &world.spec(), &binding).await.unwrap();
    binding.check(RuntimeClass::Multiplexed, &launch).unwrap();
    (binding, launch)
}

/// A next-generation binding on what `prepare` readied for `agent_id`.
async fn rebind(adapter: &AntigravityAcp, world: &World, agent_id: &str) -> SessionBinding {
    let prepared = adapter
        .prepare(&key(agent_id), &world.spec())
        .await
        .unwrap();
    SessionBinding {
        session_gen: 2,
        resume_attempt_id: "resume-2".into(),
        ..SessionBinding::fresh(prepared)
    }
}

fn pids(messages: &[(u64, Value)]) -> BTreeSet<u64> {
    messages.iter().map(|(pid, _)| *pid).collect()
}

fn alive(pid: u64, start_identity: &str) -> bool {
    ProcfsHost.inspect(pid as u32, start_identity) == Liveness::Alive
}
