//! L7b/D4: an outage hold gates the claim, the supervisor proves recovery, and the Owner's ResumeAgent releases each hold reason.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::common;
use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_harness::adapters::local_v1::{LocalOpenAiV1, LocalV1Config};
use akort_daemon_harness::hibernation::{Hibernator, WakeOutcome};
use akort_daemon_harness::memory::FakeSampler;
use akort_daemon_harness::outage::{HealthBridge, Supervisor, due_set};
use akort_daemon_harness::runner::PoolRunner;
use akort_daemon_harness::settle::{FanOut, Settled, SettlementBridge, TurnLedger};
use akort_daemon_kernel::Io;
use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::outbox::OUTBOX_KIND_SEND;
use akort_daemon_kernel::session::{
    HandleState, ProviderSignal, QuotaWindowKind, RuntimeClass, SessionKey,
};
use akort_daemon_kernel::state::{
    AccountEndpoint, ActiveAttempt, AgentHold, AgentMeta, AttemptKind, AttemptPhase, DaemonState,
    HoldReason, PendingRouteSwitch,
};
use akort_daemon_kernel::usage::{CallUsage, SampleSession, UsageSample};
use akort_daemon_mission::harness::session_store as store;
use akort_daemon_mission::mission::{
    AgentOutboxPayload, OWNER_RECOVERED_COLD, OutboxRetry, send_intent_key,
};
use akort_daemon_routing::capacity::DEFAULT_ACCOUNT_CAPACITY;
use akort_daemon_routing::routing::accounts::{SourceBinding, register_source};
use akort_daemon_runtime::bound;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_proto::v1;
use akort_providers::pool::{
    FakeAdapter, LaunchSpec, ProbeOutcome, RuntimeAdapter, TurnAttempt, TurnObserver, TurnOutcome,
};
use akort_providers::registry::RuntimeTable;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use common::{TestDir, assert_accepted, assert_rejected, entity, meta, owner};
use parking_lot::Mutex;
use tokio::sync::Notify;

const MISSION: &str = "mission-oa";
const ACCOUNT: &str = "acct-oa";
const HARNESS: &str = "local-v1";
const POOL: &str = "pool-oa";
const LEAD: &str = "agent-oa-lead";

fn local_config(base: &str) -> LocalV1Config {
    LocalV1Config {
        base_url: Some(base.into()),
        model: "test-model".into(),
        request_timeout: std::time::Duration::from_secs(10),
        ..LocalV1Config::default()
    }
}

fn agent_id(n: usize) -> String {
    format!("agent-oa-{n}")
}

fn thread_id(n: usize) -> String {
    format!("thread-oa-{n}")
}

fn attempt_of(agent: &str) -> TurnAttempt {
    TurnAttempt {
        intent_key: format!("send:{agent}:o1"),
        turn_id: format!("turn-{agent}-o1"),
        turn_generation: 1,
    }
}

fn network_signal() -> ProviderSignal {
    ProviderSignal {
        network_failure: true,
        reason_code: "connect_refused".into(),
        ..Default::default()
    }
}

fn quota_signal(resets_at: chrono::DateTime<chrono::Utc>) -> ProviderSignal {
    ProviderSignal {
        http_status: Some(429),
        quota_window: Some(QuotaWindowKind::FiveHour),
        resets_at: Some(resets_at),
        reason_code: "quota".into(),
        ..Default::default()
    }
}

/// A toggleable provider endpoint: `/v1/models` is the reachability probe, `/v1/chat/completions` the turn stream.
struct Endpoint {
    up: AtomicBool,
    probes: AtomicUsize,
    accepted: Mutex<Vec<serde_json::Value>>,
    refused: AtomicUsize,
    on_probe: Mutex<Option<(Arc<AkortDaemon>, String)>>,
}

async fn models(State(endpoint): State<Arc<Endpoint>>) -> StatusCode {
    endpoint.probes.fetch_add(1, Ordering::SeqCst);
    let moved = endpoint.on_probe.lock().take();
    if let Some((daemon, account)) = moved {
        daemon
            .host(move |tx| {
                tx.internal()
                    .accounts
                    .entry(account)
                    .or_default()
                    .probe_epoch += 1;
                Ok(())
            })
            .await
            .expect("host")
            .expect("bump epoch");
    }
    match endpoint.up.load(Ordering::SeqCst) {
        true => StatusCode::OK,
        false => StatusCode::SERVICE_UNAVAILABLE,
    }
}

fn sse(value: serde_json::Value) -> String {
    format!("data: {value}\n\n")
}

async fn completions(State(endpoint): State<Arc<Endpoint>>, body: axum::body::Bytes) -> Response {
    let body = match endpoint.up.load(Ordering::SeqCst) {
        true => {
            endpoint
                .accepted
                .lock()
                .push(serde_json::from_slice(&body).expect("json request"));
            [
                sse(serde_json::json!({"choices":[{"index":0,"delta":{"content":"resumed"}}]})),
                sse(serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})),
                "data: [DONE]\n\n".to_owned(),
            ]
            .concat()
        }
        false => {
            endpoint.refused.fetch_add(1, Ordering::SeqCst);
            sse(serde_json::json!({"choices":[{"index":0,"delta":{"content":"cut"}}]}))
        }
    };
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(axum::body::Body::from(body))
        .unwrap()
}

async fn serve_endpoint(up: bool) -> (String, Arc<Endpoint>) {
    let endpoint = Arc::new(Endpoint {
        up: AtomicBool::new(up),
        probes: AtomicUsize::new(0),
        accepted: Mutex::new(Vec::new()),
        refused: AtomicUsize::new(0),
        on_probe: Mutex::new(None),
    });
    let app = Router::new()
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(completions))
        .with_state(endpoint.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, endpoint)
}

/// Wakes a waiter once a turn settled in the runtime, so the ledger tick never races the adapter.
#[derive(Default)]
struct Settled1(Notify);

impl TurnObserver for Settled1 {
    fn on_usage<'a>(&'a self, _: &'a str, _: UsageSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(
        &'a self,
        _: &'a str,
        _: akort_daemon_kernel::usage::CommandSample,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_turn_settled<'a>(&'a self, _: &'a str, _: &'a TurnAttempt, _: TurnOutcome) -> Io<'a, ()> {
        Box::pin(async move { self.0.notify_one() })
    }
}

struct TestSpecs;

impl LaunchSpecSource for TestSpecs {
    fn launch_spec(&self, _: &DaemonState, _: &SessionKey) -> Result<LaunchSpec, WorkspaceError> {
        Ok(LaunchSpec {
            cwd: std::env::temp_dir(),
            ..LaunchSpec::default()
        })
    }
}

struct Rig {
    _dir: TestDir,
    clock: Arc<ManualClock>,
    daemon: Arc<AkortDaemon>,
    ledger: Arc<TurnLedger>,
    bridge: HealthBridge,
    endpoint: Arc<Endpoint>,
    supervisor: Supervisor,
}

impl Rig {
    /// `agents` Running agents on one account whose turn is open; `probe` points the account at the toggleable endpoint.
    async fn new(label: &str, agents: usize, probe: bool) -> Self {
        let dir = TestDir::new(label);
        let clock = common::clock();
        let daemon = common::open_plain(&dir, ids::ENV_LOCAL, clock.clone());
        let (base, endpoint) = serve_endpoint(true).await;
        let adapters: BTreeMap<String, Arc<dyn RuntimeAdapter>> = match probe {
            true => BTreeMap::from([(
                HARNESS.to_owned(),
                Arc::new(LocalOpenAiV1::new(local_config(&base))) as Arc<dyn RuntimeAdapter>,
            )]),
            false => BTreeMap::new(),
        };
        daemon
            .host(move |tx| {
                tx.put(v1::Mission {
                    r#ref: Some(tx.make_ref("missions", MISSION, 1)),
                    pause_phase: Some(v1::PausePhase::Live as i32),
                    owner_epoch: 1,
                    ..Default::default()
                });
                tx.put(v1::Account {
                    r#ref: Some(tx.make_ref("accounts", ACCOUNT, 1)),
                    harness_key: HARNESS.into(),
                    status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                    health: Some(v1::AccountHealth::Healthy as i32),
                    ..Default::default()
                });
                register_source(
                    tx,
                    "local_v1",
                    ACCOUNT,
                    ACCOUNT,
                    0,
                    SourceBinding::Endpoint(&base),
                )
                .expect("source");
                for n in 0..agents {
                    seed_running(tx, n);
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed");
        let ledger = Arc::new(TurnLedger::manual(daemon.clone()));
        let bridge = HealthBridge::new(ledger.clone());
        let supervisor = Supervisor::new(daemon.clone(), adapters);
        Self {
            _dir: dir,
            clock,
            daemon,
            ledger,
            bridge,
            endpoint,
            supervisor,
        }
    }

    fn agent(&self, n: usize) -> String {
        agent_id(n)
    }

    fn meta(&self, agent: &str) -> AgentMeta {
        self.daemon
            .read(|s| s.internal.agents.get(agent).cloned().expect("meta"))
    }

    fn state(&self, agent: &str) -> Option<i32> {
        self.daemon
            .read(|s| s.get::<v1::Agent>(agent).and_then(|a| a.state))
    }

    fn wakes(&self, agent: &str, prefix: &str) -> usize {
        self.meta(agent)
            .system_inbox
            .iter()
            .filter(|wake| wake.key.starts_with(prefix))
            .count()
    }

    async fn close(&self, agent: &str, signal: ProviderSignal) {
        let attempt = attempt_of(agent);
        let pin = self.daemon.read(|s| s.tables.pins[agent].generation);
        self.ledger.expect(agent, &attempt, pin);
        self.ledger.started(&attempt.intent_key).await;
        self.bridge.on_provider_error(agent, &attempt, signal).await;
        self.ledger
            .settled(agent, &attempt, TurnOutcome::Failed("provider".into()));
        let terminals = self.ledger.tick().await.terminals;
        assert_eq!(
            terminals,
            vec![(attempt.intent_key.clone(), Settled::OutageClosed)]
        );
    }

    async fn owner_resume(&self, agent: &str) -> v1::Receipt {
        self.daemon
            .submit(
                &owner(),
                v1::ResumeAgentRequest {
                    meta: meta(entity(agent), 0),
                    ..Default::default()
                },
            )
            .await
            .expect("resume")
    }

    fn due(&self, account: &str) -> Option<akort_daemon_harness::outage::DueAccount> {
        let now = self.daemon.now().timestamp_millis();
        self.daemon
            .read(|s| due_set(s, now))
            .into_iter()
            .find(|due| due.account == account)
    }

    fn reason(&self, agent: &str) -> String {
        self.daemon.read(|s| {
            s.get::<v1::Agent>(agent)
                .and_then(|a| a.overlay.clone())
                .and_then(|o| o.error)
                .map(|e| e.reason_code)
                .unwrap_or_default()
        })
    }
}

fn seed_running(tx: &mut akort_daemon_kernel::storage::Tx, n: usize) {
    let agent = agent_id(n);
    let attempt = attempt_of(&agent);
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", &agent, 1)),
        thread_id: thread_id(n),
        role_key: "implementer".into(),
        state: Some(v1::AgentState::Running as i32),
        ..Default::default()
    });
    tx.put(v1::Pin {
        r#ref: Some(tx.make_ref("pins", &agent, 1)),
        agent_id: agent.clone(),
        route: Some(v1::RouteTarget {
            harness_key: HARNESS.into(),
            model_key: "test-model".into(),
            ..Default::default()
        }),
        account_key: ACCOUNT.into(),
        generation: 1,
        ..Default::default()
    });
    tx.internal().agents.insert(
        agent.clone(),
        AgentMeta {
            mission_id: MISSION.into(),
            turn_id: attempt.turn_id.clone(),
            turn_generation: 1,
            pin_high_water: 1,
            turn_settled: false,
            active_attempt: Some(ActiveAttempt {
                intent_key: attempt.intent_key,
                turn_id: attempt.turn_id,
                turn_generation: 1,
                kind: AttemptKind::Send,
                key: Default::default(),
                session_gen: 1,
                session_bind_token: "bind".into(),
                pin_generation: 1,
                phase: AttemptPhase::Accepted {
                    provider_turn_id: None,
                },
            }),
            ..Default::default()
        },
    );
    tx.internal()
        .missions
        .entry(MISSION.into())
        .or_default()
        .owner_epoch = 1;
    let account = tx.internal().accounts.entry(ACCOUNT.into()).or_default();
    account.pool_key = POOL.into();
    // As a registered account has; with one slot, the lead's notice of a stop would keep the agent from its re-pin.
    account.aimd_window = DEFAULT_ACCOUNT_CAPACITY;
    account.aimd_capacity = DEFAULT_ACCOUNT_CAPACITY;
    let mut pin = tx.get::<v1::Pin>(&agent).cloned().expect("pin");
    let route = pin.route.get_or_insert_with(Default::default);
    route.pool_key = POOL.into();
    route.execution_mode = Some(v1::RouteExecutionMode::LocalExecution as i32);
    let route = route.clone();
    tx.put(pin);
    tx.put(v1::RouteEvent {
        r#ref: Some(tx.make_ref("route_events", &format!("oa-route-{n}"), 1)),
        agent_id: agent.clone(),
        to_route: Some(route),
        to_account_key: ACCOUNT.into(),
        pin_generation: 1,
        ..Default::default()
    });
    tx.put(v1::Agent {
        parent_id: Some(LEAD.into()),
        ..tx.get::<v1::Agent>(&agent).cloned().expect("agent")
    });
    if tx.get::<v1::Agent>(LEAD).is_none() {
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", LEAD, 1)),
            thread_id: "thread-oa-lead".into(),
            role_key: "lead".into(),
            state: Some(v1::AgentState::Waiting as i32),
            ..Default::default()
        });
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", LEAD, 1)),
            agent_id: LEAD.into(),
            account_key: ACCOUNT.into(),
            generation: 1,
            ..Default::default()
        });
        tx.internal().agents.insert(
            LEAD.into(),
            AgentMeta {
                mission_id: MISSION.into(),
                turn_settled: true,
                ..Default::default()
            },
        );
    }
}

