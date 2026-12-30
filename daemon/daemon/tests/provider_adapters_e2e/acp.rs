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

#[tokio::test]
async fn negotiated_multiplexing_runs_two_sessions_on_one_host() {
    let world = World::new("mux");
    let adapter = world.adapter(&["--multiplex"]);
    let (_, a) = launch(&adapter, &world, "agent-a").await;
    let (_, b) = launch(&adapter, &world, "agent-b").await;
    assert_eq!(a.control_channel_uri, b.control_channel_uri);
    assert_ne!(a.external_session_id, b.external_session_id);
    assert_eq!(pids(&world.received_method("session/new")).len(), 1);
    assert_eq!(world.host_records().len(), 1);

    let (turn_a, turn_b) = (turn("ia", "hello a"), turn("ib", "hello b"));
    let (ack_a, ack_b) = tokio::join!(
        adapter.deliver_turn(&a, &turn_a),
        adapter.deliver_turn(&b, &turn_b),
    );
    let ack_a = ack_a.unwrap();
    ack_b.unwrap();
    assert_eq!(
        adapter.deliver_turn(&a, &turn("ia", "hello a")).await,
        Ok(ack_a.clone())
    );
    assert_eq!(
        world.recorder.settled("agent-a", "ia").await,
        TurnOutcome::Completed
    );
    assert_eq!(
        world.recorder.settled("agent-b", "ib").await,
        TurnOutcome::Completed
    );
    assert_eq!(world.received_method("session/prompt").len(), 2);
    assert_eq!(
        world.recorder.of("agent-a")[..2],
        [
            Seen::Tool(
                "ia".into(),
                ToolCallEvent {
                    id: "call-1".into(),
                    name: "read_file".into(),
                    arguments_json: r#"{"path":"a.rs"}"#.into(),
                }
            ),
            Seen::Text(
                "ia".into(),
                format!("echo[{}]:hello a", a.external_session_id)
            ),
        ]
    );
    assert!(world.recorder.of("agent-b").contains(&Seen::Text(
        "ib".into(),
        format!("echo[{}]:hello b", b.external_session_id)
    )));
    assert_eq!(
        adapter.reconcile_turn(&a, "ia").await,
        TurnReconcile::Accepted(ack_a)
    );
    assert!(
        matches!(
            adapter.reconcile_turn(&a, "never").await,
            TurnReconcile::Unknown(_)
        ),
        "ACP cannot prove an agent never received a prompt"
    );

    assert_eq!(adapter.terminate(&a).await, Ok(TerminateOutcome::Unbound));
    assert!(
        adapter.terminate(&a).await.is_err(),
        "an already-dropped binding proves nothing a second time"
    );
    let host = &world.host_records()[0];
    assert!(alive(
        host["pid"].as_u64().unwrap(),
        host["start_identity"].as_str().unwrap()
    ));
}

#[tokio::test]
async fn a_missing_binary_or_relative_cwd_is_a_permanent_refusal() {
    let world = World::new("refuse");
    let missing = AntigravityAcp::new(
        Arc::new(ProcfsHost),
        AcpConfig {
            binary: world.root.join("no-such-agent"),
            ..world.config(&[])
        },
    );
    let refused = missing.prepare(&key("agent-a"), &world.spec()).await;
    assert!(
        matches!(refused, Err(PoolError::LaunchRefused(_))),
        "{refused:?}"
    );
    assert!(world.host_records().is_empty());

    let adapter = world.adapter(&[]);
    let prepared = adapter
        .prepare(&key("agent-a"), &world.spec())
        .await
        .unwrap();
    let relative = LaunchSpec {
        cwd: PathBuf::from("relative"),
        ..LaunchSpec::default()
    };
    let refused = adapter
        .spawn(&key("agent-a"), &relative, &SessionBinding::fresh(prepared))
        .await;
    assert!(
        matches!(refused, Err(PoolError::LaunchRefused(_))),
        "{refused:?}"
    );
    assert!(world.received_method("session/new").is_empty());
}

#[tokio::test]
async fn non_multiplexing_agents_get_one_host_per_session() {
    let world = World::new("solo");
    let adapter = world.adapter(&[]);
    let (_, a) = launch(&adapter, &world, "agent-a").await;
    let (_, b) = launch(&adapter, &world, "agent-b").await;
    assert_ne!(a.control_channel_uri, b.control_channel_uri);
    assert_eq!(pids(&world.received_method("session/new")).len(), 2);
    assert_eq!(world.host_records().len(), 2);

    assert_eq!(
        adapter.terminate(&a).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert_eq!(world.host_records().len(), 1);
    assert!(adapter.deliver_turn(&a, &turn("late", "x")).await.is_err());
}

#[tokio::test]
async fn an_adopted_single_session_host_is_not_running_only_after_its_exit_is_seen() {
    let world = World::new("solo-adopted");
    let first = world.adapter(&[]);
    let (binding, _) = launch(&first, &world, "agent-a").await;
    drop(first);
    let fresh = world.adapter(&[]);
    let reattached = fresh.reattach(&key("agent-a"), &binding).await.unwrap();
    assert_eq!(
        fresh.terminate(&reattached.launch).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert!(world.host_records().is_empty());
}

#[tokio::test]
async fn a_terminated_session_rejects_turns_but_a_dead_host_stays_transient() {
    let world = World::new("mux");
    let adapter = world.adapter(&["--multiplex"]);
    let (_, a) = launch(&adapter, &world, "agent-a").await;
    let (_, b) = launch(&adapter, &world, "agent-b").await;
    adapter.terminate(&a).await.unwrap();
    assert!(matches!(
        adapter.deliver_turn(&a, &turn("late", "x")).await,
        Err(PoolError::TurnRejected(_))
    ));

    adapter
        .deliver_turn(&b, &turn("slow", "SLOW please"))
        .await
        .unwrap();
    world
        .recorder
        .until("slow turn to start", |seen| {
            seen.iter()
                .any(|(_, s)| *s == Seen::Text("slow".into(), "working".into()))
        })
        .await;
    let record = &world.host_records()[0];
    let host = SessionLaunch {
        pid: record["pid"].as_u64().map(|pid| pid as u32),
        start_identity: record["start_identity"].as_str().map(str::to_owned),
        external_session_id: "kill".into(),
        control_channel_uri: None,
        session_bind_token: String::new(),
        process_group_token: None,
    };
    terminate_verified(&ProcfsHost, &host).unwrap();
    assert!(matches!(
        world.recorder.settled("agent-b", "slow").await,
        TurnOutcome::Failed(_)
    ));
    assert!(matches!(
        adapter.deliver_turn(&b, &turn("after", "y")).await,
        Err(PoolError::Launch(_))
    ));
    assert!(matches!(
        adapter.cancel_turn(&b, &turn("after", "").attempt).await,
        Err(PoolError::Launch(_))
    ));
}

#[tokio::test]
async fn load_session_resumes_natively_on_a_fresh_host() {
    let world = World::new("load");
    let adapter = world.adapter(&["--load-session"]);
    let (_, first) = launch(&adapter, &world, "agent-a").await;
    assert_eq!(
        adapter.terminate(&first).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert!(world.host_records().is_empty());

    let binding = rebind(&adapter, &world, "agent-a").await;
    assert_ne!(binding.control_channel_uri, first.control_channel_uri);
    let resumed = adapter
        .resume(
            &key("agent-a"),
            &world.spec(),
            &first.external_session_id,
            &binding,
        )
        .await
        .unwrap();
    binding.check(RuntimeClass::Multiplexed, &resumed).unwrap();
    assert_eq!(resumed.external_session_id, first.external_session_id);
    let loads = world.received_method("session/load");
    assert_eq!(loads.len(), 1);
    assert_eq!(
        loads[0].1["params"]["sessionId"],
        first.external_session_id.as_str()
    );

    adapter
        .deliver_turn(&resumed, &turn("after-load", "again"))
        .await
        .unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "after-load").await,
        TurnOutcome::Completed
    );
    assert!(
        !world
            .recorder
            .of("agent-a")
            .iter()
            .any(|seen| matches!(seen, Seen::Text(_, text) if text.contains("history"))),
        "history streamed during session/load must not reach the turn observer"
    );
}

#[tokio::test]
async fn without_load_session_resume_refuses_and_the_next_turn_carries_the_replay() {
    let world = World::new("replay");
    let adapter = world.adapter(&[]);
    let (_, first) = launch(&adapter, &world, "agent-a").await;
    adapter.terminate(&first).await.unwrap();

    let binding = rebind(&adapter, &world, "agent-a").await;
    let refused = adapter
        .resume(
            &key("agent-a"),
            &world.spec(),
            &first.external_session_id,
            &binding,
        )
        .await;
    assert!(
        matches!(refused, Err(PoolError::ResumeUnsupported(_))),
        "{refused:?}"
    );
    assert!(world.received_method("session/load").is_empty());

    let fresh = adapter
        .spawn(&key("agent-a"), &world.spec(), &binding)
        .await
        .unwrap();
    assert_ne!(fresh.external_session_id, first.external_session_id);
    let replay = HandoffReplay {
        packet_id: "hibernation:agent-a:1".into(),
        covered_from: 1,
        covered_to: 2,
        summary: None,
        messages: vec![ReplayMessage {
            ordinal: 1,
            role: ReplayRole::Owner,
            text: "REPLAYED-CONTEXT-42".into(),
        }],
    };
    let first_turn = TurnRequest {
        replay: Some(replay),
        ..turn("wake", "continue")
    };
    adapter.deliver_turn(&fresh, &first_turn).await.unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "wake").await,
        TurnOutcome::Completed
    );
    let prompts = world.received_method("session/prompt");
    let blocks = prompts[0].1["params"]["prompt"].as_array().unwrap().clone();
    assert_eq!(blocks.len(), 2);
    let replayed = blocks[0]["text"].as_str().unwrap();
    assert!(replayed.contains("<akort-handoff") && replayed.contains("REPLAYED-CONTEXT-42"));
    assert_eq!(blocks[1]["text"], "continue");
}

#[tokio::test]
async fn cancel_stops_the_running_turn_and_drops_a_queued_one() {
    let world = World::new("cancel");
    let adapter = world.adapter(&[]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    adapter
        .deliver_turn(&session, &turn("slow", "SLOW please"))
        .await
        .unwrap();
    adapter
        .deliver_turn(&session, &turn("queued", "never runs"))
        .await
        .unwrap();
    world
        .recorder
        .until("slow turn to start", |seen| {
            seen.iter()
                .any(|(_, s)| *s == Seen::Text("slow".into(), "working".into()))
        })
        .await;
    adapter
        .cancel_turn(&session, &turn("queued", "").attempt)
        .await
        .unwrap();
    adapter
        .cancel_turn(&session, &turn("slow", "").attempt)
        .await
        .unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "slow").await,
        TurnOutcome::Cancelled
    );
    assert_eq!(
        world.recorder.settled("agent-a", "queued").await,
        TurnOutcome::Cancelled
    );
    assert_eq!(world.received_method("session/cancel").len(), 1);
    assert_eq!(world.received_method("session/prompt").len(), 1);
}

#[tokio::test]
async fn permission_requests_are_answered_with_a_reject_option() {
    let world = World::new("perm");
    let adapter = world.adapter(&[]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    adapter
        .deliver_turn(&session, &turn("perm", "PERMISSION needed"))
        .await
        .unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "perm").await,
        TurnOutcome::Completed
    );
    assert_eq!(
        world.permission_answers(),
        vec![serde_json::json!({ "outcome": { "outcome": "selected", "optionId": "no" } })]
    );
}