async fn probes_to_backoff(rig: &Rig) {
    rig.clock.advance(chrono::Duration::seconds(3));
}

#[tokio::test]
async fn network_only_hold_tracked_without_cooldown() {
    let rig = Rig::new("oa-network-only", 1, true).await;
    let agent = rig.agent(0);
    rig.close(&agent, network_signal()).await;
    let id = agent.clone();
    rig.daemon
        .host(move |tx| {
            let mut row = tx.get::<v1::Agent>(&id).cloned().expect("agent");
            row.overlay = None;
            tx.put(row);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let account = rig
        .daemon
        .read(|s| s.get::<v1::Account>(ACCOUNT).cloned().unwrap());
    assert_ne!(
        account.status,
        Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32)
    );
    let due = rig
        .due(ACCOUNT)
        .expect("a durable hold is due without overlay or cooldown");
    assert!(due.probe && !due.timer, "{due:?}");
}

#[tokio::test]
async fn probe_failure_backs_off() {
    let rig = Rig::new("oa-probe-backoff", 1, true).await;
    let agent = rig.agent(0);
    rig.close(&agent, network_signal()).await;
    rig.endpoint.up.store(false, Ordering::SeqCst);
    assert!(
        rig.supervisor.round().await.probed.is_empty(),
        "the close's backoff paces the first probe"
    );
    probes_to_backoff(&rig).await;
    let report = rig.supervisor.round().await;
    assert_eq!(
        report.probed,
        vec![(ACCOUNT.to_owned(), ProbeOutcome::Unreachable)]
    );
    assert_eq!(rig.reason(&agent), "probe_unreachable");
    rig.clock.advance(chrono::Duration::seconds(1));
    rig.supervisor.round().await;
    assert_eq!(
        rig.endpoint.probes.load(Ordering::SeqCst),
        1,
        "a failed probe re-arms the backoff"
    );
    rig.clock.advance(chrono::Duration::seconds(10));
    rig.endpoint.up.store(true, Ordering::SeqCst);
    let report = rig.supervisor.round().await;
    assert_eq!(report.resumed, vec![agent.clone()]);
    assert!(rig.meta(&agent).hold.is_none());
}

#[tokio::test]
async fn stale_probe_result_rejected() {
    let rig = Rig::new("oa-stale-probe", 2, true).await;
    let (first, second) = (rig.agent(0), rig.agent(1));
    rig.close(&first, network_signal()).await;
    probes_to_backoff(&rig).await;
    *rig.endpoint.on_probe.lock() = Some((rig.daemon.clone(), ACCOUNT.to_owned()));
    let report = rig.supervisor.round().await;
    assert_eq!(report.stale, vec![ACCOUNT.to_owned()], "{report:?}");
    assert!(report.resumed.is_empty());
    assert!(
        rig.meta(&first).hold.is_some(),
        "a proof read before the epoch moved resumes nothing"
    );
    rig.close(&second, network_signal()).await;
    assert!(rig.meta(&second).hold.is_some());
}

#[tokio::test]
async fn quota_hold_waits_for_reset_not_probe() {
    let rig = Rig::new("oa-quota", 1, true).await;
    let agent = rig.agent(0);
    let reset = rig.daemon.now() + chrono::Duration::hours(1);
    rig.close(&agent, quota_signal(reset)).await;
    rig.clock.advance(chrono::Duration::minutes(5));
    assert!(rig.supervisor.round().await.resumed.is_empty());
    assert!(rig.meta(&agent).hold.is_some());
    rig.clock.set(reset);
    assert_eq!(rig.supervisor.round().await.resumed, vec![agent.clone()]);
    assert_eq!(
        rig.endpoint.probes.load(Ordering::SeqCst),
        0,
        "only the persisted timer proves a quota hold"
    );
}

#[tokio::test]
async fn cooldown_tracked_after_rollover() {
    let rig = Rig::new("oa-cooldown", 1, true).await;
    let agent = rig.agent(0);
    let reset = rig.daemon.now() + chrono::Duration::hours(1);
    rig.close(&agent, quota_signal(reset)).await;
    let id = agent.clone();
    rig.daemon
        .host(move |tx| {
            let mut pin = tx.get::<v1::Pin>(&id).cloned().expect("pin");
            pin.account_key = "acct-other".into();
            pin.generation += 1;
            tx.put(pin);
            let mut row = tx.get::<v1::Agent>(&id).cloned().expect("agent");
            row.overlay = None;
            tx.put(row);
            tx.internal().agents.get_mut(&id).expect("meta").hold = None;
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let due = rig
        .due(ACCOUNT)
        .expect("the cooled account stays due after rollover, overlay and hold gone");
    assert!(!due.timer && !due.probe, "{due:?}");
    rig.clock.set(reset);
    assert!(rig.due(ACCOUNT).is_some_and(|due| due.timer));
    rig.supervisor.round().await;
    let status = rig
        .daemon
        .read(|s| s.get::<v1::Account>(ACCOUNT).and_then(|a| a.status));
    assert_eq!(
        status,
        Some(v1::AccountLifecycleStatus::AccountStatusActive as i32)
    );
}

#[tokio::test]
async fn no_probe_stays_held_owner_resume_agent() {
    let rig = Rig::new("oa-no-probe", 1, false).await;
    let agent = rig.agent(0);
    rig.close(&agent, network_signal()).await;
    probes_to_backoff(&rig).await;
    let report = rig.supervisor.round().await;
    assert_eq!(
        report.probed,
        vec![(ACCOUNT.to_owned(), ProbeOutcome::Unsupported)]
    );
    assert!(report.resumed.is_empty() && rig.meta(&agent).hold.is_some());
    assert_eq!(rig.reason(&agent), "no_probe");
    assert_accepted(&rig.owner_resume(&agent).await);
    let meta = rig.meta(&agent);
    assert!(meta.hold.is_none());
    assert_eq!(rig.wakes(&agent, "outage-resumed:"), 1);
    assert_eq!(
        rig.reason(&agent),
        "",
        "the overlay is cleared with the hold"
    );
}

#[tokio::test]
async fn stopped_agent_not_resumed() {
    let rig = Rig::new("oa-stopped", 1, true).await;
    let agent = rig.agent(0);
    rig.close(&agent, network_signal()).await;
    let receipt = rig
        .daemon
        .submit(
            &owner(),
            v1::StopAgentRequest {
                meta: meta(entity(&agent), 0),
                turn_id: String::new(),
            },
        )
        .await
        .expect("stop");
    assert_accepted(&receipt);
    probes_to_backoff(&rig).await;
    let report = rig.supervisor.round().await;
    assert!(report.resumed.is_empty(), "{report:?}");
    assert!(rig.meta(&agent).hold.is_some());
    assert_eq!(rig.wakes(&agent, "outage-resumed:"), 0);
    assert_accepted(&rig.owner_resume(&agent).await);
    assert!(
        rig.meta(&agent).hold.is_none(),
        "the Owner's resume releases a Stopped agent's hold too"
    );
    assert_eq!(rig.wakes(&agent, "outage-resumed:"), 1);
}

#[tokio::test]
async fn pending_route_kept_through_outage_close() {
    let rig = Rig::new("oa-pending-route", 1, true).await;
    let agent = rig.agent(0);
    let pending = PendingRouteSwitch {
        route_bytes: Vec::new(),
        account_key: None,
        context_policy: 0,
        requested_generation: 0,
        command_id: "route-1".into(),
        actor: String::new(),
        device_id: String::new(),
        target_bytes: Vec::new(),
    };
    let (id, kept) = (agent.clone(), pending.clone());
    rig.daemon
        .host(move |tx| {
            let meta = tx.internal().agents.get_mut(&id).expect("meta");
            meta.pending_route = Some(kept);
            meta.failback_pending = true;
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    rig.close(&agent, network_signal()).await;
    let meta = rig.meta(&agent);
    assert_eq!(
        meta.pending_route,
        Some(pending),
        "an outage is not an affirmative settle"
    );
    assert!(meta.failback_pending && meta.turn_settled && meta.active_attempt.is_none());
    assert!(matches!(
        meta.hold.map(|h| h.reason),
        Some(HoldReason::Outage { .. })
    ));
}

#[tokio::test]
async fn mixed_network_and_quota_holds_one_account() {
    let rig = Rig::new("oa-mixed", 2, true).await;
    let (net, quota) = (rig.agent(0), rig.agent(1));
    let reset = rig.daemon.now() + chrono::Duration::hours(1);
    rig.close(&net, network_signal()).await;
    rig.close(&quota, quota_signal(reset)).await;
    probes_to_backoff(&rig).await;
    let report = rig.supervisor.round().await;
    assert!(rig.endpoint.probes.load(Ordering::SeqCst) >= 1);
    assert_eq!(
        report.resumed,
        vec![net.clone()],
        "the network probe never resumes the quota-held agent"
    );
    assert!(rig.meta(&net).hold.is_none());
    assert!(rig.meta(&quota).hold.is_some());
    rig.clock.set(reset);
    assert_eq!(rig.supervisor.round().await.resumed, vec![quota.clone()]);
}

fn sample(agent: &str, call_key: &str) -> UsageSample {
    UsageSample {
        context_tokens: 10,
        cumulative_input_tokens: 10,
        session: Some(SampleSession {
            harness_key: HARNESS.into(),
            provider_key: "local".into(),
            account_key: ACCOUNT.into(),
            session_gen: 1,
        }),
        call: Some(CallUsage {
            call_key: format!("{agent}:{call_key}"),
            model_key: "test-model".into(),
            output_tokens: 7,
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn settle_failed_hold_owner_resume() {
    let rig = Rig::new("oa-settle-failed", 1, true).await;
    let agent = rig.agent(0);
    let usage = sample(&agent, "intent-1");
    let (id, kept) = (agent.clone(), usage.clone());
    rig.daemon
        .host(move |tx| {
            let meta = tx.internal().agents.get_mut(&id).expect("meta");
            let attempt = meta.active_attempt.clone().expect("open attempt");
            meta.hold = Some(AgentHold {
                reason: HoldReason::SettleFailed {
                    attempt,
                    usage: vec![kept],
                    truncated_bytes: 4096,
                    truncated_rows: 3,
                },
                since_ms: 1,
            });
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let usage_rows = |daemon: &Arc<AkortDaemon>| {
        let daemon = daemon.clone();
        async move {
            bound::harness::write(&daemon, |tx| {
                Ok(tx
                    .sql
                    .query_row("SELECT COUNT(*) FROM usage_calls", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .unwrap())
            })
            .await
            .unwrap()
        }
    };
    assert_eq!(
        usage_rows(&rig.daemon).await,
        0,
        "the hold keeps the sample out of usage_calls"
    );
    assert_accepted(&rig.owner_resume(&agent).await);
    let meta = rig.meta(&agent);
    assert!(meta.hold.is_none() && meta.active_attempt.is_none() && meta.turn_settled);
    assert_eq!(rig.state(&agent), Some(v1::AgentState::Waiting as i32));
    assert_eq!(
        usage_rows(&rig.daemon).await,
        1,
        "the durable usage sample is replayed"
    );
    let notice = common::agent_transcripts(&rig.daemon)
        .into_iter()
        .filter_map(|item| match item.body {
            Some(v1::transcript_item::Body::Marker(marker)) => Some(marker.label),
            _ => None,
        })
        .find(|label| label.starts_with("settle_failed:"));
    assert_eq!(
        notice.as_deref(),
        Some("settle_failed:truncated 4096 bytes, 3 rows")
    );
}

/// A Waiting agent on the in-process fake runtime with a warm session, a live pin and an open runtime.
struct HeldRig {
    _dir: TestDir,
    daemon: Arc<AkortDaemon>,
    adapter: Arc<FakeAdapter>,
    hibernator: Arc<Hibernator>,
    runner: Arc<PoolRunner>,
    ledger: Arc<TurnLedger>,
    key: SessionKey,
}

async fn held_rig(label: &str, class: RuntimeClass) -> HeldRig {
    let dir = TestDir::new(label);
    let daemon = common::open_plain(&dir, ids::ENV_LOCAL, common::clock());
    let agent = agent_id(0);
    let wake_agent = agent.clone();
    daemon
        .host(move |tx| {
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", MISSION, 1)),
                pause_phase: Some(v1::PausePhase::Live as i32),
                owner_epoch: 1,
                ..Default::default()
            });
            seed_running(tx, 0);
            tx.put(v1::Account {
                r#ref: Some(tx.make_ref("accounts", ACCOUNT, 1)),
                harness_key: HARNESS.into(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                health: Some(v1::AccountHealth::Healthy as i32),
                ..Default::default()
            });
            tx.internal()
                .accounts
                .entry(ACCOUNT.into())
                .or_default()
                .endpoint = Some(AccountEndpoint {
                url: "http://127.0.0.1:9".into(),
                secret: None,
            });
            register_source(
                tx,
                "local_v1",
                ACCOUNT,
                ACCOUNT,
                0,
                SourceBinding::Endpoint("http://127.0.0.1:9"),
            )
            .expect("source");
            tx.internal()
                .agents
                .get_mut(&wake_agent)
                .expect("meta")
                .active_attempt = None;
            tx.internal()
                .agents
                .get_mut(&wake_agent)
                .expect("meta")
                .turn_settled = true;
            let mut row = tx.get::<v1::Agent>(&wake_agent).cloned().expect("agent");
            row.state = Some(v1::AgentState::Waiting as i32);
            tx.put(row);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let adapter = Arc::new(FakeAdapter::new(HARNESS, class));
    let registry = RuntimeTable::empty().with(adapter.clone() as Arc<dyn RuntimeAdapter>);
    let hibernator = Arc::new(
        Hibernator::new(
            daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            common::clock(),
            Arc::new(ProcfsHost),
        )
        .with_registry(&registry)
        .with_launch_specs(Arc::new(TestSpecs)),
    );
    let ledger = Arc::new(TurnLedger::manual(daemon.clone()));
    let runner = Arc::new(PoolRunner::new(
        daemon.clone(),
        &registry,
        hibernator.clone(),
        ledger.clone(),
    ));
    let key = SessionKey {
        agent_id: agent.clone(),
        harness_key: HARNESS.into(),
        provider_key: HARNESS.into(),
        account_key: ACCOUNT.into(),
    };
    let turn = bound::harness::write(&daemon, move |tx| Ok(store::turn_fence(tx, &agent)))
        .await
        .unwrap();
    let launched = hibernator.launch_fresh(&key, turn).await.expect("launch");
    assert!(
        matches!(launched, WakeOutcome::Resumed { .. }),
        "{launched:?}"
    );
    HeldRig {
        _dir: dir,
        daemon,
        adapter,
        hibernator,
        runner,
        ledger,
        key,
    }
}

impl HeldRig {
    async fn hold_session(&self) {
        let key = self.key.clone();
        bound::harness::write(&self.daemon, move |tx| {
            let handle = store::load(tx.sql, &key)?.expect("session");
            store::hold_for_recovery(tx, &key, handle.fence())?;
            Ok(())
        })
        .await
        .unwrap();
    }

    /// The agent's turn may still run on the held session, so its exit and effects cannot be proven.
    async fn open_attempt_on_session(&self) {
        let (key, agent) = (self.key.clone(), agent_id(0));
        bound::harness::write(&self.daemon, move |tx| {
            let handle = store::load(tx.sql, &key)?.expect("session");
            let attempt = attempt_of(&agent);
            tx.internal()
                .agents
                .get_mut(&agent)
                .expect("meta")
                .active_attempt = Some(ActiveAttempt {
                intent_key: attempt.intent_key,
                turn_id: attempt.turn_id,
                turn_generation: 1,
                kind: AttemptKind::Send,
                key: akort_daemon_kernel::state::AttemptKey {
                    harness_key: key.harness_key.clone(),
                    provider_key: key.provider_key.clone(),
                    account_key: key.account_key.clone(),
                },
                session_gen: handle.session_gen,
                session_bind_token: "bind".into(),
                pin_generation: 1,
                phase: AttemptPhase::Accepted {
                    provider_turn_id: None,
                },
            });
            Ok(())
        })
        .await
        .unwrap();
    }

    /// Stamps the open attempt as reserved on the in-process runtime by this very daemon process.
    async fn stamp_attempt_in_this_process(&self) {
        let agent = agent_id(0);
        let instance = akort_daemon_containment::daemon::instance::DaemonInstance::current()
            .expect("procfs identity")
            .encode();
        bound::harness::write(&self.daemon, move |tx| {
            let meta = tx.internal().agents.get_mut(&agent).expect("meta");
            let open = meta.active_attempt.clone().expect("open attempt");
            meta.attempt_daemon = Some(akort_daemon_kernel::state::AttemptDaemon {
                intent_key: open.intent_key,
                turn_id: open.turn_id,
                turn_generation: open.turn_generation,
                instance,
                in_process: true,
            });
            Ok(())
        })
        .await
        .unwrap();
    }

    fn open_attempt(&self) -> Option<ActiveAttempt> {
        self.daemon
            .read(|state| state.internal.agents[&agent_id(0)].active_attempt.clone())
    }

    async fn stop(&self) {
        let receipt = self
            .daemon
            .submit(
                &owner(),
                v1::StopAgentRequest {
                    meta: meta(entity(&agent_id(0)), 0),
                    turn_id: String::new(),
                },
            )
            .await
            .expect("stop");
        assert_accepted(&receipt);
    }

    async fn resume(&self) {
        let receipt = self
            .daemon
            .submit(
                &owner(),
                v1::ResumeAgentRequest {
                    meta: meta(entity(&agent_id(0)), 0),
                    ..Default::default()
                },
            )
            .await
            .expect("resume");
        assert_accepted(&receipt);
    }

    async fn session_state(&self) -> HandleState {
        let key = self.key.clone();
        bound::harness::write(&self.daemon, move |tx| {
            Ok(store::load(tx.sql, &key)?.expect("session").state)
        })
        .await
        .unwrap()
    }

    async fn outbox_state(&self, intent_key: &str) -> String {
        let key = intent_key.to_owned();
        bound::harness::write(&self.daemon, move |tx| {
            Ok(tx
                .sql
                .query_row(
                    "SELECT state FROM outbox WHERE intent_key = ?1",
                    [&key],
                    |row| row.get(0),
                )
                .unwrap())
        })
        .await
        .unwrap()
    }

    fn target() -> v1::Target {
        v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            mission_id: Some(MISSION.into()),
            thread_id: Some(thread_id(0)),
            entity_id: Some(agent_id(0)),
            ..Default::default()
        }
    }

    /// A real staged `SendRequest`; returns the intent key of the Send it wrote.
    async fn send(&self, text: &str) -> String {
        let staged = self
            .daemon
            .submit(
                &owner(),
                v1::StageBatchRequest {
                    meta: meta(Self::target(), 0),
                    batch_id: common::rid(),
                    purpose: Some(v1::StagePurpose::MessageBody as i32),
                    ordinal: 0,
                    digest: akort_daemon_kernel::staging::digest(text.as_bytes()),
                    chunk: text.as_bytes().to_vec(),
                    final_chunk: true,
                },
            )
            .await
            .expect("stage")
            .result
            .expect("staged ref");
        let receipt = self
            .daemon
            .submit(
                &owner(),
                v1::SendRequest {
                    meta: meta(Self::target(), 0),
                    message_ref: Some(staged),
                    ..Default::default()
                },
            )
            .await
            .expect("send");
        assert_accepted(&receipt);
        bound::harness::write(&self.daemon, |tx| {
            Ok(tx
                .sql
                .query_row(
                    "SELECT intent_key FROM outbox WHERE kind = ?1 AND state = 'pending' ORDER BY created_cursor DESC LIMIT 1",
                    [OUTBOX_KIND_SEND],
                    |row| row.get::<_, String>(0),
                )
                .unwrap())
        })
        .await
        .unwrap()
    }

    /// The held session instances the Owner's requests still cover, as the worker samples them.
    async fn requested_sessions(&self) -> Vec<(SessionKey, u64)> {
        bound::harness::write(&self.daemon, |tx| {
            akort_daemon_mission::mission::owner_recovery_sessions(tx, &agent_id(0))
                .map_err(|rejection| store::StoreError::Corrupt(format!("{rejection:?}")))
        })
        .await
        .unwrap()
    }

    fn pins(&self) -> usize {
        self.daemon.read(|s| s.tables.pins.len())
    }

    fn owner_requests(&self) -> usize {
        self.daemon
            .read(|s| s.internal.agents[&agent_id(0)].owner_recovery.len())
    }

    async fn session_hold_id(&self) -> Option<u64> {
        let key = self.key.clone();
        bound::harness::write(&self.daemon, move |tx| Ok(store::session_hold_id(tx, &key)))
            .await
            .unwrap()
    }

    /// Owner-facing record of each cold recovery: the transcript marker naming the native-context discard.
    fn cold_recovery_markers(&self) -> usize {
        common::agent_transcripts(&self.daemon)
            .iter()
            .filter(|item| {
                matches!(
                    &item.body,
                    Some(v1::transcript_item::Body::Marker(marker))
                        if marker.label.starts_with(OWNER_RECOVERED_COLD)
                )
            })
            .count()
    }

    /// Completes `turn` in the runtime and commits it through the ledger, as the real bridge would.
    async fn settle(&self, turn: &TurnAttempt) -> Option<Settled> {
        let mut ticket = self.ledger.ticket(&turn.intent_key).expect("ledger entry");
        SettlementBridge::new(self.ledger.clone())
            .on_turn_settled(&agent_id(0), turn, TurnOutcome::Completed)
            .await;
        self.ledger.tick().await;
        ticket.try_settled()
    }

    fn agent_meta(&self) -> AgentMeta {
        self.daemon
            .read(|s| s.internal.agents[&agent_id(0)].clone())
    }

    async fn set_health(&self, health: v1::AccountHealth) {
        bound::harness::write(&self.daemon, move |tx| {
            let mut account = tx.get::<v1::Account>(ACCOUNT).cloned().expect("account");
            account.health = Some(health as i32);
            tx.put(account);
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn drain_gated(&self) {
        self.daemon
            .drain_agent_outbox_gated(self.runner.as_ref(), self.hibernator.clone())
            .await
            .expect("drain");
    }

    async fn drain(&self) {
        self.daemon
            .drain_agent_outbox(self.runner.as_ref())
            .await
            .expect("drain");
    }
}

/// A pending Send as `SendRequest` writes one; `generation` is the turn generation it was minted for.
async fn enqueue_send(
    daemon: &Arc<AkortDaemon>,
    agent: &str,
    command: &str,
    generation: u64,
) -> String {
    let mut payload = serde_json::to_value(AgentOutboxPayload::Send {
        agent_id: agent.to_owned(),
        thread_id: thread_id(0),
        turn_id: format!("turn-{command}"),
        turn_generation: generation,
        payload_text: format!("send {command}"),
        attachments: Vec::new(),
        command_id: command.into(),
        actor: String::new(),
        device_id: String::new(),
        target_bytes: Vec::new(),
        result_ref_bytes: Vec::new(),
        revision: 0,
    })
    .unwrap();
    let intent_key = send_intent_key(agent, "", "", command);
    let (stored, agent) = (intent_key.clone(), agent.to_owned());
    bound::harness::write(daemon, move |tx| {
        payload["origin"] = serde_json::to_value(store::turn_fence(tx, &agent)).unwrap();
        tx.enqueue(
            stored,
            OUTBOX_KIND_SEND,
            ("agents", &agent),
            serde_json::to_vec(&payload).unwrap(),
        );
        Ok(())
    })
    .await
    .unwrap();
    intent_key
}

#[tokio::test]
async fn crash_during_stop_owner_resume_runs() {
    let rig = held_rig("oa-crash-stop", RuntimeClass::InProcess).await;
    rig.stop().await;
    rig.hold_session().await;
    let queued = rig.send("queued by the user").await;
    rig.drain().await;
    assert_eq!(
        rig.session_state().await,
        HandleState::RecoveryHold,
        "nothing releases a hold without the Owner"
    );
    assert_eq!(
        rig.outbox_state(&queued).await,
        "pending",
        "the session hold keeps the claim pending"
    );
    rig.resume().await;
    rig.resume().await;
    assert_eq!(
        rig.owner_requests(),
        1,
        "repeated resumes queue one request"
    );
    rig.drain_gated().await;
    assert_eq!(
        rig.session_state().await,
        HandleState::Hibernated,
        "the Owner's cold transition released it"
    );
    assert_eq!(
        rig.owner_requests(),
        0,
        "the request is consumed by the tx that released its hold"
    );
    assert_eq!(rig.cold_recovery_markers(), 1, "the Owner sees the discard");
    rig.drain_gated().await;
    rig.hibernator.join_resumes().await;
    rig.drain_gated().await;
    let delivered = rig.adapter.delivered_turns();
    assert_eq!(
        delivered.len(),
        1,
        "the user's Send is delivered exactly once: {delivered:?}"
    );
    assert_eq!(delivered[0].attempt.intent_key, queued);
    assert!(
        delivered[0].text.contains("queued by the user")
            && delivered[0].text.contains("Owner resumed you")
            && delivered[0].text.contains("native context was discarded"),
        "{:?}",
        delivered[0].text
    );
    assert_eq!(rig.outbox_state(&queued).await, "done");
    assert_eq!(rig.session_state().await, HandleState::Warm);
}

/// VL #3: a held in-process session is never declared exited for lacking a PID; the Owner's pass ends it through
/// the adapter's own terminate, and only then releases the hold cold.
#[tokio::test]
async fn owner_recovery_terminates_an_in_process_session_through_its_adapter() {
    let rig = held_rig("oa-in-process-owned", RuntimeClass::InProcess).await;
    rig.hold_session().await;
    assert_eq!(
        rig.adapter.live_sessions(&rig.key),
        1,
        "the adapter still owns it"
    );
    rig.resume().await;
    rig.drain_gated().await;
    assert_eq!(rig.session_state().await, HandleState::Hibernated);
    assert_eq!(
        rig.adapter.live_sessions(&rig.key),
        0,
        "released only after the adapter dropped the session"
    );
    assert!(
        rig.adapter
            .calls()
            .iter()
            .any(|call| matches!(call, akort_providers::pool::FakeCall::Terminate(_)))
    );
    assert_eq!(rig.cold_recovery_markers(), 1);
}

/// A same-process attempt is never released at boot; the Owner's pass proves it gone through this process's own
/// adapter terminate, settles it interrupted and releases the hold cold.
#[tokio::test]
async fn owner_recovery_settles_a_same_process_in_process_attempt() {
    let rig = held_rig("oa-same-process-attempt", RuntimeClass::InProcess).await;
    rig.hold_session().await;
    rig.open_attempt_on_session().await;
    rig.stamp_attempt_in_this_process().await;
    rig.drain_gated().await;
    assert_eq!(rig.session_state().await, HandleState::RecoveryHold);
    rig.resume().await;
    rig.drain_gated().await;
    assert_eq!(rig.session_state().await, HandleState::Hibernated);
    assert_eq!(
        rig.open_attempt(),
        None,
        "settled interrupted with the release"
    );
    assert_eq!(rig.adapter.live_sessions(&rig.key), 0);
    assert_eq!(rig.cold_recovery_markers(), 1);
}

/// An Owner request names a hold by id, so a held session without one is refused instead of silently skipped.
#[tokio::test]
async fn owner_resume_refuses_a_held_session_without_a_hold_id() {
    let rig = held_rig("oa-hold-without-id", RuntimeClass::InProcess).await;
    rig.hold_session().await;
    bound::harness::write(&rig.daemon, |tx| {
        let meta = tx.internal().agents.get_mut(&agent_id(0)).expect("meta");
        meta.session_holds.clear();
        Ok(())
    })
    .await
    .unwrap();
    let receipt = rig
        .daemon
        .submit(
            &owner(),
            v1::ResumeAgentRequest {
                meta: meta(entity(&agent_id(0)), 0),
                ..Default::default()
            },
        )
        .await
        .expect("resume");
    assert_rejected(&receipt, v1::IssueCode::OwnershipUncertain);
    assert_eq!(rig.session_state().await, HandleState::RecoveryHold);
    assert_eq!(rig.owner_requests(), 0);
}

/// Review r1 #2: a Stop's cancel row stored as TEXT never decodes; the Owner's proven exit resolves it by its durable
/// attempt identity alone, clearing the row and its Owner hold in the cold commit, and the agent runs again.
#[tokio::test]
async fn owner_recovery_resolves_an_unreadable_cancel_by_attempt_identity() {
    let rig = held_rig("oa-text-cancel", RuntimeClass::InProcess).await;
    rig.open_attempt_on_session().await;
    rig.stop().await;
    rig.hold_session().await;
    let cancel =
        akort_daemon_mission::mission::cancel_intent_key(&attempt_of(&agent_id(0)).intent_key);
    let text_key = cancel.clone();
    bound::harness::write(&rig.daemon, move |tx| {
        tx.sql
            .execute(
                "UPDATE outbox SET payload = CAST(payload AS TEXT) WHERE intent_key = ?1",
                [&text_key],
            )
            .expect("rewrite as TEXT");
        Ok(())
    })
    .await
    .unwrap();
    rig.drain().await;
    assert!(rig.daemon.uncertain_outbox_intents().contains_key(&cancel));
    let queued = rig.send("after the stop").await;
    rig.resume().await;
    rig.drain_gated().await;
    assert_eq!(rig.session_state().await, HandleState::Hibernated);
    assert_eq!(rig.outbox_state(&cancel).await, "done");
    assert!(rig.daemon.uncertain_outbox_intents().is_empty());
    assert_eq!(rig.open_attempt(), None);
    rig.drain_gated().await;
    rig.hibernator.join_resumes().await;
    rig.drain_gated().await;
    let delivered = rig.adapter.delivered_turns();
    assert_eq!(delivered.len(), 1, "{delivered:?}");
    assert_eq!(delivered[0].attempt.intent_key, queued);
    assert_eq!(rig.outbox_state(&queued).await, "done");
}

#[tokio::test]
async fn owner_resume_with_unproven_exit_stays_held() {
    let rig = held_rig("oa-unproven-exit", RuntimeClass::PerSessionSubprocess).await;
    rig.hold_session().await;
    rig.open_attempt_on_session().await;
    rig.resume().await;
    rig.drain().await;
    assert_eq!(
        rig.session_state().await,
        HandleState::RecoveryHold,
        "an Owner click is not proof of exit"
    );
    assert_eq!(
        rig.owner_requests(),
        1,
        "the request stays queued for the next drain"
    );
    assert!(rig.adapter.delivered_turns().is_empty());
}

#[tokio::test]
async fn drop_hold_restore_auto_resume() {
    let dir = TestDir::new("oa-drop-restore");
    let clock = common::clock();
    let daemon = common::open_plain(&dir, ids::ENV_LOCAL, clock.clone());
    let (base, endpoint) = serve_endpoint(true).await;
    let agent = agent_id(0);
    let ledger = Arc::new(TurnLedger::manual(daemon.clone()));
    let settled = Arc::new(Settled1::default());
    let observer = Arc::new(FanOut(vec![
        Arc::new(SettlementBridge::new(ledger.clone())) as Arc<dyn TurnObserver>,
        Arc::new(HealthBridge::new(ledger.clone())),
        settled.clone(),
    ]));
    let adapter = Arc::new(LocalOpenAiV1::new(local_config(&base)).with_observer(observer));
    let registry = RuntimeTable::empty().with(adapter.clone() as Arc<dyn RuntimeAdapter>);
    let hibernator = Arc::new(
        Hibernator::new(
            daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            clock.clone(),
            Arc::new(ProcfsHost),
        )
        .with_registry(&registry)
        .with_launch_specs(Arc::new(TestSpecs)),
    );
    let runner = PoolRunner::new(
        daemon.clone(),
        &registry,
        hibernator.clone(),
        ledger.clone(),
    );
    let supervisor = Supervisor::new(
        daemon.clone(),
        BTreeMap::from([(
            HARNESS.to_owned(),
            adapter.clone() as Arc<dyn RuntimeAdapter>,
        )]),
    );
    let seed_agent = agent.clone();
    daemon
        .host(move |tx| {
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", MISSION, 1)),
                pause_phase: Some(v1::PausePhase::Live as i32),
                owner_epoch: 1,
                ..Default::default()
            });
            tx.put(v1::Account {
                r#ref: Some(tx.make_ref("accounts", ACCOUNT, 1)),
                harness_key: HARNESS.into(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                health: Some(v1::AccountHealth::Healthy as i32),
                ..Default::default()
            });
            tx.internal()
                .accounts
                .entry(ACCOUNT.into())
                .or_default()
                .endpoint = Some(AccountEndpoint {
                url: base.clone(),
                secret: None,
            });
            register_source(
                tx,
                "local_v1",
                ACCOUNT,
                ACCOUNT,
                0,
                SourceBinding::Endpoint(&base),
            )
            .expect("source");
            seed_running(tx, 0);
            let meta = tx.internal().agents.get_mut(&seed_agent).expect("meta");
            meta.active_attempt = None;
            meta.turn_settled = true;
            let mut row = tx.get::<v1::Agent>(&seed_agent).cloned().expect("agent");
            row.state = Some(v1::AgentState::Waiting as i32);
            tx.put(row);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let key = SessionKey {
        agent_id: agent.clone(),
        harness_key: HARNESS.into(),
        provider_key: HARNESS.into(),
        account_key: ACCOUNT.into(),
    };
    let fence_agent = agent.clone();
    let turn = bound::harness::write(&daemon, move |tx| Ok(store::turn_fence(tx, &fence_agent)))
        .await
        .unwrap();
    hibernator.launch_fresh(&key, turn).await.expect("launch");

    let enqueue =
        |command: &'static str, generation: u64| enqueue_send(&daemon, &agent, command, generation);
    let outbox_state = |intent_key: String| {
        let daemon = daemon.clone();
        async move {
            bound::harness::write(&daemon, move |tx| {
                Ok(tx
                    .sql
                    .query_row(
                        "SELECT state FROM outbox WHERE intent_key = ?1",
                        [&intent_key],
                        |row| row.get::<_, String>(0),
                    )
                    .unwrap())
            })
            .await
            .unwrap()
        }
    };

    endpoint.up.store(false, Ordering::SeqCst);
    let first = enqueue("first", 2).await;
    daemon.drain_agent_outbox(&runner).await.expect("drain");
    tokio::time::timeout(std::time::Duration::from_secs(10), settled.0.notified())
        .await
        .expect("the dropped turn settles in the runtime");
    assert_eq!(endpoint.refused.load(Ordering::SeqCst), 1);
    let report = ledger.tick().await;
    assert!(
        report
            .terminals
            .iter()
            .any(|(_, settled)| *settled == Settled::OutageClosed),
        "{:?}",
        report.terminals
    );
    let hold = daemon.read(|s| s.internal.agents[&agent].hold.clone());
    assert!(matches!(
        hold.map(|h| h.reason),
        Some(HoldReason::Outage { .. })
    ));

    let second = enqueue("second", 3).await;
    daemon.drain_agent_outbox(&runner).await.expect("drain");
    assert_eq!(
        outbox_state(second.clone()).await,
        "pending",
        "the claim stays pending while held"
    );
    assert!(endpoint.accepted.lock().is_empty());
    let _ = first;

    endpoint.up.store(true, Ordering::SeqCst);
    clock.advance(chrono::Duration::seconds(30));
    let report = supervisor.round().await;
    assert_eq!(report.resumed, vec![agent.clone()], "{report:?}");
    assert_eq!(supervisor.round().await.resumed, Vec::<String>::new());
    assert!(daemon.read(|s| s.internal.agents[&agent].hold.is_none()));

    daemon.drain_agent_outbox(&runner).await.expect("drain");
    tokio::time::timeout(std::time::Duration::from_secs(10), settled.0.notified())
        .await
        .expect("the resumed turn settles");
    assert_eq!(outbox_state(second).await, "done");
    let accepted = endpoint.accepted.lock().clone();
    assert_eq!(
        accepted.len(),
        1,
        "exactly one resume Send is accepted: {accepted:?}"
    );
    assert!(
        accepted[0].to_string().contains("interrupted"),
        "the Send carries the resume wake: {}",
        accepted[0]
    );
}

/// `target`'s command meta as the authenticated delegated caller `actor` sends it.
fn agent_meta(
    actor: &akort_daemon_kernel::identity::Actor,
    target: v1::Target,
) -> Option<v1::CommandMeta> {
    let mut meta = meta(target, 0);
    if let Some(meta) = meta.as_mut() {
        meta.device_id = actor.device.clone();
    }
    meta
}

/// The lead as an authenticated delegated caller, holding a real bearer for its own pin.
async fn lead(daemon: &Arc<AkortDaemon>) -> akort_daemon_kernel::identity::Actor {
    let minted = akort_daemon_mcp::mcp::McpTokenAuthority::new()
        .expect("authority")
        .mint_agent_token(
            daemon,
            akort_daemon_mcp::mcp::MintTokenSpec {
                agent_id: LEAD.into(),
                role_key: "lead".into(),
                mission_id: MISSION.into(),
                owner_epoch: 1,
                pin_generation: 1,
            },
        )
        .await
        .expect("mint");
    akort_daemon_kernel::identity::Actor::agent(minted.token_id, LEAD, "lead", MISSION, 1, 1)
}

#[tokio::test]
async fn delegated_agent_cannot_release_a_hold() {
    let rig = Rig::new("oa-delegated-hold", 1, true).await;
    let agent = rig.agent(0);
    rig.close(&agent, network_signal()).await;
    let actor = lead(&rig.daemon).await;
    let receipt = rig
        .daemon
        .submit(
            &actor,
            v1::ResumeAgentRequest {
                meta: agent_meta(&actor, entity(&agent)),
                ..Default::default()
            },
        )
        .await
        .expect("the lead is authorized to resume its child");
    assert_eq!(common::phase(&receipt), v1::ReceiptPhase::Rejected);
    assert_eq!(
        common::issue(&receipt),
        Some(v1::IssueCode::PermissionDenied)
    );
    assert!(rig.meta(&agent).hold.is_some());
    assert_eq!(rig.wakes(&agent, "outage-resumed:"), 0);
    assert_accepted(&rig.owner_resume(&agent).await);
    assert!(rig.meta(&agent).hold.is_none(), "the Owner releases it");
}

#[tokio::test]
async fn delegated_agent_resume_queues_no_session_recovery() {
    let rig = held_rig("oa-delegated-session", RuntimeClass::InProcess).await;
    rig.stop().await;
    rig.hold_session().await;
    let actor = lead(&rig.daemon).await;
    let resumed = rig
        .daemon
        .submit(
            &actor,
            v1::ResumeAgentRequest {
                meta: agent_meta(&actor, entity(&agent_id(0))),
                ..Default::default()
            },
        )
        .await
        .expect("resume");
    assert_accepted(&resumed);
    assert_eq!(
        rig.owner_requests(),
        0,
        "a delegated resume asks for no recovery"
    );
    rig.drain_gated().await;
    assert_eq!(rig.session_state().await, HandleState::RecoveryHold);
    rig.resume().await;
    assert_eq!(rig.owner_requests(), 1, "the Owner's resume does");
}

/// W6b #1 / VL #1: a request names one hold instance. The same row held again with unchanged session and process
/// generations (the Warm ↔ RecoveryHold cycle that kept both) takes a new hold id, so the old request authorizes nothing.
#[tokio::test]
async fn a_later_hold_with_the_same_generations_never_reuses_an_old_request() {
    let rig = held_rig("oa-one-request-per-hold", RuntimeClass::InProcess).await;
    rig.hold_session().await;
    let first = rig.session_hold_id().await.expect("the hold took an id");
    rig.resume().await;
    assert_eq!(
        rig.requested_sessions().await,
        vec![(rig.key.clone(), first)]
    );
    let before = {
        let key = rig.key.clone();
        bound::harness::write(&rig.daemon, move |tx| {
            Ok(store::load(tx.sql, &key)?.expect("row"))
        })
        .await
        .unwrap()
    };
    // Back to warm keeping both generations, then held again before any pass ran.
    bound::harness::write(&rig.daemon, |tx| {
        tx.sql
            .execute(
                "UPDATE session_handles SET state = 'warm' WHERE agent_id = ?1",
                [agent_id(0)],
            )
            .unwrap();
        Ok(())
    })
    .await
    .unwrap();
    rig.hold_session().await;
    let second = rig
        .session_hold_id()
        .await
        .expect("the new hold took an id");
    let after = {
        let key = rig.key.clone();
        bound::harness::write(&rig.daemon, move |tx| {
            Ok(store::load(tx.sql, &key)?.expect("row"))
        })
        .await
        .unwrap()
    };
    assert_eq!(
        (after.session_gen, after.process_gen),
        (before.session_gen, before.process_gen),
        "the generations alone cannot tell the holds apart"
    );
    assert_ne!(first, second);
    assert!(rig.requested_sessions().await.is_empty());
    rig.drain_gated().await;
    assert_eq!(
        rig.session_state().await,
        HandleState::RecoveryHold,
        "the old approval does not cover the new hold"
    );
    assert_eq!(rig.cold_recovery_markers(), 0);
    assert_eq!(rig.owner_requests(), 0, "the orphaned request is dropped");
    rig.resume().await;
    rig.drain_gated().await;
    assert_eq!(
        rig.session_state().await,
        HandleState::Hibernated,
        "a request for the new instance releases it"
    );
}

/// W6b #1: the release consumes its request in the same tx, so a hold after a completed recovery needs a new one.
#[tokio::test]
async fn a_completed_request_never_releases_the_next_hold() {
    let rig = held_rig("oa-request-consumed", RuntimeClass::InProcess).await;
    rig.hold_session().await;
    rig.resume().await;
    rig.drain_gated().await;
    assert_eq!(rig.session_state().await, HandleState::Hibernated);
    assert_eq!(rig.owner_requests(), 0, "consumed with the release");
    rig.drain_gated().await;
    rig.hibernator.join_resumes().await;
    rig.drain_gated().await;
    assert_eq!(
        rig.session_state().await,
        HandleState::Warm,
        "relaunched fresh"
    );
    rig.hold_session().await;
    rig.drain_gated().await;
    assert_eq!(
        rig.session_state().await,
        HandleState::RecoveryHold,
        "no Owner request covers the new hold"
    );
}

#[tokio::test]
async fn owner_resume_wakes_a_parked_worker() {
    let rig = held_rig("oa-parked-worker", RuntimeClass::InProcess).await;
    rig.stop().await;
    rig.hold_session().await;
    let (stop, worker) = rig
        .daemon
        .spawn_stoppable_gated_outbox_worker(
            rig.runner.clone(),
            rig.hibernator.clone(),
            OutboxRetry::default(),
        )
        .expect("worker");
    let parked = std::time::Duration::from_secs(10);
    tokio::time::timeout(parked, rig.daemon.outbox_worker_parked())
        .await
        .expect("the worker parks");
    rig.resume().await;
    tokio::time::timeout(parked, rig.daemon.outbox_worker_parked())
        .await
        .expect("the Owner's resume drains the parked worker");
    assert_ne!(rig.session_state().await, HandleState::RecoveryHold);
    let sends = bound::harness::write(&rig.daemon, |tx| {
        Ok(tx
            .sql
            .query_row(
                "SELECT COUNT(*) FROM outbox WHERE kind = ?1 AND intent_key NOT LIKE 'wake:%'",
                [OUTBOX_KIND_SEND],
                |row| row.get::<_, i64>(0),
            )
            .unwrap())
    })
    .await
    .unwrap();
    assert_eq!(
        sends, 0,
        "the resume notifies the worker; only the recovery's own notice may mint a wake Send"
    );
    let _ = stop.send(true);
    worker.await.expect("worker joins");
}

/// The origin envelope a pending Send carries.
async fn send_origin(daemon: &Arc<AkortDaemon>, intent_key: &str) -> (u64, u64, u64) {
    let key = intent_key.to_owned();
    bound::harness::write(daemon, move |tx| {
        let payload: Vec<u8> = tx
            .sql
            .query_row(
                "SELECT payload FROM outbox WHERE intent_key = ?1",
                [&key],
                |row| row.get(0),
            )
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        Ok((
            value["origin"]["turn_gen"].as_u64().unwrap(),
            value["origin"]["pin_gen"].as_u64().unwrap(),
            value["turn_generation"].as_u64().unwrap(),
        ))
    })
    .await
    .unwrap()
}

/// W6b #2: a Send queued while Stopped is carried across the Owner's resume with its origin and the turn it starts
/// stamped together, so its terminal settles the live turn instead of being discarded as superseded.
#[tokio::test]
async fn owner_resume_continues_a_queued_send_through_terminal_settlement() {
    let rig = held_rig("oa-resume-settles", RuntimeClass::InProcess).await;
    rig.stop().await;
    let queued = rig.send("queued while stopped").await;
    rig.resume().await;
    let live = rig.agent_meta().turn_generation;
    let (origin_turn, _, starts) = send_origin(&rig.daemon, &queued).await;
    assert_eq!((origin_turn, starts), (live, live + 1));
    rig.drain_gated().await;
    rig.hibernator.join_resumes().await;
    rig.drain_gated().await;
    let delivered = rig.adapter.delivered_turns();
    assert_eq!(delivered.len(), 1, "{delivered:?}");
    assert_eq!(delivered[0].attempt.intent_key, queued);
    let meta = rig.agent_meta();
    assert_eq!(
        delivered[0].attempt.turn_generation, meta.turn_generation,
        "the runtime attempt runs the turn the Send started"
    );
    assert_eq!(
        rig.settle(&delivered[0].attempt).await,
        Some(Settled::Settled),
        "the terminal settles, never dropped as superseded"
    );
    assert!(rig.agent_meta().turn_settled);
    assert_eq!(rig.outbox_state(&queued).await, "done");
}

/// W6b #4: an unpinned resume leaves the turn closed, so the first eligible route install is admitted; that install
/// continues the waiting Send onto the new pin, which then delivers once and settles.
#[tokio::test]
async fn resumed_agent_without_a_route_delivers_its_send_once_a_route_installs() {
    let rig = held_rig("oa-no-route", RuntimeClass::InProcess).await;
    rig.stop().await;
    rig.set_health(v1::AccountHealth::Unhealthy).await;
    let queued = rig.send("queued before the route").await;
    rig.resume().await;
    assert_eq!(
        rig.pins(),
        1,
        "only the lead keeps a pin: the re-pin was not admitted"
    );
    rig.drain_gated().await;
    assert_eq!(
        rig.outbox_state(&queued).await,
        "pending",
        "dispatch waits for a route instead of failing the Send"
    );
    rig.set_health(v1::AccountHealth::Healthy).await;
    let route = rig.daemon.read(|s| {
        s.rows::<v1::RouteEvent>()
            .values()
            .find(|event| event.agent_id == agent_id(0))
            .and_then(|event| event.to_route.clone())
            .expect("last route")
    });
    let installed = rig
        .daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent_id(0)), 0),
                agent_id: agent_id(0),
                target_route: Some(route),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
                expected_generation: 0,
                target_account_key: Some(ACCOUNT.into()),
            },
        )
        .await
        .expect("set route");
    assert_accepted(&installed);
    let pin = rig.daemon.read(|s| s.tables.pins[&agent_id(0)].generation);
    let (_, origin_pin, _) = send_origin(&rig.daemon, &queued).await;
    assert_eq!(
        origin_pin, pin,
        "the first install carries the Send onto its pin"
    );
    rig.drain_gated().await;
    rig.hibernator.join_resumes().await;
    rig.drain_gated().await;
    let delivered = rig.adapter.delivered_turns();
    assert_eq!(delivered.len(), 1, "{delivered:?}");
    assert_eq!(delivered[0].attempt.intent_key, queued);
    assert_eq!(
        rig.settle(&delivered[0].attempt).await,
        Some(Settled::Settled)
    );
    assert_eq!(rig.outbox_state(&queued).await, "done");
}

/// The first-install continuation is not a general re-stamp: re-pinning a pinned agent leaves a queued Send on the
/// pin it was minted for, so the ordinary stale fence still closes it.
#[tokio::test]
async fn an_ordinary_repin_keeps_the_stale_fence() {
    let rig = held_rig("oa-ordinary-repin", RuntimeClass::InProcess).await;
    let queued = rig.send("minted on the first pin").await;
    let (_, minted_on, _) = send_origin(&rig.daemon, &queued).await;
    bound::harness::write(&rig.daemon, |tx| {
        tx.put(v1::Account {
            r#ref: Some(tx.make_ref("accounts", "acct-oa-2", 1)),
            harness_key: HARNESS.into(),
            status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
            health: Some(v1::AccountHealth::Healthy as i32),
            ..Default::default()
        });
        tx.internal()
            .accounts
            .entry("acct-oa-2".into())
            .or_default()
            .pool_key = POOL.into();
        tx.internal()
            .accounts
            .entry("acct-oa-2".into())
            .or_default()
            .endpoint = Some(AccountEndpoint {
            url: "http://127.0.0.1:9".into(),
            secret: None,
        });
        register_source(
            tx,
            "local_v1",
            "acct-oa-2",
            "acct-oa-2",
            1,
            SourceBinding::Endpoint("http://127.0.0.1:9"),
        )
        .expect("source");
        Ok(())
    })
    .await
    .unwrap();
    let pin = rig.daemon.read(|s| s.tables.pins[&agent_id(0)].clone());
    let moved = rig
        .daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent_id(0)), 0),
                agent_id: agent_id(0),
                target_route: pin.route.clone(),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
                expected_generation: pin.generation,
                target_account_key: Some("acct-oa-2".into()),
            },
        )
        .await
        .expect("set route");
    assert_accepted(&moved);
    let repinned = rig.daemon.read(|s| s.tables.pins[&agent_id(0)].generation);
    assert_ne!(repinned, pin.generation);
    let (_, origin_pin, _) = send_origin(&rig.daemon, &queued).await;
    assert_eq!(origin_pin, minted_on, "never carried onto the new pin");
    for _ in 0..3 {
        rig.drain_gated().await;
        rig.hibernator.join_resumes().await;
    }
    assert_eq!(rig.outbox_state(&queued).await, "done", "closed as stale");
    assert!(
        rig.adapter
            .delivered_turns()
            .iter()
            .all(|turn| turn.attempt.intent_key != queued)
    );
}

#[tokio::test]
async fn pinned_switch_and_fresh_repin_still_enforce_gate_blocked_with_queued_send() {
    let rig = held_rig("oa-pinned-and-fresh-gate", RuntimeClass::InProcess).await;
    let pin = rig.daemon.read(|s| s.tables.pins[&agent_id(0)].clone());
    let queued_pinned = rig.send("queued while pinned").await;
    let mut next_model = pin.route.clone().expect("route");
    next_model.model_key = "test-model-v2".into();
    let blocked_pinned = rig
        .daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent_id(0)), 0),
                agent_id: agent_id(0),
                target_route: Some(next_model),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
                expected_generation: pin.generation,
                target_account_key: Some(ACCOUNT.into()),
            },
        )
        .await
        .expect("pinned set route");
    assert_rejected(&blocked_pinned, v1::IssueCode::GateBlocked);
    assert_eq!(
        rig.daemon.read(|s| s.tables.pins[&agent_id(0)].generation),
        pin.generation
    );
    assert_eq!(rig.outbox_state(&queued_pinned).await, "pending");

    rig.stop().await;
    rig.set_health(v1::AccountHealth::Unhealthy).await;
    let queued_unpinned = rig.send("queued before fresh repin").await;
    rig.resume().await;
    assert_eq!(rig.pins(), 1);
    assert!(rig.agent_meta().awaiting_repin);
    rig.set_health(v1::AccountHealth::Healthy).await;
    let blocked_fresh = rig
        .daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent_id(0)), 0),
                agent_id: agent_id(0),
                target_route: pin.route.clone(),
                context_policy: Some(v1::ContextPolicy::Fresh as i32),
                apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
                expected_generation: 0,
                target_account_key: Some(ACCOUNT.into()),
            },
        )
        .await
        .expect("fresh repin");
    assert_rejected(&blocked_fresh, v1::IssueCode::GateBlocked);
    assert_eq!(rig.pins(), 1);
    assert_eq!(rig.outbox_state(&queued_unpinned).await, "pending");
}

#[tokio::test]
async fn awaiting_repin_route_change_writes_handoff_packet_and_gates_model_switch() {
    let rig = held_rig("oa-repin-other-account", RuntimeClass::InProcess).await;
    let prior_route = rig.daemon.read(|s| {
        s.tables.pins[&agent_id(0)]
            .route
            .clone()
            .expect("initial route")
    });
    rig.stop().await;
    rig.set_health(v1::AccountHealth::Unhealthy).await;
    let queued = rig.send("queued before switching accounts").await;
    rig.resume().await;
    assert_eq!(rig.pins(), 1);
    assert!(rig.agent_meta().awaiting_repin);

    rig.set_health(v1::AccountHealth::Healthy).await;
    let mut different_model = prior_route.clone();
    different_model.model_key = "test-model-v2".into();
    let blocked_model = rig
        .daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent_id(0)), 0),
                agent_id: agent_id(0),
                target_route: Some(different_model),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
                expected_generation: 0,
                target_account_key: Some(ACCOUNT.into()),
            },
        )
        .await
        .expect("same-key model change");
    assert_rejected(&blocked_model, v1::IssueCode::GateBlocked);
    assert_eq!(rig.pins(), 1);
    assert!(rig.agent_meta().awaiting_repin);
    assert_eq!(rig.outbox_state(&queued).await, "pending");

    bound::harness::write(&rig.daemon, |tx| {
        tx.put(v1::Account {
            r#ref: Some(tx.make_ref("accounts", "acct-oa-2", 1)),
            harness_key: HARNESS.into(),
            status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
            health: Some(v1::AccountHealth::Healthy as i32),
            ..Default::default()
        });
        tx.internal()
            .accounts
            .entry("acct-oa-2".into())
            .or_default()
            .pool_key = POOL.into();
        tx.internal()
            .accounts
            .entry("acct-oa-2".into())
            .or_default()
            .endpoint = Some(AccountEndpoint {
            url: "http://127.0.0.1:9".into(),
            secret: None,
        });
        register_source(
            tx,
            "local_v1",
            "acct-oa-2",
            "acct-oa-2",
            1,
            SourceBinding::Endpoint("http://127.0.0.1:9"),
        )
        .expect("source");
        Ok(())
    })
    .await
    .unwrap();

    let switched = rig
        .daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent_id(0)), 0),
                agent_id: agent_id(0),
                target_route: Some(prior_route),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
                expected_generation: 0,
                target_account_key: Some("acct-oa-2".into()),
            },
        )
        .await
        .expect("switch to healthy account");
    assert_accepted(&switched);
    assert!(!rig.agent_meta().awaiting_repin);
    let pin = rig.daemon.read(|s| s.tables.pins[&agent_id(0)].generation);
    let expected_packet = format!(
        "hibernation:{}:{HARNESS}:{HARNESS}:acct-oa-2:pin{pin}",
        agent_id(0)
    );
    let packet_exists: bool = bound::harness::write(&rig.daemon, move |tx| {
        Ok(tx
            .sql
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM handoff_packets WHERE packet_id = ?1)",
                [&expected_packet],
                |row| row.get(0),
            )
            .unwrap())
    })
    .await
    .unwrap();
    assert!(
        packet_exists,
        "switching an awaiting_repin agent to another account must write a handoff_packets row"
    );
}