#[tokio::test]
async fn a_fresh_supervisor_reattaches_the_live_host_and_refuses_mismatches() {
    let world = World::new("reattach");
    let first = world.adapter(&["--multiplex"]);
    let (binding, launched) = launch(&first, &world, "agent-a").await;
    drop(first);

    let fresh = world.adapter(&["--multiplex"]);
    assert_eq!(
        fresh
            .reattach(
                &key("agent-a"),
                &SessionBinding {
                    session_bind_token: new_bind_token(),
                    ..binding.clone()
                }
            )
            .await,
        Err(ReattachRefused::Mismatch),
        "ACP keeps bindings akortd-side, so an unknown token never proves absence"
    );
    let silent_host = SessionBinding {
        control_channel_uri: binding
            .control_channel_uri
            .as_ref()
            .map(|uri| format!("{uri}-gone")),
        ..binding.clone()
    };
    assert_ne!(
        fresh.reattach(&key("agent-a"), &silent_host).await,
        Err(ReattachRefused::Absent),
        "a host that does not answer never proves absence"
    );
    let mismatched = [
        SessionBinding {
            session_gen: binding.session_gen + 1,
            ..binding.clone()
        },
        SessionBinding {
            resume_attempt_id: "other".into(),
            ..binding.clone()
        },
    ];
    for wrong in &mismatched {
        assert_eq!(
            fresh.reattach(&key("agent-a"), wrong).await,
            Err(ReattachRefused::Mismatch),
            "{wrong:?}"
        );
    }
    let foreign = SessionKey {
        account_key: "acct-other".into(),
        ..key("agent-a")
    };
    assert_eq!(
        fresh.reattach(&foreign, &binding).await,
        Err(ReattachRefused::Mismatch)
    );
    assert_eq!(
        fresh
            .reattach(
                &key("agent-a"),
                &SessionBinding {
                    control_channel_uri: None,
                    ..binding.clone()
                }
            )
            .await,
        Err(ReattachRefused::NotReconnectable)
    );

    let reattached = fresh.reattach(&key("agent-a"), &binding).await.unwrap();
    assert_eq!(reattached.launch, launched);
    assert_eq!(reattached.session_gen, binding.session_gen);
    assert_eq!(world.received_method("initialize").len(), 1);
    fresh
        .deliver_turn(&reattached.launch, &turn("post-restart", "still there?"))
        .await
        .unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "post-restart").await,
        TurnOutcome::Completed
    );
}

#[tokio::test]
async fn prompt_errors_report_classified_provider_evidence_before_settling() {
    use akort_proto::v1::ErrorClass;
    let world = World::new("errors");
    let adapter = world.adapter(&[]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;

    let fail = |error: Value| format!("FAIL {error}");
    let cases = [
        (
            "quota",
            serde_json::json!({ "code": -32000, "message": "Quota exhausted, retry in 2 days", "data": { "status": "RESOURCE_EXHAUSTED", "httpStatus": 429 } }),
            Some(ErrorClass::MacroQuotaExhausted),
        ),
        (
            "cooldown",
            serde_json::json!({ "code": 429, "message": "rate limited", "data": { "retryAfterMs": 20000 } }),
            Some(ErrorClass::MicroRateLimit),
        ),
        (
            "outage",
            serde_json::json!({ "code": -32000, "message": "backend", "data": { "statusCode": 503 } }),
            Some(ErrorClass::ProviderOutage),
        ),
        (
            "auth",
            serde_json::json!({ "code": -32000, "message": "login required", "data": { "status": "UNAUTHENTICATED" } }),
            Some(ErrorClass::FatalConfig),
        ),
        (
            "network",
            serde_json::json!({ "code": -32000, "message": "connect ECONNREFUSED 10.0.0.1:443" }),
            Some(ErrorClass::TransientNetwork),
        ),
        (
            "invalid",
            serde_json::json!({ "code": -32602, "message": "invalid params" }),
            None,
        ),
    ];
    for (intent, error, class) in cases {
        adapter
            .deliver_turn(&session, &turn(intent, &fail(error)))
            .await
            .unwrap();
        assert!(matches!(
            world.recorder.settled("agent-a", intent).await,
            TurnOutcome::Failed(_)
        ));
        let signals = world.recorder.errors_of(intent);
        assert_eq!(
            signals.iter().map(classify).collect::<Vec<_>>(),
            class.into_iter().collect::<Vec<_>>(),
            "{intent}: {signals:?}"
        );
    }
    let quota = &world.recorder.errors_of("quota")[0];
    assert_eq!(quota.retry_after_ms, Some(2 * 86_400_000));
    assert!(quota.resets_at.is_some());
    assert_eq!(
        world.recorder.errors_of("cooldown")[0].retry_after_ms,
        Some(20_000)
    );

    adapter
        .deliver_turn(&session, &turn("ok", "hello"))
        .await
        .unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "ok").await,
        TurnOutcome::Completed
    );
    assert!(world.recorder.errors_of("ok").is_empty());
    assert!(
        world.recorder.usage.lock().is_empty(),
        "an agent that names no model reports no usage, so nothing can arm rotation"
    );
    assert!(matches!(
        adapter
            .steer_turn(&session, &turn("ok", "").attempt, "more")
            .await,
        Err(PoolError::Unsupported(_))
    ));
}

#[tokio::test]
async fn cancel_provider_turn_follows_the_prompt_id_this_daemon_delivered() {
    let world = World::new("identity");
    let adapter = world.adapter(&[]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    let slow = turn("slow", "SLOW please");
    assert_eq!(adapter.turn_identity(&session, &slow.attempt).await, None);
    adapter.deliver_turn(&session, &slow).await.unwrap();
    let id = adapter
        .turn_identity(&session, &slow.attempt)
        .await
        .unwrap();
    world
        .recorder
        .until("slow turn to start", |seen| {
            seen.iter()
                .any(|(_, s)| *s == Seen::Text("slow".into(), "working".into()))
        })
        .await;

    let stranger = turn("stranger", "").attempt;
    assert_eq!(
        adapter.cancel_provider_turn(&session, &stranger, &id).await,
        CancelOutcome::Unknown
    );
    assert_eq!(
        adapter
            .cancel_provider_turn(&session, &slow.attempt, "prompt:wrong")
            .await,
        CancelOutcome::Unknown
    );
    assert!(matches!(
        adapter
            .resume_tracking(&session, &slow.attempt, Some("prompt:wrong"))
            .await,
        Err(PoolError::BindingMismatch(_))
    ));
    adapter
        .resume_tracking(&session, &slow.attempt, Some(&id))
        .await
        .unwrap();
    assert!(world.received_method("session/cancel").is_empty());

    assert_eq!(
        adapter
            .cancel_provider_turn(&session, &slow.attempt, &id)
            .await,
        CancelOutcome::Cancelled
    );
    assert_eq!(
        world.recorder.settled("agent-a", "slow").await,
        TurnOutcome::Cancelled
    );
    assert_eq!(
        adapter
            .cancel_provider_turn(&session, &slow.attempt, &id)
            .await,
        CancelOutcome::AlreadyTerminal
    );
    assert_eq!(world.received_method("session/cancel").len(), 1);
}

#[tokio::test]
async fn reserved_cancel_across_reopen_holds() {
    let world = World::new("reopen");
    let first = world.adapter(&["--multiplex"]);
    let (binding, launched) = launch(&first, &world, "agent-a").await;
    let slow = turn("slow", "SLOW please");
    first.deliver_turn(&launched, &slow).await.unwrap();
    let id = first.turn_identity(&launched, &slow.attempt).await.unwrap();
    world
        .recorder
        .until("slow turn to start", |seen| {
            seen.iter()
                .any(|(_, s)| *s == Seen::Text("slow".into(), "working".into()))
        })
        .await;
    drop(first);

    let fresh = world.adapter(&["--multiplex"]);
    let reattached = fresh.reattach(&key("agent-a"), &binding).await.unwrap();
    let adopted = reattached.launch;

    for intent in ["slow", "never-sent"] {
        let outcome = fresh.reconcile_turn(&adopted, intent).await;
        assert!(
            matches!(outcome, TurnReconcile::Unknown(_)),
            "an empty book after reattach proves nothing about {intent}: {outcome:?}"
        );
    }
    assert_eq!(fresh.turn_identity(&adopted, &slow.attempt).await, None);
    assert_eq!(
        fresh
            .cancel_provider_turn(&adopted, &slow.attempt, &id)
            .await,
        CancelOutcome::Unknown
    );
    let resumed = fresh
        .resume_tracking(&adopted, &slow.attempt, Some(&id))
        .await;
    assert!(
        matches!(resumed, Err(PoolError::Unsupported(_))),
        "{resumed:?}"
    );
    assert!(
        world.received_method("session/cancel").is_empty(),
        "nothing may be cancelled on an unproven prompt"
    );

    let (_, created) = launch(&fresh, &world, "agent-b").await;
    assert!(
        matches!(
            fresh.reconcile_turn(&created, "never-sent").await,
            TurnReconcile::Unknown(_)
        ),
        "no session's in-process record is provider proof of non-execution"
    );
}

fn settled_count(world: &World, intent_key: &str) -> usize {
    world
        .recorder
        .seen
        .lock()
        .iter()
        .filter(|(_, seen)| matches!(seen, Seen::Settled(key, _) if key == intent_key))
        .count()
}

async fn slow_running(
    adapter: &AntigravityAcp,
    world: &World,
    session: &SessionLaunch,
    intent: &str,
) -> TurnRequest {
    let request = turn(intent, "SLOW please");
    adapter.deliver_turn(session, &request).await.unwrap();
    world
        .recorder
        .until("slow turn to start", |seen| {
            seen.iter()
                .any(|(_, s)| *s == Seen::Text(intent.into(), "working".into()))
        })
        .await;
    request
}

#[tokio::test]
async fn a_cancel_is_done_only_when_the_prompt_answers_and_never_reaches_its_successor() {
    let world = World::new("cancel-order");
    let adapter = world.adapter(&[]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    let first = slow_running(&adapter, &world, &session, "first").await;
    let first_id = adapter
        .turn_identity(&session, &first.attempt)
        .await
        .unwrap();
    let second = turn("second", "SLOW again");
    adapter.deliver_turn(&session, &second).await.unwrap();
    let second_id = adapter
        .turn_identity(&session, &second.attempt)
        .await
        .unwrap();

    assert_eq!(
        adapter
            .cancel_provider_turn(&session, &second.attempt, &second_id)
            .await,
        CancelOutcome::Cancelled,
        "a queued prompt is dropped without ever being sent"
    );
    assert_eq!(
        world.recorder.settled("agent-a", "second").await,
        TurnOutcome::Cancelled
    );
    assert!(world.received_method("session/cancel").is_empty());

    assert_eq!(
        adapter
            .cancel_provider_turn(&session, &first.attempt, &first_id)
            .await,
        CancelOutcome::Cancelled
    );
    assert_eq!(
        settled_count(&world, "first"),
        1,
        "the answer to the cancelled prompt had already settled it when the cancel returned"
    );
    assert_eq!(
        world.recorder.settled("agent-a", "first").await,
        TurnOutcome::Cancelled
    );

    let third = slow_running(&adapter, &world, &session, "third").await;
    assert_eq!(world.received_method("session/cancel").len(), 1);
    assert_eq!(world.received_method("session/prompt").len(), 2);
    assert_eq!(settled_count(&world, "third"), 0);
    adapter.cancel_turn(&session, &third.attempt).await.unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "third").await,
        TurnOutcome::Cancelled
    );
}