/// W6b #3: the final reservation that finds a durable hold requeues the exact claim in its own tx, so the proof of
/// non-execution survives a restart; a runner with no memory of the attempt never closes it as unknown.
#[tokio::test]
async fn a_late_hold_at_reservation_requeues_the_claim_durably() {
    use akort_daemon_kernel::session::DispatchBlock;
    use akort_daemon_mission::harness::session_store::{
        DispatchCheck, OutboxClaim, check_dispatch, launch_of, reserve_delivery,
    };
    let rig = held_rig("oa-late-hold", RuntimeClass::InProcess).await;
    let queued = rig.send("claimed before the hold").await;
    let (key, intent) = (rig.key.clone(), queued.clone());
    let refused = bound::harness::write(&rig.daemon, move |tx| {
        let agent = agent_id(0);
        tx.sql
            .execute(
                "UPDATE outbox SET state = 'claimed', claim_generation = 1 WHERE intent_key = ?1",
                [&intent],
            )
            .unwrap();
        let DispatchCheck::Authorized(auth) = check_dispatch(tx, &agent) else {
            panic!("a warm session is dispatchable");
        };
        let handle = store::load(tx.sql, &key)?.expect("session");
        // The hold lands after the claim, as a concurrent outage close would.
        tx.internal().agents.get_mut(&agent).expect("meta").hold = Some(AgentHold {
            reason: HoldReason::Outage {
                account: ACCOUNT.into(),
                class: v1::ErrorClass::TransientNetwork as i32,
                retry_after_until_ms: None,
                resets_at: None,
            },
            since_ms: 1,
        });
        let attempt = ActiveAttempt {
            intent_key: intent.clone(),
            turn_id: "turn-late".into(),
            turn_generation: auth.turn_gen,
            kind: AttemptKind::Send,
            key: akort_daemon_kernel::state::AttemptKey {
                harness_key: key.harness_key.clone(),
                provider_key: key.provider_key.clone(),
                account_key: key.account_key.clone(),
            },
            session_gen: handle.session_gen,
            session_bind_token: handle.session_bind_token.clone().unwrap_or_default(),
            pin_generation: auth.pin_gen,
            phase: AttemptPhase::Reserved,
        };
        let claim = OutboxClaim {
            intent_key: intent.clone(),
            claim_generation: 1,
        };
        let launch = launch_of(&handle, None);
        reserve_delivery(
            tx,
            &auth,
            &key,
            handle.session_gen,
            &launch,
            &claim,
            attempt,
            None,
        )
    })
    .await
    .expect("the refusal commits");
    assert_eq!(refused, Err(DispatchBlock::RecoveryHold));
    assert_eq!(
        rig.outbox_state(&queued).await,
        "pending",
        "requeued in the rejecting tx"
    );
    assert_eq!(rig.agent_meta().active_attempt, None, "nothing reserved");
    // A restarted runner has no in-memory record of the attempt.
    let registry = RuntimeTable::empty().with(rig.adapter.clone() as Arc<dyn RuntimeAdapter>);
    let fresh = PoolRunner::new(
        rig.daemon.clone(),
        &registry,
        rig.hibernator.clone(),
        Arc::new(TurnLedger::manual(rig.daemon.clone())),
    );
    rig.daemon.drain_agent_outbox(&fresh).await.expect("drain");
    assert_eq!(rig.outbox_state(&queued).await, "pending");
    assert!(rig.daemon.uncertain_outbox_intents().is_empty());
}