#[tokio::test]
async fn a_cancel_the_agent_never_answers_is_unproven() {
    let world = World::new("stubborn");
    let adapter = AntigravityAcp::new(
        Arc::new(ProcfsHost),
        AcpConfig {
            cancel_deadline: Duration::from_millis(300),
            ..world.config(&[])
        },
    )
    .with_observer(world.recorder.clone());
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    let stubborn = turn("stubborn", "STUBBORN please");
    adapter.deliver_turn(&session, &stubborn).await.unwrap();
    let id = adapter
        .turn_identity(&session, &stubborn.attempt)
        .await
        .unwrap();
    world
        .recorder
        .until("stubborn turn to start", |seen| {
            seen.iter()
                .any(|(_, s)| *s == Seen::Text("stubborn".into(), "stubborn".into()))
        })
        .await;

    assert_eq!(
        adapter
            .cancel_provider_turn(&session, &stubborn.attempt, &id)
            .await,
        CancelOutcome::Unknown
    );
    assert_eq!(world.received_method("session/cancel").len(), 1);
    assert_eq!(settled_count(&world, "stubborn"), 0);
}

#[tokio::test]
async fn an_error_followed_by_eof_is_reported_before_the_prompt_settles() {
    let world = World::new("error-eof");
    let adapter = world.adapter(&[]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    let error = serde_json::json!({ "code": 429, "message": "rate limited", "data": { "retryAfterMs": 5000 } });
    world
        .recorder
        .hold_errors
        .store(true, std::sync::atomic::Ordering::SeqCst);
    adapter
        .deliver_turn(&session, &turn("boom", &format!("FAILEOF {error}")))
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(20),
        world.recorder.error_entered.notified(),
    )
    .await
    .expect("the provider error is never reported");

    let early = tokio::time::timeout(
        Duration::from_millis(300),
        world.recorder.settled("agent-a", "boom"),
    )
    .await;
    assert!(
        early.is_err(),
        "the host closing settled the prompt while its error was still being reported: {early:?}"
    );
    world.recorder.error_release.notify_one();
    assert!(matches!(
        world.recorder.settled("agent-a", "boom").await,
        TurnOutcome::Failed(_)
    ));
    let signals = world.recorder.errors_of("boom");
    assert_eq!(signals.len(), 1, "{signals:?}");
    assert_eq!(signals[0].retry_after_ms, Some(5_000));
    assert_eq!(settled_count(&world, "boom"), 1);
}

#[tokio::test]
async fn transport_loss_during_a_cancel_is_unproven() {
    let world = World::new("cancel-loss");
    let adapter = world.adapter(&[]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    let dying = turn("dying", "DIEONCANCEL please");
    adapter.deliver_turn(&session, &dying).await.unwrap();
    let id = adapter
        .turn_identity(&session, &dying.attempt)
        .await
        .unwrap();
    world
        .recorder
        .until("dying turn to start", |seen| {
            seen.iter()
                .any(|(_, s)| *s == Seen::Text("dying".into(), "dying".into()))
        })
        .await;

    assert_eq!(
        adapter
            .cancel_provider_turn(&session, &dying.attempt, &id)
            .await,
        CancelOutcome::Unknown,
        "the host dying says nothing about whether the prompt was cancelled"
    );
    assert!(matches!(
        world.recorder.settled("agent-a", "dying").await,
        TurnOutcome::Failed(_)
    ));
}

#[tokio::test]
async fn a_cancel_stuck_behind_the_session_is_unproven_at_its_deadline() {
    let world = World::new("cancel-stuck");
    let adapter = AntigravityAcp::new(
        Arc::new(ProcfsHost),
        AcpConfig {
            cancel_deadline: Duration::from_millis(300),
            ..world.config(&[])
        },
    )
    .with_observer(world.recorder.clone());
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    let wedge = turn("wedge", "WEDGE now");
    let big = turn("big", &"x".repeat(400_000));
    adapter.deliver_turn(&session, &wedge).await.unwrap();
    adapter.deliver_turn(&session, &big).await.unwrap();
    let id = adapter.turn_identity(&session, &big.attempt).await.unwrap();
    // The agent stops reading after answering, so the pump ends up blocked writing the next prompt.
    assert_eq!(
        world.recorder.settled("agent-a", "wedge").await,
        TurnOutcome::Completed
    );

    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        adapter.cancel_provider_turn(&session, &big.attempt, &id),
    )
    .await
    .expect("a cancel must give up at its deadline");
    assert_eq!(outcome, CancelOutcome::Unknown);
    assert_eq!(settled_count(&world, "big"), 0);
}