/// Round-1 P1-2: a daemon that dies after the Owner's teardown and before the release tx reboots with the request
/// intact; boot never takes the generic release for it, and the Owner's pass commits it cold exactly once.
#[tokio::test]
async fn a_crash_after_owner_teardown_completes_the_cold_commit_once_after_reboot() {
    use akort_daemon_harness::hibernation::Reconciled;
    let rig = held_rig("oa-crash-after-teardown", RuntimeClass::InProcess).await;
    rig.hold_session().await;
    rig.resume().await;
    assert_eq!(rig.owner_requests(), 1);
    let key = rig.key.clone();
    let launch = bound::harness::write(&rig.daemon, move |tx| {
        let handle = store::load(tx.sql, &key)?.expect("held session");
        Ok(store::launch_of(&handle, None))
    })
    .await
    .unwrap();
    // The pass's teardown ran; the daemon died before its release tx.
    rig.adapter.terminate(&launch).await.unwrap();
    assert_eq!(rig.adapter.live_sessions(&rig.key), 0);
    let booted = rig.hibernator.reconcile_on_boot().await.unwrap();
    assert_eq!(booted, vec![(rig.key.clone(), Reconciled::RecoveryHold)]);
    assert_eq!(
        rig.owner_requests(),
        1,
        "boot never consumes the Owner's request"
    );
    assert_eq!(rig.cold_recovery_markers(), 0);
    rig.drain_gated().await;
    assert_eq!(rig.session_state().await, HandleState::Hibernated);
    assert_eq!(rig.owner_requests(), 0, "consumed by its cold commit");
    assert_eq!(rig.cold_recovery_markers(), 1, "the discard is reported");
    let key = rig.key.clone();
    let native = bound::harness::write(&rig.daemon, move |tx| {
        Ok(store::load(tx.sql, &key)?.expect("row").checkpoint().native)
    })
    .await
    .unwrap();
    assert_eq!(
        native, None,
        "no native checkpoint survives an Owner recovery"
    );
    rig.hibernator.reconcile_on_boot().await.unwrap();
    rig.drain_gated().await;
    assert_eq!(rig.cold_recovery_markers(), 1, "exactly once");
}