#[tokio::test]
async fn a_cancel_that_gave_up_still_fences_the_successor() {
    let world = World::new("cancel-fence");
    let adapter = AntigravityAcp::new(
        Arc::new(ProcfsHost),
        AcpConfig {
            cancel_deadline: Duration::from_millis(300),
            ..world.config(&[])
        },
    )
    .with_observer(world.recorder.clone());
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    let deaf = turn("deaf", "DEAF now");
    let next = turn("next", "echo me");
    adapter.deliver_turn(&session, &deaf).await.unwrap();
    adapter.deliver_turn(&session, &next).await.unwrap();
    world
        .recorder
        .until("deaf turn to start", |seen| {
            seen.iter()
                .any(|(_, s)| *s == Seen::Text("deaf".into(), "deaf".into()))
        })
        .await;

    // The agent has stopped reading, so cancels pile up in the pipe until one write cannot finish.
    let mut gave_up = false;
    for _ in 0..20_000 {
        if adapter.cancel_turn(&session, &deaf.attempt).await.is_err() {
            gave_up = true;
            break;
        }
    }
    assert!(gave_up, "the pipe never filled");

    std::fs::write(world.root.join("store/answer"), b"").unwrap();
    let early = tokio::time::timeout(
        Duration::from_millis(300),
        world.recorder.settled("agent-a", "deaf"),
    )
    .await;
    assert!(
        early.is_err(),
        "the prompt finished, freeing its successor, while its cancel write was still pending"
    );

    std::fs::write(world.root.join("store/resume"), b"").unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "deaf").await,
        TurnOutcome::Completed
    );
    assert_eq!(
        world.recorder.settled("agent-a", "next").await,
        TurnOutcome::Completed
    );
    let received = world.received();
    let next_at = received
        .iter()
        .position(|(_, m)| {
            m["method"] == "session/prompt" && m["params"]["prompt"][0]["text"] == "echo me"
        })
        .expect("the successor reached the agent");
    assert!(
        received[..next_at]
            .iter()
            .any(|(_, m)| m["method"] == "session/cancel")
    );
    assert!(
        received[next_at..]
            .iter()
            .all(|(_, m)| m["method"] != "session/cancel"),
        "a cancel was written after the successor started"
    );
}

fn requesting(world: &World, model: &str) -> LaunchSpec {
    LaunchSpec {
        model: Some(model.into()),
        ..world.spec()
    }
}

#[tokio::test]
async fn the_agent_reported_model_is_usage_before_the_settle_never_the_requested_one() {
    for flag in ["--model-config=gemini-3-pro", "--model-legacy=gemini-3-pro"] {
        let world = World::new("model");
        let adapter = world.adapter(&[flag]);
        let key = key("agent-a");
        let spec = requesting(&world, "requested-model");
        let prepared = adapter.prepare(&key, &spec).await.unwrap();
        let binding = SessionBinding::fresh(prepared);
        let session = adapter.spawn(&key, &spec, &binding).await.unwrap();
        adapter
            .deliver_turn(&session, &turn("run", "hello"))
            .await
            .unwrap();
        assert_eq!(
            world.recorder.settled("agent-a", "run").await,
            TurnOutcome::Completed
        );
        let usage = world.recorder.usage_of("run");
        assert_eq!(usage.len(), 1, "{flag}: {usage:?}");
        let call = usage[0].call.clone().unwrap();
        assert_eq!(
            (call.call_key.as_str(), call.model_key.as_str()),
            ("run", "gemini-3-pro"),
            "{flag}"
        );
        assert_eq!(
            usage[0].session,
            Some(key.sample_session(binding.session_gen))
        );
    }
}

#[tokio::test]
async fn an_agent_that_names_no_model_reports_no_usage() {
    let world = World::new("nomodel");
    let adapter = world.adapter(&[]);
    let key = key("agent-a");
    let spec = requesting(&world, "requested-model");
    let prepared = adapter.prepare(&key, &spec).await.unwrap();
    let session = adapter
        .spawn(&key, &spec, &SessionBinding::fresh(prepared))
        .await
        .unwrap();
    adapter
        .deliver_turn(&session, &turn("run", "hello"))
        .await
        .unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "run").await,
        TurnOutcome::Completed
    );
    assert!(world.recorder.usage.lock().is_empty());
}

#[tokio::test]
async fn a_mid_session_model_change_is_the_model_the_next_answers_report() {
    let world = World::new("setmodel");
    let adapter = world.adapter(&["--model-config=gemini-3-pro"]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    for (intent, text) in [
        ("before", "hello"),
        ("switch", "SETMODEL:gemini-4-neon"),
        ("after", "hello again"),
    ] {
        adapter
            .deliver_turn(&session, &turn(intent, text))
            .await
            .unwrap();
        assert_eq!(
            world.recorder.settled("agent-a", intent).await,
            TurnOutcome::Completed
        );
    }
    assert_eq!(world.recorder.models_of("before"), ["gemini-3-pro"]);
    assert_eq!(world.recorder.models_of("switch"), ["gemini-4-neon"]);
    assert_eq!(world.recorder.models_of("after"), ["gemini-4-neon"]);
}

#[tokio::test]
async fn a_loaded_session_reports_the_model_its_load_named() {
    let world = World::new("loadmodel");
    let adapter = world.adapter(&["--load-session", "--model-legacy=gemini-3-pro"]);
    let (_, first) = launch(&adapter, &world, "agent-a").await;
    adapter.terminate(&first).await.unwrap();
    let binding = rebind(&adapter, &world, "agent-a").await;
    let resumed = adapter
        .resume(
            &key("agent-a"),
            &world.spec(),
            &first.external_session_id,
            &binding,
        )
        .await
        .unwrap();
    adapter
        .deliver_turn(&resumed, &turn("after-load", "again"))
        .await
        .unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "after-load").await,
        TurnOutcome::Completed
    );
    let usage = world.recorder.usage_of("after-load");
    assert_eq!(world.recorder.models_of("after-load"), ["gemini-3-pro"]);
    assert_eq!(
        usage[0].session,
        Some(key("agent-a").sample_session(binding.session_gen))
    );
}

async fn run_turns(
    adapter: &AntigravityAcp,
    world: &World,
    session: &SessionLaunch,
    turns: &[(&str, &str)],
) {
    for (intent, text) in turns {
        adapter
            .deliver_turn(session, &turn(intent, text))
            .await
            .unwrap();
        assert_eq!(
            world.recorder.settled("agent-a", intent).await,
            TurnOutcome::Completed
        );
    }
}

#[tokio::test]
async fn a_config_snapshot_without_a_model_withdraws_it_and_stops_usage() {
    let world = World::new("clearmodel");
    let adapter = world.adapter(&["--model-config=gemini-3-pro"]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    run_turns(
        &adapter,
        &world,
        &session,
        &[
            ("before", "hello"),
            ("clear", "CLEARMODEL"),
            ("after", "hello again"),
        ],
    )
    .await;
    assert_eq!(world.recorder.models_of("before"), ["gemini-3-pro"]);
    assert!(world.recorder.usage_of("clear").is_empty());
    assert!(world.recorder.usage_of("after").is_empty());
}

#[tokio::test]
async fn a_model_switch_written_right_behind_session_new_is_the_first_prompts_model() {
    let world = World::new("postnew");
    let adapter = world.adapter(&[
        "--model-config=gemini-3-pro",
        "--post-new-model=gemini-4-neon",
    ]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    run_turns(&adapter, &world, &session, &[("first", "hello")]).await;
    assert_eq!(world.recorder.models_of("first"), ["gemini-4-neon"]);
}

#[tokio::test]
async fn a_model_switch_written_right_behind_a_prompt_answer_applies_only_to_the_next() {
    let world = World::new("postreply");
    let adapter = world.adapter(&["--model-config=gemini-3-pro"]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    run_turns(
        &adapter,
        &world,
        &session,
        &[
            ("switch", "POST_REPLY_SETMODEL:gemini-4-neon"),
            ("next", "hello"),
        ],
    )
    .await;
    assert_eq!(world.recorder.models_of("switch"), ["gemini-3-pro"]);
    assert_eq!(world.recorder.models_of("next"), ["gemini-4-neon"]);
}

#[tokio::test]
async fn a_model_switch_after_output_mid_turn_reports_both_models_before_the_settle() {
    let world = World::new("midturn");
    let adapter = world.adapter(&["--model-config=gemini-3-pro"]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    run_turns(
        &adapter,
        &world,
        &session,
        &[
            ("switch", "MIDTURN_SETMODEL:gemini-4-neon"),
            ("next", "hello"),
        ],
    )
    .await;
    let calls: Vec<_> = world
        .recorder
        .usage_of("switch")
        .into_iter()
        .map(|sample| {
            let call = sample.call.unwrap();
            (call.call_key, call.model_key)
        })
        .collect();
    assert_eq!(
        calls,
        [
            ("switch".to_owned(), "gemini-3-pro".to_owned()),
            ("switch#1".to_owned(), "gemini-4-neon".to_owned()),
        ]
    );
    assert_eq!(world.recorder.models_of("next"), ["gemini-4-neon"]);
}

const MCP_AGENT: &str = "agent-acp-mcp";
const MCP_ROLE: &str = "reviewer";
const BEARER: &str = "akort-agent-test-bearer";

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

/// A real daemon, gateway and per-agent `mcp.sock` in front of an ACP adapter configured with the real `akort-mcp-bridge`.
struct McpRig {
    world: World,
    daemon: Arc<AkortDaemon>,
    sockets: Arc<AgentSockets>,
    adapter: Arc<WithAgentSockets>,
    bridge: PathBuf,
    spec: LaunchSpec,
}

impl McpRig {
    async fn new(label: &str, flags: &[&str]) -> Self {
        let world = World::new(label);
        let state_dir = world.root.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let daemon = akort_daemon_runtime::daemon::test_support::template::open(
            DaemonConfig::new(&state_dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open daemon");
        daemon
            .host(|tx| {
                register_source(
                    tx,
                    "antigravity",
                    ACCOUNT,
                    ACCOUNT,
                    100,
                    SourceBinding::OwnHome,
                )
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
        let acp = AntigravityAcp::new(
            Arc::new(ProcfsHost),
            AcpConfig {
                mcp_bridge: Some(McpBridge {
                    command: bridge.display().to_string(),
                    args: vec!["stdio".into()],
                }),
                ..world.config(flags)
            },
        )
        .with_observer(world.recorder.clone());
        let adapter = Arc::new(WithAgentSockets::new(Arc::new(acp), sockets.clone()));
        let spec = LaunchSpec {
            env: [(ENV_AGENT_TOKEN.to_owned(), bearer)].into(),
            ..world.spec()
        };
        Self {
            world,
            daemon,
            sockets,
            adapter,
            bridge,
            spec,
        }
    }

    fn bearer(&self) -> &str {
        &self.spec.env[ENV_AGENT_TOKEN]
    }

    async fn bind(&self, session_gen: i64) -> SessionBinding {
        let prepared = self
            .adapter
            .prepare(&key(MCP_AGENT), &self.spec)
            .await
            .unwrap();
        SessionBinding {
            session_gen,
            resume_attempt_id: format!("attempt-{session_gen}"),
            ..SessionBinding::fresh(prepared)
        }
    }

    /// The `akort` server each `session/new` or `session/load` handed the agent must be the real bridge on this agent's `mcp.sock`.
    fn assert_handed_bridge(&self, method: &str) {
        let endpoint = agent_mcp_endpoint(&self.world.root.join("state"), MCP_AGENT).unwrap();
        let calls = self.world.received_method(method);
        assert!(!calls.is_empty(), "no {method} reached the agent");
        for (_, call) in calls {
            assert_eq!(
                call["params"]["mcpServers"],
                serde_json::json!([{
                    "name": "akort",
                    "command": self.bridge.display().to_string(),
                    "args": ["stdio", endpoint],
                    "env": [{ "name": ENV_AGENT_TOKEN, "value": self.bearer() }],
                }]),
                "{method}"
            );
        }
    }

    /// Drives one turn in which the agent lists the tools and calls one through its own copy of the bridge.
    async fn call_through_bridge(&self, launch: &SessionLaunch, intent: &str) {
        let request = turn(intent, r#"CALL_MCP:akort.docs:{"action":"index"}"#);
        self.adapter.deliver_turn(launch, &request).await.unwrap();
        assert_eq!(
            self.world.recorder.settled(MCP_AGENT, intent).await,
            TurnOutcome::Completed
        );
        let result = mcp_results(&self.world, &launch.external_session_id)
            .pop()
            .expect("the agent logged no MCP exchange");
        assert!(
            result.get("error").is_none(),
            "MCP exchange failed: {result}"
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

fn mock_log(world: &World) -> Vec<Value> {
    std::fs::read_to_string(world.root.join("mock.log"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn mcp_results(world: &World, session_id: &str) -> Vec<Value> {
    mock_log(world)
        .into_iter()
        .filter(|entry| entry["sid"] == session_id)
        .filter_map(|entry| entry.get("mcp_result").cloned())
        .collect()
}

#[tokio::test]
async fn spawn_and_resume_hand_the_agent_a_working_akort_bridge() {
    let rig = McpRig::new("mcp", &["--load-session"]).await;
    let k = key(MCP_AGENT);
    let binding = rig.bind(1).await;
    let first = rig.adapter.spawn(&k, &rig.spec, &binding).await.unwrap();
    rig.assert_handed_bridge("session/new");
    rig.call_through_bridge(&first, "via-new").await;

    assert_eq!(
        rig.adapter.terminate(&first).await,
        Ok(TerminateOutcome::NotRunning)
    );
    let binding = rig.bind(2).await;
    let resumed = rig
        .adapter
        .resume(&k, &rig.spec, &first.external_session_id, &binding)
        .await
        .unwrap();
    assert_eq!(resumed.external_session_id, first.external_session_id);
    rig.assert_handed_bridge("session/load");
    rig.call_through_bridge(&resumed, "via-load").await;

    let host_env: Vec<bool> = mock_log(&rig.world)
        .into_iter()
        .filter_map(|entry| entry.get("host_env_has_agent_token")?.as_bool())
        .collect();
    assert!(!host_env.is_empty());
    assert!(
        host_env.iter().all(|has| !has),
        "the bearer reached the agent host's own environment: {host_env:?}"
    );
    rig.finish().await;
}

/// A spec for a bridged launch carrying `token` and `endpoint` as given.
fn bridge_spec(world: &World, token: Option<&str>, endpoint: Option<&str>) -> LaunchSpec {
    let mut spec = world.spec();
    for (name, value) in [(ENV_AGENT_TOKEN, token), (ENV_MCP_SOCK, endpoint)] {
        if let Some(value) = value {
            spec.env.insert(name.to_owned(), value.to_owned());
        }
    }
    spec
}

fn bridged(world: &World, state_dir: Option<PathBuf>, flags: &[&str]) -> AntigravityAcp {
    AntigravityAcp::new(
        Arc::new(ProcfsHost),
        AcpConfig {
            mcp_bridge: Some(McpBridge {
                command: "/opt/akort-mcp-bridge".into(),
                args: vec!["stdio".into()],
            }),
            state_dir,
            ..world.config(flags)
        },
    )
}

#[tokio::test]
async fn a_launch_without_a_bearer_or_endpoint_is_refused_not_given_an_mcp_less_session() {
    let world = World::new("mcp-refuse");
    let adapter = bridged(&world, world.config(&[]).state_dir, &["--load-session"]);
    let k = key("agent-a");
    let binding = SessionBinding::fresh(adapter.prepare(&k, &world.spec()).await.unwrap());
    for spec in [
        bridge_spec(&world, None, Some("/tmp/akacp-endpoint.sock")),
        bridge_spec(&world, Some(""), Some("/tmp/akacp-endpoint.sock")),
    ] {
        let spawned = adapter.spawn(&k, &spec, &binding).await;
        assert!(
            matches!(spawned, Err(PoolError::LaunchRefused(_))),
            "{spawned:?}"
        );
        let resumed = adapter.resume(&k, &spec, "any-session", &binding).await;
        assert!(
            matches!(resumed, Err(PoolError::LaunchRefused(_))),
            "{resumed:?}"
        );
    }
    assert!(world.received_method("session/new").is_empty());
    assert!(world.received_method("session/load").is_empty());

    let no_state = bridged(&world, None, &[]);
    let spawned = no_state
        .spawn(
            &k,
            &bridge_spec(&world, Some(BEARER), None),
            &SessionBinding::fresh(Prepared::default()),
        )
        .await;
    assert!(
        matches!(&spawned, Err(PoolError::LaunchRefused(reason)) if reason.contains("state_dir")),
        "{spawned:?}"
    );
}

#[tokio::test]
async fn the_endpoint_falls_back_to_the_state_dir_and_no_bridge_means_no_servers() {
    let world = World::new("mcp-endpoint");
    let adapter = bridged(&world, world.config(&[]).state_dir, &[]);
    let k = key("agent-a");
    let spec = bridge_spec(&world, Some(BEARER), None);
    let prepared = adapter.prepare(&k, &spec).await.unwrap();
    adapter
        .spawn(&k, &spec, &SessionBinding::fresh(prepared))
        .await
        .unwrap();
    let endpoint = agent_mcp_endpoint(&world.root.join("state"), "agent-a").unwrap();
    let sent = world.received_method("session/new");
    assert_eq!(
        sent[0].1["params"]["mcpServers"][0]["args"],
        serde_json::json!(["stdio", endpoint])
    );

    let plain = World::new("mcp-none");
    let adapter = plain.adapter(&[]);
    launch(&adapter, &plain, "agent-a").await;
    let sent = plain.received_method("session/new");
    assert_eq!(sent[0].1["params"]["mcpServers"], serde_json::json!([]));
}