/// Round-1 P1-6: Stop and Pause drop the Owner's pending request, so a later ordinary resume never revives it.
#[tokio::test]
async fn stop_or_pause_drops_the_owner_request_and_no_later_resume_revives_it() {
    let rig = held_rig("oa-stop-drops-request", RuntimeClass::InProcess).await;
    rig.hold_session().await;
    rig.resume().await;
    assert_eq!(rig.owner_requests(), 1);
    rig.stop().await;
    assert_eq!(rig.owner_requests(), 0, "Stop supersedes the request");
    let actor = lead(&rig.daemon).await;
    let resumed = rig
        .daemon
        .submit(
            &actor,
            v1::ResumeAgentRequest {
                meta: agent_meta(&actor, entity(&agent_id(0))),
                ..Default::default()
            },
        )
        .await
        .expect("resume");
    assert_accepted(&resumed);
    rig.drain_gated().await;
    assert_eq!(rig.session_state().await, HandleState::RecoveryHold);
    assert_eq!(rig.cold_recovery_markers(), 0);
    assert_eq!(
        rig.adapter.live_sessions(&rig.key),
        1,
        "nothing was torn down"
    );

    rig.resume().await;
    assert_eq!(rig.owner_requests(), 1);
    let mission_rev = |daemon: &Arc<AkortDaemon>| {
        daemon.read(|s| {
            s.get::<v1::Mission>(MISSION)
                .and_then(|m| m.r#ref.as_ref().map(|r| r.revision))
                .unwrap_or_default()
        })
    };
    let paused = rig
        .daemon
        .submit(
            &owner(),
            v1::PauseTreeRequest {
                meta: meta(HeldRig::target(), mission_rev(&rig.daemon)),
            },
        )
        .await
        .expect("pause");
    assert_accepted(&paused);
    assert_eq!(rig.owner_requests(), 0, "Pause supersedes the request");
    let unpaused = rig
        .daemon
        .submit(
            &owner(),
            v1::ResumeTreeRequest {
                meta: meta(HeldRig::target(), mission_rev(&rig.daemon)),
            },
        )
        .await
        .expect("unpause");
    assert_accepted(&unpaused);
    rig.drain_gated().await;
    assert_eq!(rig.session_state().await, HandleState::RecoveryHold);
    assert_eq!(rig.adapter.live_sessions(&rig.key), 1);
}

/// Round-1 P1-5: a Stopped, re-pinned agent the Owner resumes out of a held session continues with no queued Send:
/// the cold report's wake is delivered and its turn settles.
#[tokio::test]
async fn owner_resume_of_a_stopped_pinned_agent_continues_through_settlement() {
    let rig = held_rig("oa-pinned-continues", RuntimeClass::InProcess).await;
    rig.stop().await;
    rig.hold_session().await;
    rig.resume().await;
    assert_eq!(
        rig.pins(),
        2,
        "the resume re-pinned the agent beside its lead"
    );
    rig.drain_gated().await;
    rig.hibernator.join_resumes().await;
    rig.drain_gated().await;
    assert_eq!(rig.cold_recovery_markers(), 1);
    let delivered = rig.adapter.delivered_turns();
    assert_eq!(delivered.len(), 1, "the continuation starts: {delivered:?}");
    assert!(
        delivered[0].text.contains("native context was discarded"),
        "{:?}",
        delivered[0].text
    );
    let turn = delivered[0].attempt.clone();
    assert_eq!(rig.settle(&turn).await, Some(Settled::Settled));
    let meta = rig.agent_meta();
    assert!(meta.turn_settled && meta.active_attempt.is_none());
}

/// Round-1 P1-5: Stop then the Owner's resume of a SettleFailed hold ends at a settled turn boundary.
#[tokio::test]
async fn stop_then_owner_resume_of_a_settle_failed_hold_settles_the_turn() {
    let rig = Rig::new("oa-stop-settle-failed", 1, true).await;
    let agent = rig.agent(0);
    let usage = sample(&agent, "intent-1");
    let id = agent.clone();
    rig.daemon
        .host(move |tx| {
            let meta = tx.internal().agents.get_mut(&id).expect("meta");
            let attempt = meta.active_attempt.clone().expect("open attempt");
            meta.hold = Some(AgentHold {
                reason: HoldReason::SettleFailed {
                    attempt,
                    usage: vec![usage],
                    truncated_bytes: 1,
                    truncated_rows: 1,
                },
                since_ms: 1,
            });
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let stopped = rig
        .daemon
        .submit(
            &owner(),
            v1::StopAgentRequest {
                meta: meta(entity(&agent), 0),
                turn_id: String::new(),
            },
        )
        .await
        .expect("stop");
    assert_accepted(&stopped);
    assert_accepted(&rig.owner_resume(&agent).await);
    assert!(
        rig.daemon.read(|s| s.tables.pins.contains_key(&agent)),
        "re-pinned"
    );
    let meta = rig.meta(&agent);
    assert!(meta.hold.is_none() && meta.active_attempt.is_none());
    assert!(
        meta.turn_settled,
        "the resumed turn is an actionable boundary"
    );
    assert_eq!(rig.state(&agent), Some(v1::AgentState::Waiting as i32));
}

/// Round-1 P1-4: a Send claimed and refused before its reservation (an early gate, then a crash before any later
/// requeue) is proven unexecuted from disk: a fresh runner requeues it instead of closing it as unknown.
#[tokio::test]
async fn a_claim_refused_before_its_reservation_survives_a_restart_as_not_executed() {
    use akort_daemon_mission::harness::session_store::{
        DispatchCheck, OutboxClaim, check_dispatch, launch_of, reserve_delivery,
    };
    let rig = held_rig("oa-early-refusal", RuntimeClass::InProcess).await;
    let refused = rig.send("refused before reservation").await;
    let reserved = enqueue_send(&rig.daemon, &agent_id(0), "reserved", 1).await;
    let (key, early, late) = (rig.key.clone(), refused.clone(), reserved.clone());
    bound::harness::write(&rig.daemon, move |tx| {
        for intent in [&early, &late] {
            mint_claim(tx, intent, true);
        }
        let DispatchCheck::Authorized(auth) = check_dispatch(tx, &agent_id(0)) else {
            panic!("a warm session is dispatchable");
        };
        let handle = store::load(tx.sql, &key)?.expect("session");
        let attempt = ActiveAttempt {
            intent_key: late.clone(),
            turn_id: "turn-reserved".into(),
            turn_generation: auth.turn_gen,
            kind: AttemptKind::Send,
            key: akort_daemon_kernel::state::AttemptKey {
                harness_key: key.harness_key.clone(),
                provider_key: key.provider_key.clone(),
                account_key: key.account_key.clone(),
            },
            session_gen: handle.session_gen,
            session_bind_token: handle.session_bind_token.clone().unwrap_or_default(),
            pin_generation: auth.pin_gen,
            phase: AttemptPhase::Reserved,
        };
        let claim = OutboxClaim {
            intent_key: late.clone(),
            claim_generation: 1,
        };
        let launch = launch_of(&handle, None);
        reserve_delivery(
            tx,
            &auth,
            &key,
            handle.session_gen,
            &launch,
            &claim,
            attempt,
            None,
        )?
        .expect("reserved");
        tx.internal()
            .agents
            .get_mut(&agent_id(0))
            .expect("meta")
            .active_attempt = None;
        // The early refusal's cause: the session went to recovery_hold after the claim.
        let handle = store::load(tx.sql, &key)?.expect("session");
        store::hold_for_recovery(tx, &key, handle.fence())?;
        Ok(())
    })
    .await
    .unwrap();
    let registry = RuntimeTable::empty().with(rig.adapter.clone() as Arc<dyn RuntimeAdapter>);
    let fresh = PoolRunner::new(
        rig.daemon.clone(),
        &registry,
        rig.hibernator.clone(),
        Arc::new(TurnLedger::manual(rig.daemon.clone())),
    );
    rig.daemon.drain_agent_outbox(&fresh).await.expect("drain");
    assert_eq!(
        rig.outbox_state(&refused).await,
        "pending",
        "never reserved, so provably never ran"
    );
    assert_eq!(
        rig.outbox_state(&reserved).await,
        "claimed",
        "a reserved delivery with no record is held for the Owner, never blindly retried"
    );
    assert!(
        rig.daemon
            .uncertain_outbox_intents()
            .contains_key(&reserved)
    );
    rig.resume().await;
    assert_eq!(
        rig.outbox_state(&reserved).await,
        "done",
        "the Owner closed it"
    );
    rig.drain_gated().await;
    rig.hibernator.join_resumes().await;
    rig.drain_gated().await;
    let delivered = rig.adapter.delivered_turns();
    assert_eq!(delivered.len(), 1, "{delivered:?}");
    assert_eq!(delivered[0].attempt.intent_key, refused);
}

/// Claims `intent_key` at generation 1 as the drain would; `marked` adds the pre-reservation marker a current claim
/// carries; without it nothing proves the claim never ran.
fn mint_claim(tx: &mut akort_daemon_kernel::storage::Tx, intent_key: &str, marked: bool) {
    let payload = match marked {
        true => "CAST(json_set(CAST(payload AS TEXT), '$.pre_reservation_claim', 1) AS BLOB)",
        false => "payload",
    };
    tx.sql
        .execute(
            &format!(
                "UPDATE outbox SET state = 'claimed', claim_generation = 1, payload = {payload} WHERE intent_key = ?1"
            ),
            [intent_key],
        )
        .expect("claim");
}

/// A fresh runner with no record of any intent reconciles `intent_key` from disk alone.
async fn reconcile_unrecorded(
    rig: &HeldRig,
    intent_key: &str,
) -> akort_daemon_mission::mission::ReconcileOutcome {
    use akort_daemon_mission::mission::AgentRunner;
    let registry = RuntimeTable::empty().with(rig.adapter.clone() as Arc<dyn RuntimeAdapter>);
    let fresh = PoolRunner::new(
        rig.daemon.clone(),
        &registry,
        rig.hibernator.clone(),
        Arc::new(TurnLedger::manual(rig.daemon.clone())),
    );
    fresh.reconcile(intent_key).await.expect("reconciliation")
}

/// Round-2 P1-2: a durable `Reserved` attempt may have reached the provider, so its Send is never replay-authorized,
/// whether or not its claim carries the pre-reservation marker.
#[tokio::test]
async fn a_send_with_a_durable_reserved_attempt_is_never_retried() {
    use akort_daemon_mission::mission::ReconcileOutcome;
    use akort_providers::pool::TurnRequest;

    for marked in [false, true] {
        let rig = held_rig(
            &format!("oa-reserved-send-{marked}"),
            RuntimeClass::InProcess,
        )
        .await;
        let queued = rig.send("accepted before the daemon rebooted").await;
        rig.open_attempt_on_session().await;
        let (key, intent_key) = (rig.key.clone(), queued.clone());
        let (launch, turn) = bound::harness::write(&rig.daemon, move |tx| {
            let handle = store::load(tx.sql, &key)?.expect("warm session");
            let launch = store::launch_of(&handle, None);
            mint_claim(tx, &intent_key, marked);
            let active = tx
                .internal()
                .agents
                .get_mut(&key.agent_id)
                .expect("agent")
                .active_attempt
                .as_mut()
                .expect("attempt");
            active.intent_key = intent_key;
            active.session_bind_token = launch.session_bind_token.clone();
            active.phase = AttemptPhase::Reserved;
            let attempt = TurnAttempt {
                intent_key: active.intent_key.clone(),
                turn_id: active.turn_id.clone(),
                turn_generation: active.turn_generation,
            };
            Ok((launch, attempt))
        })
        .await
        .unwrap();
        rig.adapter
            .deliver_turn(
                &launch,
                &TurnRequest {
                    attempt: turn,
                    thread_id: thread_id(0),
                    text: "accepted before the daemon rebooted".into(),
                    replay: None,
                },
            )
            .await
            .expect("provider accepted the claim");
        let outcome = reconcile_unrecorded(&rig, &queued).await;
        assert!(
            !matches!(outcome, ReconcileOutcome::NotExecuted),
            "marked={marked}: a reserved attempt may have run: {outcome:?}"
        );
        assert_eq!(rig.adapter.delivered_turns().len(), 1);
    }
}

/// Round-2 P1-2: the drain mints every Send claim with the pre-reservation marker of that exact claim generation.
#[tokio::test]
async fn a_drained_send_claim_carries_its_pre_reservation_marker() {
    let rig = held_rig("oa-claim-marker", RuntimeClass::InProcess).await;
    let queued = rig.send("delivered once").await;
    rig.drain_gated().await;
    assert_eq!(rig.adapter.delivered_turns().len(), 1);
    let (payload, generation): (Vec<u8>, i64) = bound::harness::write(&rig.daemon, move |tx| {
        Ok(tx
            .sql
            .query_row(
                "SELECT payload, claim_generation FROM outbox WHERE intent_key = ?1",
                [&queued],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap())
    })
    .await
    .unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&payload).expect("json payload");
    assert_eq!(
        payload["pre_reservation_claim"],
        serde_json::json!(generation)
    );
}

/// Round-2 P1-2: only a claim minted with the pre-reservation marker and never reserved is proven unexecuted and
/// retried; a claim without the marker stays uncertain.
#[tokio::test]
async fn only_a_marked_unreserved_claim_is_not_executed() {
    use akort_daemon_mission::mission::ReconcileOutcome;

    for marked in [true, false] {
        let rig = held_rig(
            &format!("oa-marked-claim-{marked}"),
            RuntimeClass::InProcess,
        )
        .await;
        let queued = rig.send("claimed and never reserved").await;
        let intent_key = queued.clone();
        bound::harness::write(&rig.daemon, move |tx| {
            mint_claim(tx, &intent_key, marked);
            Ok(())
        })
        .await
        .unwrap();
        let outcome = reconcile_unrecorded(&rig, &queued).await;
        match marked {
            true => {
                assert!(
                    matches!(outcome, ReconcileOutcome::NotExecuted),
                    "{outcome:?}"
                );
                rig.drain_gated().await;
                rig.hibernator.join_resumes().await;
                rig.drain_gated().await;
                let delivered = rig.adapter.delivered_turns();
                assert_eq!(delivered.len(), 1, "retried once: {delivered:?}");
                assert_eq!(delivered[0].attempt.intent_key, queued);
            }
            false => assert!(
                matches!(outcome, ReconcileOutcome::Uncertain(_)),
                "an unmarked claim proves nothing: {outcome:?}"
            ),
        }
    }
}
