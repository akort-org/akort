//! Fenced LRU RAM-watermark hibernation of non-multiplexed harness sessions (docs/architecture/07).

use std::sync::{Arc, Mutex, OnceLock};

use crate::common;
use akort_daemon::clock::{Clock, ManualClock};
use akort_daemon::harness::hibernation::{
    CheckpointManifest, DispatchBlock, HibernationError, Hibernator, Reconciled, Trigger,
    WakeOutcome, read_checkpoint, write_checkpoint,
};
use akort_daemon::harness::memory::FakeSampler;
use akort_daemon::harness::pool::{
    FakeAdapter, FakeCall, LaunchSpec, PoolError, ReattachRefused, Reattached, ReplayMessage,
    ReplayRole, RuntimeAdapter, RuntimeClass, SessionBinding, SessionKey, SessionLaunch,
    TerminateOutcome, TurnAttempt,
};
use akort_daemon::harness::session_store::{
    self as store, Admission, Busy, HandleState, HoldReason, LaunchMarker, ResumeFence,
    SessionHandle, StoreError,
};
use akort_daemon::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_daemon::process::{Liveness, ProcessHost};
use akort_daemon::state::DaemonState;
use akort_daemon::{AkortDaemon, DaemonConfig, Io, v1};
use common::TestDir;

/// A local-v1 adapter must name an address before it opens a session; these tests never call it.
fn unused_endpoint() -> akort_daemon::harness::adapters::local_v1::LocalV1Config {
    akort_daemon::harness::adapters::local_v1::LocalV1Config {
        base_url: Some("http://127.0.0.1:9".into()),
        ..Default::default()
    }
}

/// A first launch through the adapter's own `prepare`, as dispatch would make it.
async fn spawn_fresh(adapter: &dyn RuntimeAdapter, key: &SessionKey) -> SessionLaunch {
    let spec = LaunchSpec::default();
    let binding = SessionBinding::fresh(adapter.prepare(key, &spec).await.expect("prepare"));
    adapter.spawn(key, &spec, &binding).await.expect("spawn")
}

/// A fixed spec, standing in for akortd's workspace resolver.
struct TestSpecs;

impl LaunchSpecSource for TestSpecs {
    fn launch_spec(
        &self,
        _state: &DaemonState,
        _key: &SessionKey,
    ) -> Result<LaunchSpec, WorkspaceError> {
        Ok(LaunchSpec {
            cwd: std::env::temp_dir(),
            ..LaunchSpec::default()
        })
    }
}

fn test_specs() -> Arc<dyn LaunchSpecSource> {
    Arc::new(TestSpecs)
}

struct ExitedHost;

impl ProcessHost for ExitedHost {
    fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
        Liveness::Exited
    }
}

fn key(agent: &str, account: &str) -> SessionKey {
    SessionKey {
        agent_id: agent.into(),
        harness_key: "claude".into(),
        provider_key: "anthropic".into(),
        account_key: account.into(),
    }
}

async fn seed_agent(daemon: &AkortDaemon, id: &str, state: v1::AgentState) {
    let id = id.to_owned();
    store::write(daemon, move |tx| {
        let agent = v1::Agent {
            r#ref: Some(tx.make_ref("agents", &id, 1)),
            state: Some(state as i32),
            ..Default::default()
        };
        tx.put(agent);
        Ok(())
    })
    .await
    .expect("seed agent");
}

async fn get(daemon: &AkortDaemon, key: &SessionKey) -> SessionHandle {
    let key = key.clone();
    daemon
        .query_ledger(move |sql| Ok(store::load(sql, &key)))
        .await
        .expect("read")
        .expect("load")
        .expect("handle exists")
}

async fn admission(daemon: &AkortDaemon, agent: &str) -> Admission {
    let agent = agent.to_owned();
    store::write(daemon, move |tx| Ok(store::admission(tx, &agent)))
        .await
        .expect("admission")
}

fn resume_calls(adapter: &FakeAdapter) -> usize {
    adapter
        .calls()
        .iter()
        .filter(|call| matches!(call, FakeCall::Resume { .. }))
        .count()
}

fn spawn_calls(adapter: &FakeAdapter) -> usize {
    adapter
        .calls()
        .iter()
        .filter(|call| matches!(call, FakeCall::Spawn(_)))
        .count()
}

struct Rig {
    _dir: TestDir,
    daemon: Arc<AkortDaemon>,
    clock: Arc<ManualClock>,
    sampler: Arc<FakeSampler>,
    claude: Arc<FakeAdapter>,
    hibernator: Arc<Hibernator>,
}

impl Rig {
    fn new(label: &str) -> Self {
        let dir = TestDir::new(label);
        let clock = common::clock();
        let daemon = AkortDaemon::open(DaemonConfig::new(dir.path()).with_clock(clock.clone()))
            .expect("open daemon");
        let sampler = Arc::new(FakeSampler::new(10.0));
        let claude = Arc::new(FakeAdapter::new(
            "claude",
            RuntimeClass::PerSessionSubprocess,
        ));
        let hibernator = Arc::new(
            Hibernator::new(
                daemon.clone(),
                sampler.clone(),
                clock.clone(),
                Arc::new(ExitedHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter("claude", claude.clone()),
        );
        Self {
            _dir: dir,
            daemon,
            clock,
            sampler,
            claude,
            hibernator,
        }
    }

    fn now_ms(&self) -> i64 {
        self.clock.now().timestamp_millis()
    }

    async fn warm(&self, key: &SessionKey, last_activity_ms: i64) -> SessionLaunch {
        let launch = spawn_fresh(&*self.claude, key).await;
        let (key, stored) = (key.clone(), launch.clone());
        store::write(&self.daemon, move |tx| {
            store::put_live_pin(tx, &key);
            store::create_warm(tx, &key, &stored, last_activity_ms)
        })
        .await
        .expect("create warm");
        launch
    }

    async fn pin(&self, key: &SessionKey) {
        let key = key.clone();
        store::write(&self.daemon, move |tx| {
            store::put_live_pin(tx, &key);
            Ok(())
        })
        .await
        .expect("pin");
    }

    async fn agent_state(&self, id: &str) -> Option<i32> {
        let id = id.to_owned();
        self.daemon
            .read(|s| s.get::<v1::Agent>(&id).and_then(|agent| agent.state))
    }
}

#[tokio::test]
async fn pressure_enters_at_75_holds_through_70_and_leaves_at_65() {
    let rig = Rig::new("hib-pressure");
    let config = rig.hibernator.config();
    assert_eq!((config.high_pct, config.low_pct), (75.0, 65.0));
    let now = rig.now_ms();
    for agent in ["p0", "p1", "p2", "p3", "p4"] {
        seed_agent(&rig.daemon, agent, v1::AgentState::Waiting).await;
    }

    rig.warm(&key("p0", "acct"), now).await;
    for used in [60.0, 74.9] {
        rig.sampler.set(used);
        let report = rig.hibernator.tick().await.unwrap();
        assert!(!report.pressure && report.hibernated.is_empty(), "{used}%");
    }

    rig.sampler.set(75.0);
    let report = rig.hibernator.tick().await.unwrap();
    assert!(report.pressure);
    assert_eq!(
        report.hibernated,
        vec![(key("p0", "acct"), Trigger::Pressure)]
    );

    for (agent, used) in [("p1", 70.0), ("p2", 65.1)] {
        let session = key(agent, "acct");
        rig.warm(&session, now).await;
        rig.sampler.set(used);
        let report = rig.hibernator.tick().await.unwrap();
        assert!(report.pressure, "still evicting at {used}%");
        assert_eq!(
            report.hibernated,
            vec![(session.clone(), Trigger::Pressure)]
        );
        assert_eq!(
            get(&rig.daemon, &session).await.state,
            HandleState::Hibernated
        );
    }

    let calm = key("p3", "acct");
    rig.warm(&calm, now).await;
    rig.sampler.set(64.0);
    let report = rig.hibernator.tick().await.unwrap();
    assert!(!report.pressure && report.hibernated.is_empty());
    assert_eq!(get(&rig.daemon, &calm).await.state, HandleState::Warm);

    let below_high = key("p4", "acct");
    rig.warm(&below_high, now).await;
    rig.sampler.set(70.0);
    let report = rig.hibernator.tick().await.unwrap();
    assert!(!report.pressure && report.hibernated.is_empty());
    assert_eq!(rig.claude.live_sessions(&calm), 1);
    assert_eq!(rig.claude.live_sessions(&below_high), 1);
}

#[tokio::test]
async fn eviction_order_is_done_then_stopped_failed_then_oldest_waiting_never_running() {
    let rig = Rig::new("hib-order");
    let now = rig.now_ms();
    let cases = [
        ("waiting-old", v1::AgentState::Waiting, now - 50),
        ("waiting-new", v1::AgentState::Waiting, now - 10),
        ("failed", v1::AgentState::Failed, now - 5),
        ("stopped", v1::AgentState::Stopped, now - 7),
        ("done", v1::AgentState::Done, now - 1),
        ("running", v1::AgentState::Running, now - 100),
        ("needs-you", v1::AgentState::NeedsYou, now - 100),
    ];
    for (agent, state, at) in cases {
        seed_agent(&rig.daemon, agent, state).await;
        rig.warm(&key(agent, "acct"), at).await;
    }

    rig.sampler.set(80.0);
    let report = rig.hibernator.tick().await.unwrap();
    let order: Vec<_> = report
        .hibernated
        .iter()
        .map(|(session, trigger)| (session.agent_id.as_str(), *trigger))
        .collect();
    assert_eq!(
        order,
        vec![
            ("done", Trigger::Pressure),
            ("stopped", Trigger::Pressure),
            ("failed", Trigger::Pressure),
            ("waiting-old", Trigger::Pressure),
            ("waiting-new", Trigger::Pressure),
        ]
    );
    for agent in ["running", "needs-you"] {
        assert_eq!(
            get(&rig.daemon, &key(agent, "acct")).await.state,
            HandleState::Warm
        );
    }
    assert_eq!(rig.claude.total_live_sessions(), 2);
}

#[tokio::test]
async fn ten_minute_idle_hibernates_without_pressure_but_never_a_running_agent() {
    let rig = Rig::new("hib-idle");
    assert_eq!(rig.hibernator.config().idle_hibernate_ms, 600_000);
    let (idle, running) = (key("idle", "acct"), key("busy", "acct"));
    seed_agent(&rig.daemon, "idle", v1::AgentState::Waiting).await;
    seed_agent(&rig.daemon, "busy", v1::AgentState::Running).await;
    let start = rig.now_ms();
    rig.warm(&idle, start).await;
    rig.warm(&running, start).await;

    rig.clock.advance(chrono::Duration::seconds(599));
    let report = rig.hibernator.tick().await.unwrap();
    assert!(!report.pressure && report.hibernated.is_empty());

    rig.clock.advance(chrono::Duration::seconds(1));
    let report = rig.hibernator.tick().await.unwrap();
    assert!(!report.pressure);
    assert_eq!(report.hibernated, vec![(idle.clone(), Trigger::Idle)]);
    assert_eq!(get(&rig.daemon, &idle).await.state, HandleState::Hibernated);
    assert_eq!(get(&rig.daemon, &running).await.state, HandleState::Warm);
    assert_eq!(rig.claude.live_sessions(&running), 1);
}

#[derive(Debug)]
struct Seen {
    phase: &'static str,
    state: Option<HandleState>,
    admission: Admission,
    concurrent_wake: Result<WakeOutcome, HibernationError>,
}

/// Runs inside the adapter's terminate/resume, i.e. exactly while the handle is fenced.
struct Probe {
    inner: Arc<FakeAdapter>,
    daemon: Arc<AkortDaemon>,
    key: SessionKey,
    hibernator: OnceLock<Arc<Hibernator>>,
    seen: Mutex<Vec<Seen>>,
}

impl Probe {
    async fn observe(&self, phase: &'static str) {
        let (agent, session) = (self.key.agent_id.clone(), self.key.clone());
        let (state, admission) = store::write(&self.daemon, move |tx| {
            let state = store::load(tx.sql, &session)?.map(|handle| handle.state);
            let admission = store::admission(tx, &agent);
            Ok((state, admission))
        })
        .await
        .expect("probe write");
        let hibernator = self.hibernator.get().expect("hibernator wired").clone();
        let concurrent_wake = hibernator.wake(&self.key).await;
        self.seen.lock().unwrap().push(Seen {
            phase,
            state,
            admission,
            concurrent_wake,
        });
    }
}

impl RuntimeAdapter for Probe {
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
            self.observe("resuming").await;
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
            self.observe("hibernating").await;
            self.inner.terminate(launch).await
        })
    }
}

#[tokio::test]
async fn fenced_quiescence_holds_admission_until_the_session_settles() {
    let rig = Rig::new("hib-fence");
    let session = key("a1", "acct");
    seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
    rig.warm(&session, 0).await;
    let probe = Arc::new(Probe {
        inner: rig.claude.clone(),
        daemon: rig.daemon.clone(),
        key: session.clone(),
        hibernator: OnceLock::new(),
        seen: Mutex::new(Vec::new()),
    });
    let hibernator = Arc::new(
        Hibernator::new(
            rig.daemon.clone(),
            rig.sampler.clone(),
            rig.clock.clone(),
            Arc::new(ExitedHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter("claude", probe.clone()),
    );
    probe.hibernator.set(hibernator.clone()).ok();
    assert_eq!(admission(&rig.daemon, "a1").await, Admission::Admit);

    hibernator.hibernate(&session).await.unwrap();
    assert_eq!(
        resume_calls(&rig.claude),
        0,
        "no wake entered the dying process"
    );
    assert_eq!(
        get(&rig.daemon, &session).await.state,
        HandleState::Hibernated
    );
    assert_eq!(admission(&rig.daemon, "a1").await, Admission::Admit);
    {
        let seen = probe.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].phase, "hibernating");
        assert_eq!(seen[0].state, Some(HandleState::Hibernating));
        assert_eq!(
            seen[0].admission,
            Admission::Hold {
                reason: HoldReason::Hibernating
            }
        );
        assert_eq!(
            seen[0].concurrent_wake,
            Ok(WakeOutcome::NotWakeable(HandleState::Hibernating))
        );
    }

    let outcome = hibernator.wake(&session).await.unwrap();
    assert!(matches!(outcome, WakeOutcome::Resumed { .. }));
    assert_eq!(get(&rig.daemon, &session).await.state, HandleState::Warm);
    assert_eq!(admission(&rig.daemon, "a1").await, Admission::Admit);
    let seen = probe.seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[1].phase, "resuming");
    assert_eq!(seen[1].state, Some(HandleState::Resuming));
    assert_eq!(
        seen[1].admission,
        Admission::Hold {
            reason: HoldReason::Resuming
        }
    );
    assert_eq!(
        seen[1].concurrent_wake,
        Ok(WakeOutcome::NotWakeable(HandleState::Resuming))
    );
    assert_eq!(rig.claude.live_sessions(&session), 1);
    assert_eq!(resume_calls(&rig.claude), 1);
}

#[tokio::test]
async fn unsettled_mcp_claim_blocks_hibernation_until_settled() {
    let rig = Rig::new("hib-claim");
    let session = key("busy", "acct");
    seed_agent(&rig.daemon, "busy", v1::AgentState::Waiting).await;
    rig.warm(&session, 0).await;
    store::write(&rig.daemon, |tx| {
        tx.sql.execute(
            "INSERT INTO effect_ledger (effect_key, mission_id, target_kind, target_id, claim_generation, state, claimed_cursor) VALUES ('mcp-ext:t:c', 'm', 'agents', 'busy', 1, 'claimed', 1)",
            [],
        )?;
        Ok(())
    })
    .await
    .unwrap();

    assert!(matches!(
        rig.hibernator.hibernate(&session).await,
        Err(HibernationError::Store(StoreError::Busy(
            Busy::UnsettledEffects(1)
        )))
    ));
    rig.sampler.set(90.0);
    let report = rig.hibernator.tick().await.unwrap();
    assert!(report.hibernated.is_empty() && report.skipped.len() == 1);
    assert_eq!(get(&rig.daemon, &session).await.state, HandleState::Warm);
    assert_eq!(rig.claude.live_sessions(&session), 1);
    assert_eq!(admission(&rig.daemon, "busy").await, Admission::Admit);

    store::write(&rig.daemon, |tx| {
        tx.sql
            .execute("UPDATE effect_ledger SET state = 'settled'", [])?;
        Ok(())
    })
    .await
    .unwrap();
    let handle = rig.hibernator.hibernate(&session).await.unwrap();
    assert_eq!(handle.state, HandleState::Hibernated);
}

#[tokio::test]
async fn crash_before_checkpoint_commit_enters_recovery_hold_never_silent_hibernated() {
    let dir = TestDir::new("hib-crash");
    let clock = common::clock();
    let open = || {
        AkortDaemon::open(DaemonConfig::new(dir.path()).with_clock(clock.clone()))
            .expect("open daemon")
    };
    let daemon = open();
    let (missing, corrupt, valid) = (
        key("a-missing", "acct"),
        key("a-corrupt", "acct"),
        key("a-valid", "acct"),
    );
    let launch = SessionLaunch {
        pid: Some(4_000_001),
        start_identity: Some("fake:crash".into()),
        external_session_id: "ext".into(),
        control_channel_uri: None,
        session_bind_token: "bind".into(),
        process_group_token: None,
    };
    for session in [&missing, &corrupt, &valid] {
        let (session, launch) = (session.clone(), launch.clone());
        let state_dir = daemon.state_dir().to_owned();
        let is_valid = session == valid;
        let is_corrupt = session == corrupt;
        store::write(&daemon, move |tx| {
            let warm = store::create_warm(tx, &session, &launch, 0)?;
            let hibernating = store::begin_hibernate(
                tx,
                &session,
                warm.fence(),
                store::turn_fence(tx, &session.agent_id),
            )?;
            if is_valid || is_corrupt {
                let manifest = CheckpointManifest {
                    agent_id: session.agent_id.clone(),
                    harness_key: session.harness_key.clone(),
                    provider_key: session.provider_key.clone(),
                    account_key: session.account_key.clone(),
                    external_session_id: hibernating.external_session_id.clone(),
                    process_gen: hibernating.process_gen,
                    session_gen: hibernating.session_gen,
                    last_delivered_ordinal: hibernating.last_delivered_ordinal,
                    written_at_ms: 0,
                    turn: Default::default(),
                };
                let mut checkpoint_ref =
                    write_checkpoint(&state_dir, &manifest).expect("write checkpoint");
                if is_corrupt {
                    let (path, _) = checkpoint_ref.rsplit_once('#').expect("hash tag");
                    checkpoint_ref = format!("{path}#sha256:{}", "0".repeat(64));
                }
                store::record_checkpoint(tx, &session, hibernating.fence(), &checkpoint_ref)?;
            }
            Ok(())
        })
        .await
        .unwrap();
    }
    common::shutdown(daemon);

    let daemon = open();
    let claude = Arc::new(FakeAdapter::new(
        "claude",
        RuntimeClass::PerSessionSubprocess,
    ));
    let hibernator = Hibernator::new(
        daemon.clone(),
        Arc::new(FakeSampler::new(10.0)),
        clock.clone(),
        Arc::new(ExitedHost),
    )
    .with_launch_specs(test_specs())
    .with_adapter("claude", claude.clone());
    let mut outcomes = hibernator.reconcile_on_boot().await.unwrap();
    outcomes.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        outcomes,
        vec![
            (corrupt.clone(), Reconciled::RecoveryHold),
            (missing.clone(), Reconciled::RecoveryHold),
            (valid.clone(), Reconciled::Hibernated),
        ]
    );
    for held in [&missing, &corrupt] {
        let handle = get(&daemon, held).await;
        assert_eq!(handle.state, HandleState::RecoveryHold);
        assert_eq!(
            admission(&daemon, &held.agent_id).await,
            Admission::Hold {
                reason: HoldReason::RecoveryHold
            }
        );
        assert_eq!(
            hibernator.wake(held).await,
            Ok(WakeOutcome::NotWakeable(HandleState::RecoveryHold))
        );
    }
    let handle = get(&daemon, &valid).await;
    assert_eq!(handle.state, HandleState::Hibernated);
    read_checkpoint(daemon.state_dir(), &handle.checkpoint_ref.unwrap()).expect("verified");
    assert_eq!(admission(&daemon, &valid.agent_id).await, Admission::Admit);
    assert!(
        claude
            .calls()
            .iter()
            .all(|call| !matches!(call, FakeCall::Spawn(_) | FakeCall::Resume { .. }))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_wakes_reserve_atomically_and_launch_one_native_session() {
    let rig = Rig::new("hib-wake-race");
    let session = key("a1", "acct");
    seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
    rig.warm(&session, 0).await;
    rig.hibernator.hibernate(&session).await.unwrap();
    assert_eq!(rig.claude.live_sessions(&session), 0);

    let wakers: Vec<_> = (0..8)
        .map(|_| {
            let (hibernator, session) = (rig.hibernator.clone(), session.clone());
            tokio::spawn(async move { hibernator.wake(&session).await })
        })
        .collect();
    let mut results = Vec::new();
    for waker in wakers {
        results.push(waker.await.unwrap());
    }
    let resumed = results
        .iter()
        .filter(|result| matches!(result, Ok(WakeOutcome::Resumed { .. })))
        .count();
    assert_eq!(resumed, 1, "{results:?}");
    assert_eq!(rig.claude.live_sessions(&session), 1);
    assert_eq!(resume_calls(&rig.claude), 1);
    let handle = get(&rig.daemon, &session).await;
    assert_eq!(
        (handle.state, handle.launch_marker, handle.session_gen),
        (HandleState::Warm, LaunchMarker::Running, 2)
    );
    assert_eq!(
        rig.hibernator.wake(&session).await,
        Ok(WakeOutcome::AlreadyWarm)
    );
}

#[tokio::test]
async fn wake_resumes_the_native_session_by_external_id_and_cycles_cleanly() {
    let rig = Rig::new("hib-resume");
    let session = key("a1", "acct");
    seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
    let first = rig.warm(&session, 0).await;
    let process_id = store::session_process_id(&session);
    assert!(
        rig.daemon
            .read(|s| s.get::<v1::OwnedProcess>(&process_id).is_some())
    );

    let hibernated = rig.hibernator.hibernate(&session).await.unwrap();
    assert_eq!(
        hibernated.external_session_id.as_deref(),
        Some(first.external_session_id.as_str())
    );
    assert!(
        rig.daemon
            .read(|s| s.get::<v1::OwnedProcess>(&process_id).is_none())
    );
    assert_eq!(rig.claude.live_sessions(&session), 0);

    rig.clock.advance(chrono::Duration::seconds(30));
    let outcome = rig.hibernator.wake(&session).await.unwrap();
    let WakeOutcome::Resumed {
        launch,
        session_gen,
    } = outcome
    else {
        panic!("expected Resumed, got {outcome:?}");
    };
    assert_eq!(session_gen, 2);
    assert_eq!(launch.external_session_id, first.external_session_id);
    let handle = get(&rig.daemon, &session).await;
    assert_eq!(
        (
            handle.state,
            handle.launch_marker,
            handle.checkpoint_ref.clone()
        ),
        (HandleState::Warm, LaunchMarker::Running, None)
    );
    assert_eq!(handle.last_activity_ms, rig.now_ms());
    assert_eq!(
        handle.external_session_id.as_deref(),
        Some(first.external_session_id.as_str())
    );
    let attempt = handle.resume_attempt_id.clone().expect("attempt id");
    assert!(rig.claude.calls().iter().any(|call| matches!(
        call,
        FakeCall::Resume { key, external_session_id, binding }
            if *key == session
                && *external_session_id == first.external_session_id
                && binding.resume_attempt_id == attempt
                && Some(&binding.session_bind_token) == handle.session_bind_token.as_ref()
    )));
    assert_eq!(
        spawn_calls(&rig.claude),
        1,
        "wake resumes, never cold-spawns"
    );
    assert_eq!(rig.claude.live_sessions(&session), 1);
    let process = rig
        .daemon
        .read(|s| s.get::<v1::OwnedProcess>(&process_id).cloned())
        .expect("process recorded again");
    assert_eq!(Some(process.pid), launch.pid);
    assert_eq!(Some(process.start_identity), launch.start_identity);

    let again = rig.hibernator.hibernate(&session).await.unwrap();
    assert_eq!(
        (again.state, again.process_gen, again.session_gen),
        (HandleState::Hibernated, 3, 2)
    );
    let outcome = rig.hibernator.wake(&session).await.unwrap();
    assert!(matches!(
        outcome,
        WakeOutcome::Resumed { session_gen: 3, .. }
    ));
    assert_eq!(resume_calls(&rig.claude), 2);
    assert_eq!(rig.claude.live_sessions(&session), 1);
}

#[tokio::test]
async fn file_locks_pause_stop_fences_and_agent_state_survive_hibernate_and_wake() {
    let rig = Rig::new("hib-ownership");
    let cases = [
        ("w", v1::AgentState::Waiting),
        ("d", v1::AgentState::Done),
        ("s", v1::AgentState::Stopped),
        ("p", v1::AgentState::Waiting),
    ];
    for (agent, state) in cases {
        seed_agent(&rig.daemon, agent, state).await;
        rig.warm(&key(agent, "acct"), 0).await;
    }
    store::write(&rig.daemon, |tx| {
        for (id, holder) in [("lock-w", "w"), ("lock-s", "s")] {
            let lock = v1::FileLock {
                r#ref: Some(tx.make_ref("file_locks", id, 1)),
                repo_id: "repo".into(),
                canonical_path: format!("src/{id}.rs"),
                holder_lane_id: holder.into(),
                ownership_version: 7,
                ..Default::default()
            };
            tx.put(lock);
        }
        let mission = v1::Mission {
            r#ref: Some(tx.make_ref("missions", "m1", 1)),
            pause_phase: Some(v1::PausePhase::Paused as i32),
            ..Default::default()
        };
        tx.put(mission);
        tx.internal()
            .agents
            .entry("p".into())
            .or_default()
            .mission_id = "m1".into();
        Ok(())
    })
    .await
    .unwrap();
    let snapshot = |rig: &Rig| {
        rig.daemon.read(|s| {
            (
                ["w", "d", "s", "p"].map(|id| s.get::<v1::Agent>(id).cloned()),
                ["lock-w", "lock-s"].map(|id| s.get::<v1::FileLock>(id).cloned()),
                s.get::<v1::Mission>("m1").cloned(),
            )
        })
    };
    let before = snapshot(&rig);
    assert!(before.1.iter().all(Option::is_some) && before.2.is_some());

    for (agent, _) in cases {
        let handle = rig.hibernator.hibernate(&key(agent, "acct")).await.unwrap();
        assert_eq!(handle.state, HandleState::Hibernated);
    }
    assert_eq!(snapshot(&rig), before);
    for (agent, state) in cases {
        assert_eq!(rig.agent_state(agent).await, Some(state as i32));
        let outcome = rig.hibernator.wake(&key(agent, "acct")).await.unwrap();
        match agent {
            "s" => assert_eq!(outcome, WakeOutcome::Fenced(ResumeFence::Stopped)),
            "p" => assert_eq!(outcome, WakeOutcome::Fenced(ResumeFence::Paused)),
            _ => assert!(matches!(outcome, WakeOutcome::Resumed { .. })),
        }
    }
    for agent in ["s", "p"] {
        assert_eq!(
            get(&rig.daemon, &key(agent, "acct")).await.state,
            HandleState::Hibernated,
            "Stop and Pause beat resume: {agent} is never relaunched"
        );
        assert_eq!(rig.claude.live_sessions(&key(agent, "acct")), 0);
    }
    assert_eq!(snapshot(&rig), before);
    for (agent, state) in cases {
        assert_eq!(rig.agent_state(agent).await, Some(state as i32));
    }
}

#[tokio::test]
async fn sessions_keyed_by_agent_harness_provider_account_stay_separate() {
    let rig = Rig::new("hib-accounts");
    seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
    let (a, b) = (key("a1", "acct-a"), key("a1", "acct-b"));
    let other_provider = SessionKey {
        provider_key: "openai".into(),
        ..key("a1", "acct-a")
    };
    let launch_a = rig.warm(&a, 0).await;
    rig.hibernator.hibernate(&a).await.unwrap();

    let launch_b = rig.warm(&b, 0).await;
    let launch_c = rig.warm(&other_provider, 0).await;
    assert_eq!(get(&rig.daemon, &a).await.state, HandleState::Hibernated);
    assert_eq!(
        get(&rig.daemon, &a).await.external_session_id.as_deref(),
        Some(launch_a.external_session_id.as_str())
    );
    let ids = [&launch_a, &launch_b, &launch_c].map(|l| l.external_session_id.clone());
    assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2]);

    let hibernated_b = rig.hibernator.hibernate(&b).await.unwrap();
    let hibernated_a = get(&rig.daemon, &a).await;
    assert_ne!(hibernated_a.checkpoint_ref, hibernated_b.checkpoint_ref);
    let manifest_a = read_checkpoint(
        rig.daemon.state_dir(),
        &hibernated_a.checkpoint_ref.unwrap(),
    )
    .unwrap();
    let manifest_b = read_checkpoint(
        rig.daemon.state_dir(),
        &hibernated_b.checkpoint_ref.unwrap(),
    )
    .unwrap();
    assert_eq!(
        (
            manifest_a.account_key.as_str(),
            manifest_b.account_key.as_str()
        ),
        ("acct-a", "acct-b")
    );
    assert_eq!(
        get(&rig.daemon, &other_provider).await.state,
        HandleState::Warm
    );
    assert_eq!(rig.claude.live_sessions(&other_provider), 1);

    rig.pin(&a).await;
    assert_eq!(
        rig.hibernator.wake(&a).await,
        Ok(WakeOutcome::Superseded(DispatchBlock::AmbiguousSession)),
        "a pin names no provider: two open providers for one (agent, harness, account) fail closed"
    );
    assert_eq!(resume_calls(&rig.claude), 0);
    let mut closed = get(&rig.daemon, &other_provider).await;
    closed.state = HandleState::Closed;
    store::write(&rig.daemon, move |tx| store::put_handle(tx, &closed))
        .await
        .unwrap();
    rig.hibernator.wake(&a).await.unwrap();
    assert_eq!(get(&rig.daemon, &b).await.state, HandleState::Hibernated);
    assert_eq!(rig.claude.live_sessions(&a), 1);
    assert_eq!(rig.claude.live_sessions(&b), 0);
    let resumed: Vec<_> = rig
        .claude
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            FakeCall::Resume {
                key,
                external_session_id,
                ..
            } => Some((key, external_session_id)),
            _ => None,
        })
        .collect();
    assert_eq!(
        resumed,
        vec![(a.clone(), launch_a.external_session_id.clone())]
    );

    assert_eq!(
        rig.hibernator.wake(&b).await,
        Ok(WakeOutcome::Superseded(DispatchBlock::FenceMoved)),
        "only the live pin's account resumes"
    );
    rig.pin(&b).await;
    rig.hibernator.wake(&b).await.unwrap();
    let all = rig
        .daemon
        .query_ledger(|sql| Ok(store::list_for_agent(sql, "a1")))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(
        get(&rig.daemon, &b).await.external_session_id.as_deref(),
        Some(launch_b.external_session_id.as_str())
    );
}

// ---- D1: commands are accepted while cold; only the native turn dispatch is gated ----

mod gated_dispatch {
    use super::*;
    use akort_daemon::fixture::ids;
    use akort_daemon::harness::hibernation::{DispatchBlock, DispatchGate, DispatchGateDecision};
    use akort_daemon::mission::{AgentDispatch, AgentRunner, DispatchAck, DispatchError};
    use common::{assert_accepted, entity, meta, mission, open_seeded, owner, phase, rid};

    #[derive(Default)]
    struct CountingRunner {
        dispatches: Mutex<Vec<AgentDispatch>>,
    }

    impl CountingRunner {
        fn seen(&self) -> Vec<AgentDispatch> {
            self.dispatches.lock().unwrap().clone()
        }
    }

    impl AgentRunner for CountingRunner {
        fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
            Box::pin(async move {
                let ack = DispatchAck::new(format!("ack-{}", intent.intent_key));
                self.dispatches.lock().unwrap().push(intent);
                Ok(ack)
            })
        }
    }

    /// The seeded coordinator with no queue backlog or armed wave, so a `SendRequest` is admissible.
    async fn idle_coordinator(daemon: &AkortDaemon) {
        store::write(daemon, |tx| {
            let thread = ids::THREAD_COORDINATOR;
            let backlog: Vec<String> = tx
                .rows::<v1::QueueItem>()
                .iter()
                .filter(|(_, item)| item.thread_id == thread)
                .map(|(id, _)| id.clone())
                .collect();
            for id in backlog {
                tx.remove::<v1::QueueItem>(&id);
            }
            let waves: Vec<String> = tx
                .rows::<v1::Wave>()
                .iter()
                .filter(|(_, wave)| wave.parent_id == ids::AGENT_COORDINATOR)
                .map(|(id, _)| id.clone())
                .collect();
            for id in waves {
                tx.remove::<v1::Wave>(&id);
            }
            Ok(())
        })
        .await
        .expect("idle coordinator");
    }

    struct SeededRig {
        _dir: TestDir,
        daemon: Arc<AkortDaemon>,
        claude: Arc<FakeAdapter>,
        hibernator: Arc<Hibernator>,
        session: SessionKey,
    }

    impl SeededRig {
        async fn hibernated(label: &str) -> Self {
            let dir = TestDir::new(label);
            let clock = common::clock();
            let daemon = open_seeded(&dir, clock.clone());
            let claude = Arc::new(FakeAdapter::new(
                "claude",
                RuntimeClass::PerSessionSubprocess,
            ));
            let hibernator = Arc::new(
                Hibernator::new(
                    daemon.clone(),
                    Arc::new(FakeSampler::new(10.0)),
                    clock,
                    Arc::new(ExitedHost),
                )
                .with_launch_specs(test_specs())
                .with_adapter("claude", claude.clone()),
            );
            let session = key(ids::AGENT_COORDINATOR, ids::ACCOUNT_CLAUDE_TEAM);
            let launch = spawn_fresh(&*claude, &session).await;
            let (stored_key, stored) = (session.clone(), launch);
            store::write(&daemon, move |tx| {
                store::create_warm(tx, &stored_key, &stored, 0)
            })
            .await
            .expect("create warm");
            hibernator.hibernate(&session).await.expect("hibernate");
            assert_eq!(get(&daemon, &session).await.state, HandleState::Hibernated);
            idle_coordinator(&daemon).await;
            Self {
                _dir: dir,
                daemon,
                claude,
                hibernator,
                session,
            }
        }

        fn coordinator_target() -> v1::Target {
            v1::Target {
                environment_id: ids::ENV_LOCAL.into(),
                mission_id: Some(ids::MISSION_LIVE.into()),
                thread_id: Some(ids::THREAD_COORDINATOR.into()),
                entity_id: Some(ids::AGENT_COORDINATOR.into()),
                ..Default::default()
            }
        }

        async fn stage(&self, text: &str) -> v1::Ref {
            let target = Self::coordinator_target();
            self.daemon
                .submit(
                    &owner(),
                    v1::StageBatchRequest {
                        meta: meta(target, 0),
                        batch_id: rid(),
                        purpose: Some(v1::StagePurpose::MessageBody as i32),
                        ordinal: 0,
                        digest: akort_daemon::staging::digest(text.as_bytes()),
                        chunk: text.as_bytes().to_vec(),
                        final_chunk: true,
                    },
                )
                .await
                .expect("stage")
                .result
                .expect("staged ref")
        }

        /// A real `SendRequest`, the ordinary owner message path.
        async fn send(&self, text: &str) -> v1::Receipt {
            let message_ref = self.stage(text).await;
            let receipt = self
                .daemon
                .submit(
                    &owner(),
                    v1::SendRequest {
                        meta: meta(Self::coordinator_target(), 0),
                        message_ref: Some(message_ref),
                        ..Default::default()
                    },
                )
                .await
                .expect("send");
            assert_accepted(&receipt);
            assert_eq!(phase(&receipt), v1::ReceiptPhase::Accepted);
            receipt
        }

        /// The coordinator's `(state, turn_id)`: what a started turn changes.
        fn coordinator(&self) -> (Option<i32>, Option<String>) {
            let state = self.daemon.read(|s| {
                s.get::<v1::Agent>(ids::AGENT_COORDINATOR)
                    .and_then(|agent| agent.state)
            });
            let turn = self
                .daemon
                .active_turn(ids::AGENT_COORDINATOR)
                .map(|turn| turn.0);
            (state, turn)
        }

        async fn stop_coordinator(&self) {
            let stopped = self
                .daemon
                .submit(
                    &owner(),
                    v1::StopAgentRequest {
                        meta: meta(entity(ids::AGENT_COORDINATOR), 0),
                        turn_id: String::new(),
                    },
                )
                .await
                .expect("stop");
            assert_accepted(&stopped);
        }

        async fn steer(&self, text: &str) -> v1::Receipt {
            let target = Self::coordinator_target();
            let message_ref = self
                .daemon
                .submit(
                    &owner(),
                    v1::StageBatchRequest {
                        meta: meta(target.clone(), 0),
                        batch_id: rid(),
                        purpose: Some(v1::StagePurpose::MessageBody as i32),
                        ordinal: 0,
                        digest: akort_daemon::staging::digest(text.as_bytes()),
                        chunk: text.as_bytes().to_vec(),
                        final_chunk: true,
                    },
                )
                .await
                .expect("stage")
                .result
                .expect("staged ref");
            let turn_id = self
                .daemon
                .active_turn(ids::AGENT_COORDINATOR)
                .expect("active turn")
                .0;
            let receipt = self
                .daemon
                .submit(
                    &owner(),
                    v1::SteerRequest {
                        meta: meta(target, 0),
                        turn_id,
                        method: Some(v1::SteerMethod::SendNow as i32),
                        message_ref: Some(message_ref),
                        promote_item_id: None,
                    },
                )
                .await
                .expect("steer");
            assert_accepted(&receipt);
            assert_eq!(phase(&receipt), v1::ReceiptPhase::Accepted);
            receipt
        }

        fn pending_outbox(&self) -> i64 {
            common::count(
                &self.daemon,
                "SELECT COUNT(*) FROM outbox WHERE state = 'pending'",
            )
        }

        async fn drain(&self, runner: &CountingRunner) {
            for _ in 0..2 {
                self.daemon
                    .drain_agent_outbox_gated(runner, self.hibernator.clone())
                    .await
                    .expect("drain");
                self.hibernator.join_resumes().await;
            }
        }

        async fn receipt(&self, id: &str) -> v1::Receipt {
            match self
                .daemon
                .get_receipt(
                    &owner(),
                    v1::ReceiptQuery {
                        environment_id: ids::ENV_LOCAL.into(),
                        device_id: owner().device,
                        client_request_id: id.to_owned(),
                    },
                )
                .await
                .expect("get_receipt")
                .lookup
            {
                Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => receipt,
                other => panic!("expected receipt, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn send_accepted_cold_then_pause_then_warm_session_starts_no_turn() {
        let rig = SeededRig::hibernated("d1-pause").await;
        let receipt = rig.send("queued while hibernated").await;
        assert_eq!(rig.pending_outbox(), 1);

        let mission_revision = rig.daemon.read(|s| {
            s.get::<v1::Mission>(ids::MISSION_LIVE)
                .and_then(|m| m.r#ref.as_ref().map(|r| r.revision))
                .expect("mission")
        });
        let paused = rig
            .daemon
            .submit(
                &owner(),
                v1::PauseTreeRequest {
                    meta: meta(mission(ids::MISSION_LIVE), mission_revision),
                },
            )
            .await
            .expect("pause");
        assert_accepted(&paused);

        assert_eq!(
            rig.hibernator.wake(&rig.session).await.unwrap(),
            WakeOutcome::Fenced(ResumeFence::Paused)
        );
        let other = key(ids::AGENT_COORDINATOR, "acct-warm");
        let launch = spawn_fresh(&*rig.claude, &other).await;
        let (stored_key, stored) = (other.clone(), launch);
        store::write(&rig.daemon, move |tx| {
            store::create_warm(tx, &stored_key, &stored, 0)
        })
        .await
        .unwrap();
        assert_eq!(get(&rig.daemon, &other).await.state, HandleState::Warm);

        let runner = CountingRunner::default();
        assert_eq!(
            rig.hibernator
                .await_dispatchable(ids::AGENT_COORDINATOR)
                .await,
            DispatchGateDecision::Blocked(DispatchBlock::Paused)
        );
        rig.drain(&runner).await;
        assert!(runner.seen().is_empty());
        assert_eq!(rig.pending_outbox(), 1, "the Send stays queued");
        assert_eq!(resume_calls(&rig.claude), 0);
        assert_eq!(
            phase(&rig.receipt(&receipt.client_request_id).await),
            v1::ReceiptPhase::Accepted
        );
    }

    #[tokio::test]
    async fn send_to_hibernated_agent_resumes_once_then_dispatches_once() {
        let rig = SeededRig::hibernated("d1-resume-once").await;
        rig.send("wake me").await;
        assert_eq!(rig.pending_outbox(), 1);
        assert_eq!(
            resume_calls(&rig.claude),
            0,
            "accepting a Send does not wake"
        );

        let runner = CountingRunner::default();
        rig.drain(&runner).await;
        assert_eq!(resume_calls(&rig.claude), 1);
        assert_eq!(spawn_calls(&rig.claude), 1, "only the original warm spawn");
        assert_eq!(runner.seen().len(), 1);
        assert_eq!(runner.seen()[0].agent_id, ids::AGENT_COORDINATOR);
        assert_eq!(rig.pending_outbox(), 0);
        assert_eq!(
            get(&rig.daemon, &rig.session).await.state,
            HandleState::Warm
        );

        rig.drain(&runner).await;
        assert_eq!(runner.seen().len(), 1);
        assert_eq!(resume_calls(&rig.claude), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn eight_concurrent_dispatch_attempts_launch_one_native_session() {
        let rig = SeededRig::hibernated("d1-concurrent").await;
        for n in 0..8 {
            rig.steer(&format!("message {n}")).await;
        }
        assert_eq!(rig.pending_outbox(), 8);

        let gates: Vec<_> = (0..8)
            .map(|_| {
                let hibernator = rig.hibernator.clone();
                tokio::spawn(
                    async move { hibernator.await_dispatchable(ids::AGENT_COORDINATOR).await },
                )
            })
            .collect();
        for gate in gates {
            assert_eq!(gate.await.unwrap(), DispatchGateDecision::Ready);
        }
        assert_eq!(rig.claude.live_sessions(&rig.session), 1);
        assert_eq!(resume_calls(&rig.claude), 1);

        let runner = CountingRunner::default();
        rig.drain(&runner).await;
        assert_eq!(runner.seen().len(), 8);
        assert_eq!(rig.claude.live_sessions(&rig.session), 1);
        assert_eq!(resume_calls(&rig.claude), 1);
        assert_eq!(spawn_calls(&rig.claude), 1);
    }

    #[tokio::test]
    async fn recovery_hold_keeps_work_queued_and_never_spawns_or_dispatches() {
        let rig = SeededRig::hibernated("d1-recovery").await;
        let handle = get(&rig.daemon, &rig.session).await;
        let session = rig.session.clone();
        store::write(&rig.daemon, move |tx| {
            let resuming = store::reserve_resume(tx, &session, handle.fence(), false)?;
            store::hold_for_recovery(tx, &session, resuming.fence())?;
            Ok(())
        })
        .await
        .expect("enter recovery hold");
        assert_eq!(
            get(&rig.daemon, &rig.session).await.state,
            HandleState::RecoveryHold
        );
        let (spawns, resumes) = (spawn_calls(&rig.claude), resume_calls(&rig.claude));

        rig.send("held").await;
        let runner = CountingRunner::default();
        assert_eq!(
            rig.hibernator
                .await_dispatchable(ids::AGENT_COORDINATOR)
                .await,
            DispatchGateDecision::Blocked(DispatchBlock::RecoveryHold)
        );
        rig.drain(&runner).await;
        assert!(runner.seen().is_empty());
        assert_eq!(rig.pending_outbox(), 1);
        assert_eq!(
            (spawn_calls(&rig.claude), resume_calls(&rig.claude)),
            (spawns, resumes)
        );
        assert_eq!(
            get(&rig.daemon, &rig.session).await.state,
            HandleState::RecoveryHold
        );
    }

    #[tokio::test]
    async fn stopped_agent_is_never_relaunched_or_dispatched() {
        let rig = SeededRig::hibernated("d1-stopped").await;
        rig.send("before stop").await;
        let stopped = rig
            .daemon
            .submit(
                &owner(),
                v1::StopAgentRequest {
                    meta: meta(entity(ids::AGENT_COORDINATOR), 0),
                    turn_id: String::new(),
                },
            )
            .await
            .expect("stop");
        assert_accepted(&stopped);
        let (spawns, resumes) = (spawn_calls(&rig.claude), resume_calls(&rig.claude));

        let runner = CountingRunner::default();
        assert_eq!(
            rig.hibernator
                .await_dispatchable(ids::AGENT_COORDINATOR)
                .await,
            DispatchGateDecision::Blocked(DispatchBlock::Stopped)
        );
        rig.drain(&runner).await;
        assert!(runner.seen().is_empty());
        assert_eq!(
            (spawn_calls(&rig.claude), resume_calls(&rig.claude)),
            (spawns, resumes)
        );
        assert_eq!(rig.claude.live_sessions(&rig.session), 0);
        assert_eq!(
            get(&rig.daemon, &rig.session).await.state,
            HandleState::Hibernated
        );
    }

    #[tokio::test]
    async fn cold_send_keeps_its_receipt_and_command_identity_through_dispatch() {
        let rig = SeededRig::hibernated("d1-identity").await;
        let receipt = rig.send("identity").await;
        let command_id = receipt.client_request_id.clone();
        assert!(!command_id.is_empty());
        let before = rig.receipt(&command_id).await;
        assert_eq!(before.client_request_id, command_id);
        assert_eq!(phase(&before), v1::ReceiptPhase::Accepted);

        let runner = CountingRunner::default();
        rig.drain(&runner).await;
        let seen = runner.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].command_id, command_id);

        let after = rig.receipt(&command_id).await;
        assert_eq!(after.client_request_id, command_id);
        assert_eq!(after.target, before.target);
        assert_eq!(phase(&after), v1::ReceiptPhase::Completed);
    }

    /// Holds every `resume` until released, so a cold resume stays in flight across a drain.
    struct SlowResume {
        inner: Arc<FakeAdapter>,
        entered: tokio::sync::Notify,
        release: tokio::sync::Semaphore,
    }

    impl RuntimeAdapter for SlowResume {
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
                self.entered.notify_one();
                self.release.acquire().await.expect("release").forget();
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
            self.inner.terminate(launch)
        }
    }

    /// Records each dispatch with its agent's session state at the moment of dispatch.
    struct StateRunner {
        daemon: Arc<AkortDaemon>,
        seen: Mutex<Vec<(String, Vec<HandleState>)>>,
    }

    impl AgentRunner for StateRunner {
        fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
            Box::pin(async move {
                let agent = intent.agent_id.clone();
                let states = self
                    .daemon
                    .query_ledger(move |sql| Ok(store::list_for_agent(sql, &agent)))
                    .await
                    .expect("read")
                    .expect("handles")
                    .into_iter()
                    .map(|handle| handle.state)
                    .collect();
                self.seen
                    .lock()
                    .unwrap()
                    .push((intent.agent_id.clone(), states));
                Ok(DispatchAck::new(format!("ack-{}", intent.intent_key)))
            })
        }
    }

    async fn seed_pin(daemon: &AkortDaemon, agent_id: &str, account: &str) {
        let pinned = key(agent_id, account);
        store::write(daemon, move |tx| {
            store::put_live_pin(tx, &pinned);
            Ok(())
        })
        .await
        .expect("seed pin");
    }

    async fn enqueue_steer(daemon: &AkortDaemon, agent_id: &str) {
        let agent_id = agent_id.to_owned();
        store::write(daemon, move |tx| {
            let command_id = format!("cmd-{agent_id}");
            let payload = akort_daemon::mission::AgentOutboxPayload::Steer {
                agent_id: agent_id.clone(),
                thread_id: format!("thread-{agent_id}"),
                turn_id: format!("turn-{agent_id}-1"),
                turn_generation: 1,
                method: v1::SteerMethod::SendNow as i32,
                payload_text: "go".into(),
                promoted_item_id: None,
                command_id: command_id.clone(),
                actor: String::new(),
                device_id: String::new(),
                target_bytes: Vec::new(),
                result_ref_bytes: Vec::new(),
                revision: 0,
            };
            tx.enqueue(
                akort_daemon::mission::steer_intent_key(&agent_id, "", "", &command_id),
                akort_daemon::mission::OUTBOX_KIND_STEER,
                ("agents", &agent_id),
                serde_json::to_vec(&payload).expect("payload"),
            );
            Ok(())
        })
        .await
        .expect("enqueue steer");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_cold_resume_never_blocks_a_warm_agents_dispatch() {
        let rig = Rig::new("d1-head-of-line");
        let slow = Arc::new(SlowResume {
            inner: rig.claude.clone(),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Semaphore::new(0),
        });
        let hibernator = Arc::new(
            Hibernator::new(
                rig.daemon.clone(),
                rig.sampler.clone(),
                rig.clock.clone(),
                Arc::new(ExitedHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter("claude", slow.clone()),
        );
        let (a, b) = (key("agent-a", "acct"), key("agent-b", "acct"));
        for id in ["agent-a", "agent-b"] {
            seed_agent(&rig.daemon, id, v1::AgentState::Waiting).await;
            seed_pin(&rig.daemon, id, "acct").await;
        }
        rig.warm(&a, 0).await;
        rig.warm(&b, 0).await;
        hibernator.hibernate(&a).await.expect("hibernate a");
        enqueue_steer(&rig.daemon, "agent-a").await;
        enqueue_steer(&rig.daemon, "agent-b").await;

        let runner = StateRunner {
            daemon: rig.daemon.clone(),
            seen: Mutex::new(Vec::new()),
        };
        let gate: Arc<dyn DispatchGate> = hibernator.clone();
        let report = rig
            .daemon
            .drain_agent_outbox_gated(&runner, gate.clone())
            .await
            .expect("drain");
        slow.entered.notified().await;
        assert_eq!((report.claimed, report.retryable), (1, 1), "{report:?}");
        assert_eq!(
            runner.seen.lock().unwrap().clone(),
            vec![("agent-b".to_owned(), vec![HandleState::Warm])]
        );
        assert_eq!(get(&rig.daemon, &a).await.state, HandleState::Resuming);

        let again = rig
            .daemon
            .drain_agent_outbox_gated(&runner, gate.clone())
            .await
            .expect("drain while resuming");
        assert_eq!((again.claimed, again.retryable), (0, 1), "{again:?}");
        assert_eq!(
            resume_calls(&rig.claude),
            0,
            "the in-flight resume was joined, not restarted"
        );

        slow.release.add_permits(1);
        hibernator.join_resumes().await;
        assert_eq!(get(&rig.daemon, &a).await.state, HandleState::Warm);
        for _ in 0..2 {
            rig.daemon
                .drain_agent_outbox_gated(&runner, gate.clone())
                .await
                .expect("drain after warm");
        }
        assert_eq!(
            runner.seen.lock().unwrap().clone(),
            vec![
                ("agent-b".to_owned(), vec![HandleState::Warm]),
                ("agent-a".to_owned(), vec![HandleState::Warm]),
            ]
        );
        assert_eq!(resume_calls(&rig.claude), 1);
    }

    struct SignalRunner {
        seen: Mutex<Vec<String>>,
        dispatched: tokio::sync::Notify,
    }

    impl AgentRunner for SignalRunner {
        fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
            Box::pin(async move {
                self.seen.lock().unwrap().push(intent.agent_id.clone());
                self.dispatched.notify_one();
                Ok(DispatchAck::new(format!("ack-{}", intent.intent_key)))
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn warm_commit_notify_alone_wakes_the_outbox_worker() {
        let rig = Rig::new("d1-warm-notify");
        let slow = Arc::new(SlowResume {
            inner: rig.claude.clone(),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Semaphore::new(0),
        });
        let hibernator = Arc::new(
            Hibernator::new(
                rig.daemon.clone(),
                rig.sampler.clone(),
                rig.clock.clone(),
                Arc::new(ExitedHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter("claude", slow.clone()),
        );
        let a = key("agent-a", "acct");
        seed_agent(&rig.daemon, "agent-a", v1::AgentState::Waiting).await;
        seed_pin(&rig.daemon, "agent-a", "acct").await;
        rig.warm(&a, 0).await;
        hibernator.hibernate(&a).await.expect("hibernate a");
        enqueue_steer(&rig.daemon, "agent-a").await;

        let runner = Arc::new(SignalRunner {
            seen: Mutex::new(Vec::new()),
            dispatched: tokio::sync::Notify::new(),
        });
        let hour = std::time::Duration::from_secs(3600);
        let worker = rig
            .daemon
            .spawn_gated_agent_outbox_worker(
                runner.clone(),
                hibernator.clone(),
                akort_daemon::mission::OutboxRetry {
                    initial: hour,
                    max: hour,
                },
            )
            .expect("worker");
        slow.entered.notified().await;
        assert!(runner.seen.lock().unwrap().is_empty());
        assert_eq!(get(&rig.daemon, &a).await.state, HandleState::Resuming);

        slow.release.add_permits(1);
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            runner.dispatched.notified(),
        )
        .await
        .expect("only the warm-commit notify can wake a worker backed off for an hour");
        hibernator.join_resumes().await;
        worker.abort();
        let _ = worker.await;
        assert_eq!(
            runner.seen.lock().unwrap().clone(),
            vec!["agent-a".to_owned()]
        );
        assert_eq!(resume_calls(&rig.claude), 1);
    }

    #[tokio::test]
    async fn stop_between_intent_and_claim_is_never_claimed_even_behind_an_open_gate() {
        let rig = SeededRig::hibernated("d1-stop-claim").await;
        rig.hibernator.wake(&rig.session).await.expect("wake");
        rig.steer("before stop").await;
        rig.stop_coordinator().await;
        let runner = CountingRunner::default();
        let report = rig.daemon.drain_agent_outbox(&runner).await.expect("drain");
        assert!(runner.seen().is_empty(), "{:?}", runner.seen());
        assert_eq!(report.claimed, 0, "{report:?}");
        assert_eq!(rig.pending_outbox(), 1);
    }

    /// Stops the agent from inside its first dispatch, between the later intents' claim and their dispatch.
    struct StopOnFirstDispatch {
        daemon: Arc<AkortDaemon>,
        seen: Mutex<Vec<AgentDispatch>>,
    }

    impl AgentRunner for StopOnFirstDispatch {
        fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
            Box::pin(async move {
                let ack = DispatchAck::new(format!("ack-{}", intent.intent_key));
                let first = {
                    let mut seen = self.seen.lock().unwrap();
                    seen.push(intent);
                    seen.len() == 1
                };
                if first {
                    let stopped = self
                        .daemon
                        .submit(
                            &owner(),
                            v1::StopAgentRequest {
                                meta: meta(entity(ids::AGENT_COORDINATOR), 0),
                                turn_id: String::new(),
                            },
                        )
                        .await
                        .expect("stop");
                    assert_accepted(&stopped);
                }
                Ok(ack)
            })
        }
    }

    #[tokio::test]
    async fn fence_moving_between_claim_and_dispatch_is_never_dispatched() {
        let rig = SeededRig::hibernated("d1-revalidate").await;
        rig.hibernator.wake(&rig.session).await.expect("wake");
        rig.steer("first").await;
        rig.steer("second").await;
        let runner = StopOnFirstDispatch {
            daemon: rig.daemon.clone(),
            seen: Mutex::new(Vec::new()),
        };
        let report = rig
            .daemon
            .drain_agent_outbox_gated(&runner, rig.hibernator.clone())
            .await
            .expect("drain");
        assert_eq!(runner.seen.lock().unwrap().len(), 1);
        assert_eq!(
            (report.claimed, report.settled, report.retryable),
            (2, 1, 1),
            "{report:?}"
        );
        assert_eq!(
            rig.pending_outbox(),
            1,
            "the revalidated intent is requeued, not dispatched"
        );
    }

    #[tokio::test]
    async fn send_to_a_cold_agent_starts_no_turn_until_its_warm_dispatch() {
        let rig = SeededRig::hibernated("d1-cold-send").await;
        let before = rig.coordinator();
        assert_eq!(before.0, Some(v1::AgentState::Waiting as i32));
        rig.send("cold hello").await;
        assert_eq!(rig.coordinator(), before, "accepting a Send starts no turn");

        let runner = CountingRunner::default();
        rig.daemon
            .drain_agent_outbox_gated(&runner, rig.hibernator.clone())
            .await
            .expect("drain");
        assert!(runner.seen().is_empty());
        assert_eq!(
            rig.coordinator(),
            before,
            "a cold claim attempt starts no turn"
        );
        rig.hibernator.join_resumes().await;
        assert_eq!(
            get(&rig.daemon, &rig.session).await.state,
            HandleState::Warm
        );
        assert_eq!(rig.coordinator(), before, "warming alone starts no turn");

        rig.daemon
            .drain_agent_outbox_gated(&runner, rig.hibernator.clone())
            .await
            .expect("drain warm");
        let seen = runner.seen();
        assert_eq!(seen.len(), 1);
        assert!(matches!(
            &seen[0].action,
            akort_daemon::mission::AgentDispatchAction::Send { payload_text } if payload_text == "cold hello"
        ));
        let after = rig.coordinator();
        assert_eq!(after.0, Some(v1::AgentState::Running as i32));
        assert_eq!(after.1.as_deref(), Some(seen[0].turn_id.as_str()));
        assert_ne!(after.1, before.1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn committed_send_alone_wakes_an_idle_outbox_worker() {
        let rig = SeededRig::hibernated("d1-send-notify").await;
        rig.hibernator.wake(&rig.session).await.expect("wake");
        enqueue_steer(&rig.daemon, "agent-b").await;
        let runner = Arc::new(SignalRunner {
            seen: Mutex::new(Vec::new()),
            dispatched: tokio::sync::Notify::new(),
        });
        let hour = std::time::Duration::from_secs(3600);
        let worker = rig
            .daemon
            .spawn_gated_agent_outbox_worker(
                runner.clone(),
                rig.hibernator.clone(),
                akort_daemon::mission::OutboxRetry {
                    initial: hour,
                    max: hour,
                },
            )
            .expect("worker");
        let bound = std::time::Duration::from_secs(10);
        tokio::time::timeout(bound, runner.dispatched.notified())
            .await
            .expect("first drain");
        rig.send("wake the worker").await;
        tokio::time::timeout(bound, runner.dispatched.notified())
            .await
            .expect("only the Send commit's notify can wake a worker backed off for an hour");
        worker.abort();
        let _ = worker.await;
        assert_eq!(
            runner.seen.lock().unwrap().clone(),
            vec!["agent-b".to_owned(), ids::AGENT_COORDINATOR.to_owned()]
        );
    }

    impl SeededRig {
        /// A crash after claim: the Send row is `claimed` with no runtime acknowledgment.
        async fn crash_send_claims(&self) {
            store::write(&self.daemon, |tx| {
                tx.sql.execute(
                    "UPDATE outbox SET state = 'claimed', claim_generation = claim_generation + 1 WHERE kind = ?1 AND state = 'pending'",
                    [akort_daemon::mission::OUTBOX_KIND_SEND],
                )?;
                Ok(())
            })
            .await
            .expect("crash claim");
        }

        fn unsettled_sends(&self) -> i64 {
            common::count(
                &self.daemon,
                "SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND state != 'done'",
            )
        }

        fn has_marker(&self, label: &str) -> bool {
            let rows = self.daemon.transcript_rows(ids::THREAD_COORDINATOR);
            rows.expect("rows").iter().any(|item| {
                matches!(&item.body, Some(v1::transcript_item::Body::Marker(m)) if m.label == label)
            })
        }

        async fn assert_closed_unknown(&self, receipt: &v1::Receipt, cause: &str) {
            assert_eq!(self.unsettled_sends(), 0);
            let settled = self.receipt(&receipt.client_request_id).await;
            assert_eq!(phase(&settled), v1::ReceiptPhase::Failed);
            assert_eq!(
                settled.issue.and_then(|issue| issue.code),
                Some(v1::IssueCode::OwnershipUncertain as i32)
            );
            assert!(self.has_marker(&format!("send_outcome_unknown:{cause}")));
        }

        /// The Owner's ResumeAgent, which closes the coordinator's Sends held for an unknowable outcome.
        async fn owner_close(&self) {
            let receipt = self
                .daemon
                .submit(
                    &owner(),
                    v1::ResumeAgentRequest {
                        meta: meta(entity(ids::AGENT_COORDINATOR), 0),
                        ..Default::default()
                    },
                )
                .await
                .expect("owner close");
            assert_accepted(&receipt);
        }

        async fn set_coordinator_waiting(&self) {
            store::write(&self.daemon, |tx| {
                let mut agent = tx
                    .get::<v1::Agent>(ids::AGENT_COORDINATOR)
                    .cloned()
                    .expect("coordinator");
                agent.state = Some(v1::AgentState::Waiting as i32);
                tx.put(agent);
                Ok(())
            })
            .await
            .expect("turn ended");
        }
    }

    #[tokio::test]
    async fn stop_closes_a_stuck_send_claim_and_the_next_send_succeeds() {
        let rig = SeededRig::hibernated("d1-stop-send").await;
        rig.hibernator.wake(&rig.session).await.expect("wake");
        let receipt = rig.send("stuck").await;
        rig.crash_send_claims().await;
        rig.stop_coordinator().await;
        rig.assert_closed_unknown(&receipt, "stop").await;
        rig.send("after stop").await;
        assert_eq!(rig.unsettled_sends(), 1);
    }

    #[tokio::test]
    async fn restart_closes_a_stuck_send_claim_and_the_next_send_succeeds() {
        let rig = SeededRig::hibernated("d1-restart-send").await;
        rig.hibernator.wake(&rig.session).await.expect("wake");
        let receipt = rig.send("stuck").await;
        rig.crash_send_claims().await;
        let restarted = rig
            .daemon
            .submit(
                &owner(),
                v1::RestartAgentRequest {
                    meta: meta(entity(ids::AGENT_COORDINATOR), 0),
                    context_policy: Some(v1::ContextPolicy::Keep as i32),
                },
            )
            .await
            .expect("restart");
        assert_accepted(&restarted);
        rig.assert_closed_unknown(&receipt, "restart").await;
        rig.set_coordinator_waiting().await;
        rig.send("after restart").await;
        assert_eq!(rig.unsettled_sends(), 1);
    }

    #[tokio::test]
    async fn reconcile_holds_an_unknowable_send_until_the_owner_closes_it_and_the_next_send_succeeds()
     {
        let rig = SeededRig::hibernated("d1-reconcile-send").await;
        rig.hibernator.wake(&rig.session).await.expect("wake");
        let receipt = rig.send("stuck").await;
        rig.crash_send_claims().await;
        let runner = CountingRunner::default();
        let report = rig
            .daemon
            .drain_agent_outbox_gated(&runner, rig.hibernator.clone())
            .await
            .expect("drain");
        assert!(
            runner.seen().is_empty(),
            "an unknown Send is never re-dispatched"
        );
        assert_eq!(report.uncertain, 1, "{report:?}");
        rig.daemon
            .drain_agent_outbox_gated(&runner, rig.hibernator.clone())
            .await
            .expect("drain");
        assert_eq!(rig.daemon.uncertain_outbox_intents().len(), 1, "still held");
        assert_eq!(rig.unsettled_sends(), 1);
        rig.owner_close().await;
        assert!(rig.daemon.uncertain_outbox_intents().is_empty());
        rig.assert_closed_unknown(&receipt, "owner").await;
        rig.send("after reconcile").await;
        assert_eq!(rig.unsettled_sends(), 1);
    }
    type DispatchScript = Box<dyn Fn(&AgentDispatch) -> Result<(), DispatchError> + Send + Sync>;

    /// A runner whose dispatch outcome and reconcile answer are scripted per test.
    struct ScriptedRunner {
        seen: Mutex<Vec<AgentDispatch>>,
        outcome: DispatchScript,
        reconcile: Mutex<Option<akort_daemon::ReconcileOutcome>>,
    }

    impl ScriptedRunner {
        fn new(outcome: DispatchScript) -> Self {
            Self {
                seen: Mutex::new(Vec::new()),
                outcome,
                reconcile: Mutex::new(None),
            }
        }

        fn seen(&self) -> Vec<AgentDispatch> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl AgentRunner for ScriptedRunner {
        fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
            Box::pin(async move {
                let ack = DispatchAck::new(format!("ack-{}", intent.intent_key));
                let outcome = (self.outcome)(&intent);
                self.seen.lock().unwrap().push(intent);
                outcome.map(|()| ack)
            })
        }

        fn reconcile(
            &self,
            _intent_key: &str,
        ) -> Io<'_, Result<akort_daemon::ReconcileOutcome, DispatchError>> {
            let answer = self.reconcile.lock().unwrap().clone();
            Box::pin(async move {
                Ok(answer.unwrap_or(akort_daemon::ReconcileOutcome::Uncertain(
                    "reconciliation unsupported".into(),
                )))
            })
        }
    }

    impl SeededRig {
        async fn warm(label: &str) -> Self {
            let rig = Self::hibernated(label).await;
            rig.hibernator.wake(&rig.session).await.expect("wake");
            rig
        }

        async fn drain_with(
            &self,
            runner: &dyn AgentRunner,
        ) -> akort_daemon::mission::AgentOutboxReport {
            self.daemon
                .drain_agent_outbox_gated(runner, self.hibernator.clone())
                .await
                .expect("drain")
        }

        async fn set_coordinator_state(&self, state: v1::AgentState) {
            store::write(&self.daemon, move |tx| {
                let mut agent = tx
                    .get::<v1::Agent>(ids::AGENT_COORDINATOR)
                    .cloned()
                    .expect("coordinator");
                agent.state = Some(state as i32);
                tx.put(agent);
                Ok(())
            })
            .await
            .expect("set state");
        }

        async fn issue_of(&self, receipt: &v1::Receipt) -> (v1::ReceiptPhase, Option<i32>) {
            let settled = self.receipt(&receipt.client_request_id).await;
            (phase(&settled), settled.issue.and_then(|issue| issue.code))
        }
    }

    #[tokio::test]
    async fn stop_on_a_done_agent_voids_its_queued_send_before_returning() {
        let rig = SeededRig::warm("d1-done-stop").await;
        rig.set_coordinator_state(v1::AgentState::Done).await;
        let receipt = rig.send("to a done agent").await;
        rig.stop_coordinator().await;
        assert_eq!(rig.unsettled_sends(), 0);
        assert_eq!(
            rig.issue_of(&receipt).await,
            (
                v1::ReceiptPhase::Failed,
                Some(v1::IssueCode::StaleTurn as i32)
            )
        );
        assert!(rig.has_marker("send_cancelled:stop"));
        let runner = CountingRunner::default();
        rig.drain(&runner).await;
        assert!(
            runner.seen().is_empty(),
            "a voided Send never starts a turn"
        );
    }

    #[tokio::test]
    async fn steer_queued_during_an_unacked_send_is_stale_once_the_send_turn_starts() {
        let rig = SeededRig::warm("d1-stale-steer").await;
        rig.send("new turn").await;
        let steer = rig.steer("for the old turn").await;
        let runner = ScriptedRunner::new(Box::new(|_| Ok(())));
        rig.drain_with(&runner).await;
        let report = rig.drain_with(&runner).await;
        let seen = runner.seen();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(matches!(
            seen[0].action,
            akort_daemon::mission::AgentDispatchAction::Send { .. }
        ));
        assert_eq!(report.failed, 1, "{report:?}");
        assert_eq!(
            rig.issue_of(&steer).await,
            (
                v1::ReceiptPhase::Failed,
                Some(v1::IssueCode::StaleTurn as i32)
            )
        );
        assert_eq!(rig.pending_outbox(), 0);
    }

    #[tokio::test]
    async fn late_send_ack_after_the_turn_moved_starts_no_turn() {
        let rig = SeededRig::warm("d1-late-ack").await;
        let before = rig.coordinator();
        let send = rig.send("ambiguous").await;
        let runner = ScriptedRunner::new(Box::new(|intent| match intent.action {
            akort_daemon::mission::AgentDispatchAction::Send { .. } => {
                Err(DispatchError::Transient("response timed out".into()))
            }
            _ => Ok(()),
        }));
        rig.drain_with(&runner).await;
        // A Steer no longer moves the turn at enqueue (D2a); move it as a begun SafeRestart would.
        rig.daemon
            .host(|tx| {
                let meta = tx
                    .internal()
                    .agents
                    .get_mut(ids::AGENT_COORDINATOR)
                    .unwrap();
                meta.turn_generation += 1;
                Ok(())
            })
            .await
            .expect("host")
            .expect("move the turn");
        *runner.reconcile.lock().unwrap() = Some(akort_daemon::ReconcileOutcome::Confirmed(
            DispatchAck::new("late-ack"),
        ));
        rig.drain_with(&runner).await;
        assert_eq!(
            rig.coordinator(),
            before,
            "a late ack for a moved turn advances nothing"
        );
        assert_eq!(
            rig.issue_of(&send).await,
            (
                v1::ReceiptPhase::Failed,
                Some(v1::IssueCode::OwnershipUncertain as i32)
            )
        );
        assert!(rig.has_marker("send_outcome_unknown:stale"));
    }

    #[tokio::test]
    async fn ambiguous_transient_send_is_reconciled_never_redispatched() {
        let rig = SeededRig::warm("d1-transient-send").await;
        let send = rig.send("maybe accepted").await;
        let runner = ScriptedRunner::new(Box::new(|_| {
            Err(DispatchError::Transient("response timed out".into()))
        }));
        rig.drain_with(&runner).await;
        assert_eq!(
            rig.pending_outbox(),
            0,
            "an ambiguous Send never goes back to pending"
        );
        assert_eq!(rig.unsettled_sends(), 1);
        rig.drain_with(&runner).await;
        rig.drain_with(&runner).await;
        assert_eq!(runner.seen().len(), 1, "dispatched exactly once");
        assert_eq!(rig.unsettled_sends(), 1, "held for the Owner across drains");
        rig.owner_close().await;
        rig.assert_closed_unknown(&send, "owner").await;
    }

    #[tokio::test]
    async fn not_executed_send_fails_at_once_and_the_next_send_is_accepted() {
        let rig = SeededRig::warm("d1-not-executed").await;
        let send = rig.send("no runtime").await;
        let runner = ScriptedRunner::new(Box::new(|_| {
            Err(DispatchError::NotExecuted(
                "provider runtime not wired".into(),
            ))
        }));
        let report = rig.drain_with(&runner).await;
        assert_eq!(report.failed, 1, "{report:?}");
        let settled = rig.receipt(&send.client_request_id).await;
        assert_eq!(phase(&settled), v1::ReceiptPhase::Failed);
        let failure = settled.issue.expect("issue");
        assert_eq!(failure.code, Some(v1::IssueCode::ProviderFailure as i32));
        assert_eq!(
            failure.provider.map(|p| p.reason_code).as_deref(),
            Some("provider runtime not wired")
        );
        assert_eq!(rig.coordinator().0, Some(v1::AgentState::Waiting as i32));
        assert_eq!(rig.unsettled_sends(), 0);
        rig.send("next").await;
    }

    #[tokio::test]
    async fn legacy_intent_without_a_recorded_fence_is_unbound_and_still_dispatches() {
        let rig = SeededRig::warm("d1-legacy-unbound").await;
        enqueue_steer(&rig.daemon, ids::AGENT_COORDINATOR).await;
        let restarted = rig
            .daemon
            .submit(
                &owner(),
                v1::RestartAgentRequest {
                    meta: meta(entity(ids::AGENT_COORDINATOR), 0),
                    context_policy: Some(v1::ContextPolicy::Keep as i32),
                },
            )
            .await
            .expect("restart moves the turn");
        assert_accepted(&restarted);
        let runner = CountingRunner::default();
        let report = rig.drain_with(&runner).await;
        let actions: Vec<_> = runner.seen().into_iter().map(|d| d.action).collect();
        assert_eq!(report.failed, 0, "{report:?}");
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, akort_daemon::mission::AgentDispatchAction::Steer { .. })),
            "the pre-upgrade Steer is not settled stale: {actions:?}"
        );
    }

    #[tokio::test]
    async fn closed_admission_leaves_pending_work_unclaimed() {
        let rig = SeededRig::warm("d1-admission").await;
        rig.steer("during shutdown").await;
        rig.hibernator.close_admission();
        let runner = CountingRunner::default();
        let report = rig.drain_with(&runner).await;
        assert_eq!(report.claimed, 0, "{report:?}");
        assert!(runner.seen().is_empty());
        assert_eq!(rig.pending_outbox(), 1);
    }
}

// ---- Round 3: the gate is an invariant of every launch, scoped to the live pin ----
mod launch_fences {
    use std::sync::Arc;
    use std::time::Duration;

    use akort_daemon::harness::hibernation::{
        DispatchBlock, DispatchGate, DispatchGateDecision, DispatchPoll, Hibernator, Reconciled,
        ResumeStep, WakeOutcome, write_checkpoint,
    };
    use akort_daemon::harness::session_store::{
        self as store, DispatchCheck, HandleState, LaunchMarker, TurnFence,
    };
    use tokio::sync::Notify;

    use super::*;

    async fn stop_agent(daemon: &AkortDaemon, agent: &str) {
        seed_agent(daemon, agent, v1::AgentState::Stopped).await;
    }

    fn hooked(rig: &Rig, hook: Arc<dyn Fn(ResumeStep) + Send + Sync>) -> Arc<Hibernator> {
        Arc::new(
            Hibernator::new(
                rig.daemon.clone(),
                rig.sampler.clone(),
                rig.clock.clone(),
                Arc::new(ExitedHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter("claude", rig.claude.clone())
            .with_resume_hook(hook),
        )
    }

    /// Runs `write` to completion from inside the synchronous resume hook.
    fn block_on_write(
        daemon: Arc<AkortDaemon>,
        agent: &'static str,
        stop: bool,
        repin: Option<SessionKey>,
    ) {
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async move {
                if stop {
                    stop_agent(&daemon, agent).await;
                }
                if let Some(key) = repin {
                    store::write(&daemon, move |tx| {
                        store::put_live_pin(tx, &key);
                        Ok(())
                    })
                    .await
                    .unwrap();
                }
            });
        });
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_between_reservation_and_spawning_launches_nothing() {
        let rig = Rig::new("r3-stop-race");
        let session = key("a1", "acct");
        seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
        rig.warm(&session, 0).await;
        rig.hibernator.hibernate(&session).await.unwrap();

        let daemon = rig.daemon.clone();
        let hibernator = hooked(
            &rig,
            Arc::new(move |step| {
                if step == ResumeStep::Reserved {
                    block_on_write(daemon.clone(), "a1", true, None);
                }
            }),
        );
        assert_eq!(
            hibernator.wake(&session).await,
            Ok(WakeOutcome::Fenced(store::ResumeFence::Stopped))
        );
        let handle = get(&rig.daemon, &session).await;
        assert_eq!(
            (handle.state, handle.launch_marker, handle.resume_attempt_id),
            (HandleState::Hibernated, LaunchMarker::Idle, None)
        );
        assert_eq!(resume_calls(&rig.claude), 0, "Stop beat the launch");
        assert_eq!(spawn_calls(&rig.claude), 1, "only the original warm spawn");
        assert_eq!(rig.claude.live_sessions(&session), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_between_resume_refusal_and_fallback_spawn_launches_nothing() {
        let rig = Rig::new("r3-unsupported-stop");
        let session = key("a1", "acct");
        seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
        rig.warm(&session, 0).await;
        rig.hibernator.hibernate(&session).await.unwrap();
        rig.claude
            .fail_next_launch(PoolError::ResumeUnsupported("no loadSession".into()));

        let daemon = rig.daemon.clone();
        let hibernator = hooked(
            &rig,
            Arc::new(move |step| {
                if step == ResumeStep::Spawning {
                    block_on_write(daemon.clone(), "a1", true, None);
                }
            }),
        );
        assert_eq!(
            hibernator.wake(&session).await,
            Ok(WakeOutcome::Fenced(store::ResumeFence::Stopped))
        );
        assert_eq!(resume_calls(&rig.claude), 1, "native resume was refused");
        assert_eq!(spawn_calls(&rig.claude), 1, "no fallback spawn after Stop");
        assert_eq!(rig.claude.live_sessions(&session), 0);
        let handle = get(&rig.daemon, &session).await;
        assert_eq!(
            (handle.state, handle.launch_marker),
            (HandleState::Hibernated, LaunchMarker::Idle)
        );
        assert!(
            handle.external_session_id.is_some(),
            "a fenced fallback keeps the native session for a later resume"
        );
    }

    /// Resumes into a launch that names `other` with a foreign bind token.
    struct Misreports {
        inner: Arc<FakeAdapter>,
        other: SessionLaunch,
    }

    impl RuntimeAdapter for Misreports {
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
            _key: &'a SessionKey,
            _spec: &'a LaunchSpec,
            _external_session_id: &'a str,
            _binding: &'a SessionBinding,
        ) -> Io<'a, Result<SessionLaunch, PoolError>> {
            Box::pin(async move { Ok(self.other.clone()) })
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
            self.inner.terminate(launch)
        }
    }

    #[tokio::test]
    async fn a_rejected_launch_naming_another_live_session_leaves_it_untouched() {
        let rig = Rig::new("r3-rejected-launch");
        let (session, bystander) = (key("a1", "acct"), key("a2", "acct"));
        seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
        rig.warm(&session, 0).await;
        rig.hibernator.hibernate(&session).await.unwrap();
        let other = spawn_fresh(&*rig.claude, &bystander).await;

        let misreports = Arc::new(Misreports {
            inner: rig.claude.clone(),
            other: other.clone(),
        });
        let hibernator = Hibernator::new(
            rig.daemon.clone(),
            rig.sampler.clone(),
            rig.clock.clone(),
            Arc::new(ExitedHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter("claude", misreports);
        assert!(matches!(
            hibernator.wake(&session).await,
            Err(HibernationError::Pool(PoolError::BindingMismatch(_)))
        ));
        assert_eq!(
            rig.claude.live_sessions(&bystander),
            1,
            "bystander untouched"
        );
        assert!(
            rig.claude.calls().iter().all(
                |call| !matches!(call, FakeCall::Terminate(id) if *id == other.external_session_id)
            ),
            "{:?}",
            rig.claude.calls()
        );
        let held = get(&rig.daemon, &session).await;
        assert_eq!(held.state, HandleState::RecoveryHold);
        assert_ne!(held.external_session_id, Some(other.external_session_id));
        let process_id = store::session_process_id(&session);
        let recorded = rig
            .daemon
            .read(|s| s.get::<v1::OwnedProcess>(&process_id).cloned());
        assert_ne!(
            recorded.map(|p| p.pid),
            other.pid,
            "no foreign identity recorded"
        );
    }

    /// A fresh launch with `stop` committed while the spawn is in flight; returns the delivery verdict for the pre-launch claim.
    async fn deliver_after_fresh_launch(label: &str, stop: bool) -> Result<(), DispatchBlock> {
        let rig = Rig::new(label);
        let session = key("a1", "acct");
        seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
        rig.pin(&session).await;
        let auth = match store::write(&rig.daemon, |tx| Ok(store::check_dispatch(tx, "a1")))
            .await
            .unwrap()
        {
            store::DispatchCheck::Authorized(auth) => auth,
            other => panic!("{other:?}"),
        };
        let turn = TurnFence {
            turn_gen: auth.turn_gen,
            pin_gen: auth.pin_gen,
        };
        let daemon = rig.daemon.clone();
        let hibernator = hooked(
            &rig,
            Arc::new(move |step| {
                if stop && step == ResumeStep::Spawning {
                    block_on_write(daemon.clone(), "a1", true, None);
                }
            }),
        );
        let Ok(WakeOutcome::Resumed {
            launch,
            session_gen,
        }) = hibernator.launch_fresh(&session, turn).await
        else {
            panic!("the spawn was already authorized");
        };
        hibernator
            .revalidate_delivery(&auth, &session, session_gen, &launch)
            .await
    }

    #[tokio::test]
    async fn a_permanent_resume_refusal_parks_the_gate_until_the_turn_moves() {
        let rig = Rig::new("r3-refused-gate");
        let session = key("a1", "acct");
        seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
        rig.warm(&session, 0).await;
        rig.hibernator.hibernate(&session).await.unwrap();
        rig.claude
            .fail_next_launch(PoolError::LaunchRefused("ENOENT: claude".into()));

        let gate = rig.hibernator.clone();
        assert_eq!(
            gate.clone().poll_dispatchable("a1".into()).await,
            DispatchPoll::Pending
        );
        rig.hibernator.join_resumes().await;
        assert_eq!(
            get(&rig.daemon, &session).await.state,
            HandleState::Hibernated
        );
        let refused = DispatchBlock::ResumeRefused {
            reason: PoolError::LaunchRefused("ENOENT: claude".into()).to_string(),
        };
        for _ in 0..3 {
            assert_eq!(
                gate.clone().poll_dispatchable("a1".into()).await,
                DispatchPoll::Blocked(refused.clone())
            );
        }
        assert_eq!(
            gate.await_dispatchable("a1").await,
            DispatchGateDecision::Blocked(refused)
        );
        rig.hibernator.join_resumes().await;
        assert_eq!(
            resume_calls(&rig.claude),
            1,
            "a parked refusal never re-wakes"
        );

        store::write(&rig.daemon, |tx| {
            tx.internal()
                .agents
                .entry("a1".into())
                .or_default()
                .turn_generation += 1;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            rig.hibernator.clone().poll_dispatchable("a1".into()).await,
            DispatchPoll::Pending,
            "a new turn retries the resume"
        );
        rig.hibernator.join_resumes().await;
        assert_eq!(resume_calls(&rig.claude), 2);
        assert_eq!(get(&rig.daemon, &session).await.state, HandleState::Warm);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_supervised_fresh_launch_still_completes_under_drain() {
        let rig = Rig::new("r3-supervised-fresh");
        let session = key("a1", "acct");
        seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
        rig.pin(&session).await;
        let turn = store::write(&rig.daemon, |tx| Ok(store::turn_fence(tx, "a1")))
            .await
            .unwrap();
        let (reached, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let (hook_reached, hook_release) = (reached.clone(), release.clone());
        let hibernator = hooked(
            &rig,
            Arc::new(move |step| {
                if step == ResumeStep::Spawning {
                    hook_reached.notify_one();
                    let release = hook_release.clone();
                    tokio::task::block_in_place(|| {
                        tokio::runtime::Handle::current().block_on(release.notified())
                    });
                }
            }),
        );
        let launch = hibernator.launch_fresh_supervised(session.clone(), turn);
        reached.notified().await;
        drop(launch);
        assert_eq!(
            hibernator
                .launch_fresh_supervised(session.clone(), turn)
                .await,
            Ok(WakeOutcome::Superseded(DispatchBlock::FenceMoved)),
            "one supervised launch per key"
        );
        release.notify_one();
        let far = tokio::time::Instant::now() + Duration::from_secs(30);
        hibernator.drain(far, far).await;
        let handle = get(&rig.daemon, &session).await;
        assert_eq!(
            (handle.state, handle.launch_marker),
            (HandleState::Warm, LaunchMarker::Running)
        );
        assert_eq!(rig.claude.live_sessions(&session), 1);
        assert!(matches!(
            hibernator.launch_fresh_supervised(session, turn).await,
            Err(HibernationError::ShuttingDown)
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_committed_during_a_fresh_spawn_refuses_delivery() {
        assert_eq!(
            deliver_after_fresh_launch("r3-deliver-ok", false).await,
            Ok(())
        );
        assert_eq!(
            deliver_after_fresh_launch("r3-deliver-stop", true).await,
            Err(DispatchBlock::Stopped)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pin_rollover_between_reservation_and_spawning_launches_nothing() {
        let rig = Rig::new("r3-repin-race");
        let (old, new) = (key("a1", "acct-a"), key("a1", "acct-b"));
        seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
        rig.warm(&old, 0).await;
        rig.hibernator.hibernate(&old).await.unwrap();

        let daemon = rig.daemon.clone();
        let hibernator = hooked(
            &rig,
            Arc::new(move |step| {
                if step == ResumeStep::Reserved {
                    block_on_write(daemon.clone(), "a1", false, Some(new.clone()));
                }
            }),
        );
        assert_eq!(
            hibernator.wake(&old).await,
            Ok(WakeOutcome::Superseded(DispatchBlock::FenceMoved))
        );
        assert_eq!(get(&rig.daemon, &old).await.state, HandleState::Hibernated);
        assert_eq!(resume_calls(&rig.claude), 0);
    }

    #[tokio::test]
    async fn account_rollover_gates_and_resumes_only_the_live_pin_session() {
        let rig = Rig::new("r3-rollover");
        let (old, live) = (key("a1", "acct-a"), key("a1", "acct-b"));
        seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
        rig.warm(&old, 0).await;
        rig.hibernator.hibernate(&old).await.unwrap();
        rig.warm(&live, 0).await;

        let mut held = get(&rig.daemon, &old).await;
        held.state = HandleState::RecoveryHold;
        store::write(&rig.daemon, move |tx| store::put_handle(tx, &held))
            .await
            .unwrap();
        let checked = store::write(&rig.daemon, |tx| Ok(store::check_dispatch(tx, "a1")))
            .await
            .unwrap();
        assert!(
            matches!(&checked, DispatchCheck::Authorized(auth) if auth.key.as_ref() == Some(&live)),
            "{checked:?}"
        );
        assert_eq!(
            rig.hibernator.clone().poll_dispatchable("a1".into()).await,
            DispatchPoll::Ready,
            "an old account's recovery_hold never blocks the live account"
        );
        assert_eq!(
            rig.hibernator.await_dispatchable("a1").await,
            DispatchGateDecision::Ready
        );

        let mut hibernated = get(&rig.daemon, &old).await;
        hibernated.state = HandleState::Hibernated;
        store::write(&rig.daemon, move |tx| store::put_handle(tx, &hibernated))
            .await
            .unwrap();
        rig.hibernator.hibernate(&live).await.unwrap();
        assert_eq!(
            rig.hibernator.clone().poll_dispatchable("a1".into()).await,
            DispatchPoll::Pending
        );
        rig.hibernator.join_resumes().await;
        let resumed: Vec<SessionKey> = rig
            .claude
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                FakeCall::Resume { key, .. } => Some(key),
                _ => None,
            })
            .collect();
        assert_eq!(
            resumed,
            vec![live.clone()],
            "one dispatch resumes one session"
        );
        assert_eq!(get(&rig.daemon, &old).await.state, HandleState::Hibernated);
        assert_eq!(get(&rig.daemon, &live).await.state, HandleState::Warm);
    }

    #[tokio::test]
    async fn revalidate_rejects_any_move_after_the_claim() {
        let rig = Rig::new("r3-revalidate");
        let session = key("a1", "acct");
        seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
        rig.warm(&session, 0).await;
        let auth = match store::write(&rig.daemon, |tx| Ok(store::check_dispatch(tx, "a1")))
            .await
            .unwrap()
        {
            DispatchCheck::Authorized(auth) => auth,
            other => panic!("{other:?}"),
        };
        let a = auth.clone();
        assert_eq!(
            store::write(&rig.daemon, move |tx| Ok(store::revalidate_dispatch(
                tx, &a
            )))
            .await
            .unwrap(),
            Ok(())
        );
        rig.pin(&session).await;
        let a = auth.clone();
        assert_eq!(
            store::write(&rig.daemon, move |tx| Ok(store::revalidate_dispatch(
                tx, &a
            )))
            .await
            .unwrap(),
            Err(DispatchBlock::FenceMoved)
        );
        stop_agent(&rig.daemon, "a1").await;
        assert_eq!(
            store::write(&rig.daemon, move |tx| Ok(store::revalidate_dispatch(
                tx, &auth
            )))
            .await
            .unwrap(),
            Err(DispatchBlock::Stopped)
        );
    }

    struct UnknownHost;
    impl ProcessHost for UnknownHost {
        fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
            Liveness::Unknown
        }
    }

    /// A held session with a valid checkpoint, a recorded process and one claimed effect.
    async fn held(daemon: &AkortDaemon, session: &SessionKey) {
        let row = SessionHandle {
            key: session.clone(),
            external_session_id: Some("ext".into()),
            state: HandleState::RecoveryHold,
            process_gen: 2,
            session_gen: 2,
            resume_attempt_id: None,
            launch_marker: LaunchMarker::Idle,
            control_channel_uri: None,
            process_group_token: None,
            session_bind_token: None,
            last_delivered_ordinal: 1,
            last_activity_ms: 0,
            checkpoint_ref: None,
        };
        let launch = SessionLaunch {
            pid: Some(u32::MAX),
            start_identity: Some("fake".into()),
            external_session_id: "ext".into(),
            control_channel_uri: None,
            session_bind_token: "bind".into(),
            process_group_token: None,
        };
        let (session, state_dir) = (session.clone(), daemon.state_dir().to_owned());
        store::write(daemon, move |tx| {
            let mut row = row;
            row.checkpoint_ref = Some(
                write_checkpoint(&state_dir, &CheckpointManifest::of(&row, TurnFence::default(), 0))
                    .expect("checkpoint"),
            );
            store::put_handle(tx, &row)?;
            store::put_session_process(tx, &session, &launch, 2);
            tx.sql.execute(
                "INSERT INTO effect_ledger (effect_key, mission_id, target_kind, target_id, claim_generation, state, claimed_cursor) VALUES ('tool:t:' || ?1, 'm', 'agents', ?1, 1, 'claimed', 1)",
                [&session.agent_id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unknown_liveness_never_settles_claims_or_releases_a_hold() {
        let dir = TestDir::new("r3-unknown");
        let daemon = AkortDaemon::open(DaemonConfig::new(dir.path()).with_clock(common::clock()))
            .expect("open daemon");
        let session = key("a1", "acct");
        held(&daemon, &session).await;
        let hibernator = Hibernator::new(
            daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            common::clock(),
            Arc::new(UnknownHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter(
            "claude",
            Arc::new(FakeAdapter::new(
                "claude",
                RuntimeClass::PerSessionSubprocess,
            )),
        );
        assert_eq!(
            hibernator.reconcile_on_boot().await.unwrap(),
            vec![(session.clone(), Reconciled::RecoveryHold)]
        );
        let state: String = daemon
            .query_ledger(|sql| {
                Ok(sql.query_row(
                    "SELECT state FROM effect_ledger WHERE effect_key = 'tool:t:a1'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(state, "claimed");
        let process_id = store::session_process_id(&session);
        assert!(daemon.read(|s| s.get::<v1::OwnedProcess>(&process_id).is_some()));
    }

    /// Records each resume and parks it until released; terminate is observable.
    struct Stalling {
        inner: Arc<FakeAdapter>,
        entered: Notify,
        release: Notify,
        terminated: Notify,
    }

    impl RuntimeAdapter for Stalling {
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
                self.entered.notify_one();
                self.release.notified().await;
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
                let outcome = self.inner.terminate(launch).await;
                self.terminated.notify_one();
                outcome
            })
        }
    }

    struct StuckLaunch {
        rig: Rig,
        stuck: SessionKey,
        idle: SessionKey,
        stalling: Arc<Stalling>,
        fenced: Arc<Notify>,
        hibernator: Arc<Hibernator>,
    }

    /// a1's resume is parked inside the adapter after `spawning` committed; a2 stays hibernated.
    async fn stuck_launch(label: &str) -> StuckLaunch {
        let rig = Rig::new(label);
        let (stuck, idle) = (key("a1", "acct"), key("a2", "acct"));
        for session in [&stuck, &idle] {
            seed_agent(&rig.daemon, &session.agent_id, v1::AgentState::Waiting).await;
            rig.warm(session, 0).await;
            rig.hibernator.hibernate(session).await.unwrap();
        }
        let stalling = Arc::new(Stalling {
            inner: rig.claude.clone(),
            entered: Notify::new(),
            release: Notify::new(),
            terminated: Notify::new(),
        });
        let fenced = Arc::new(Notify::new());
        let on_fence = fenced.clone();
        let hibernator = Arc::new(
            Hibernator::new(
                rig.daemon.clone(),
                rig.sampler.clone(),
                rig.clock.clone(),
                Arc::new(ExitedHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter("claude", stalling.clone())
            .with_resume_hook(Arc::new(move |step| {
                if step == ResumeStep::ShutdownFenced {
                    on_fence.notify_one();
                }
            })),
        );
        assert_eq!(
            hibernator.clone().poll_dispatchable("a1".into()).await,
            DispatchPoll::Pending
        );
        stalling.entered.notified().await;
        assert_eq!(
            get(&rig.daemon, &stuck).await.launch_marker,
            LaunchMarker::Spawning
        );
        StuckLaunch {
            rig,
            stuck,
            idle,
            stalling,
            fenced,
            hibernator,
        }
    }

    fn recorded_process(daemon: &AkortDaemon, key: &SessionKey) -> Option<v1::OwnedProcess> {
        let id = store::session_process_id(key);
        daemon.read(|s| s.get::<v1::OwnedProcess>(&id).cloned())
    }

    #[tokio::test]
    async fn shutdown_holds_a_launch_that_never_returns_as_an_identity_unknown_orphan() {
        let s = stuck_launch("r3-drain-unknown").await;
        let attempt = get(&s.rig.daemon, &s.stuck).await.resume_attempt_id;
        let now = tokio::time::Instant::now();
        s.hibernator
            .drain(
                now + Duration::from_millis(20),
                now + Duration::from_millis(40),
            )
            .await;
        let held = get(&s.rig.daemon, &s.stuck).await;
        assert_eq!(
            (
                held.state,
                held.launch_marker,
                held.resume_attempt_id.clone()
            ),
            (HandleState::RecoveryHold, LaunchMarker::Spawning, attempt),
            "held with its attempt id and marked identity-unknown, never dropped"
        );
        assert!(recorded_process(&s.rig.daemon, &s.stuck).is_none());
        assert!(!s.hibernator.admission_open());
        assert_eq!(
            s.hibernator.clone().poll_dispatchable("a2".into()).await,
            DispatchPoll::Blocked(DispatchBlock::ShuttingDown)
        );
        assert_eq!(
            s.hibernator.wake(&s.idle).await,
            Err(HibernationError::ShuttingDown)
        );
        assert_eq!(
            get(&s.rig.daemon, &s.idle).await.state,
            HandleState::Hibernated
        );
        assert_eq!(
            s.rig.hibernator.reconcile_on_boot().await.unwrap(),
            vec![(s.stuck.clone(), Reconciled::RecoveryHold)],
            "boot treats it as an ambiguous orphan"
        );

        s.stalling.release.notify_one();
        s.stalling.terminated.notified().await;
        assert!(
            recorded_process(&s.rig.daemon, &s.stuck).is_some(),
            "a late launch records its identity on the hold before it is terminated"
        );
        assert_eq!(s.rig.claude.live_sessions(&s.stuck), 0);
        assert_eq!(resume_calls(&s.rig.claude), 1, "a2 never launched");
    }

    #[tokio::test]
    async fn shutdown_records_a_late_launch_identity_before_drain_returns() {
        let s = stuck_launch("r3-drain-late").await;
        let draining = tokio::spawn({
            let hibernator = s.hibernator.clone();
            async move {
                let now = tokio::time::Instant::now();
                hibernator
                    .drain(
                        now + Duration::from_millis(20),
                        now + Duration::from_secs(10),
                    )
                    .await
            }
        });
        s.fenced.notified().await;
        assert_eq!(
            get(&s.rig.daemon, &s.stuck).await.state,
            HandleState::RecoveryHold
        );
        s.stalling.release.notify_one();
        draining.await.unwrap();
        let process = recorded_process(&s.rig.daemon, &s.stuck).expect("identity recorded");
        let held = get(&s.rig.daemon, &s.stuck).await;
        assert_eq!(held.state, HandleState::RecoveryHold);
        assert!(held.external_session_id.is_some() && process.pid > 0);
        assert_eq!(s.rig.claude.live_sessions(&s.stuck), 0);
    }

    #[tokio::test]
    async fn shutdown_drain_cancels_unstarted_resumes_and_waits_for_spawning_ones() {
        let rig = Rig::new("r3-drain-warm");
        let session = key("a1", "acct");
        seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
        rig.warm(&session, 0).await;
        rig.hibernator.hibernate(&session).await.unwrap();
        assert_eq!(
            rig.hibernator.clone().poll_dispatchable("a1".into()).await,
            DispatchPoll::Pending
        );
        let now = tokio::time::Instant::now();
        rig.hibernator
            .drain(now + Duration::from_secs(5), now + Duration::from_secs(5))
            .await;
        let cancelled = get(&rig.daemon, &session).await;
        assert_eq!(
            (cancelled.state, cancelled.launch_marker),
            (HandleState::Hibernated, LaunchMarker::Idle),
            "closed admission cancels a reservation that never reached spawning"
        );
        assert_eq!(resume_calls(&rig.claude), 0);

        let stalling = Arc::new(Stalling {
            inner: rig.claude.clone(),
            entered: Notify::new(),
            release: Notify::new(),
            terminated: Notify::new(),
        });
        let hibernator = Arc::new(
            Hibernator::new(
                rig.daemon.clone(),
                rig.sampler.clone(),
                rig.clock.clone(),
                Arc::new(ExitedHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter("claude", stalling.clone()),
        );
        hibernator.clone().resume_cold(session.clone());
        stalling.entered.notified().await;
        let draining = tokio::spawn({
            let hibernator = hibernator.clone();
            async move {
                let now = tokio::time::Instant::now();
                hibernator
                    .drain(now + Duration::from_secs(5), now + Duration::from_secs(5))
                    .await
            }
        });
        stalling.release.notify_one();
        draining.await.unwrap();
        assert_eq!(get(&rig.daemon, &session).await.state, HandleState::Warm);
        assert_eq!(rig.claude.live_sessions(&session), 1);
    }

    async fn seed_thread(daemon: &AkortDaemon, agent: &str, ordinals: u64) {
        let agent = agent.to_owned();
        store::write(daemon, move |tx| {
            let thread_id = format!("thread-{agent}");
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &agent, 1)),
                thread_id: thread_id.clone(),
                state: Some(v1::AgentState::Waiting as i32),
                ..Default::default()
            });
            for ordinal in 1..=ordinals {
                let id = format!("{thread_id}-{ordinal}");
                tx.put(v1::TranscriptItem {
                    r#ref: Some(tx.make_ref("transcript", &id, 1)),
                    thread_id: thread_id.clone(),
                    ordinal,
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn confirmed_exit_without_a_usable_checkpoint_releases_via_handoff_packet() {
        let rig = Rig::new("r3-handoff");
        let (corrupt, missing) = (key("a1", "acct"), key("a2", "acct"));
        for session in [&corrupt, &missing] {
            seed_thread(&rig.daemon, &session.agent_id, 3).await;
            rig.pin(session).await;
            held(&rig.daemon, session).await;
        }
        let mut row = get(&rig.daemon, &corrupt).await;
        let (path, _) = row
            .checkpoint_ref
            .clone()
            .unwrap()
            .rsplit_once('#')
            .map(|(p, h)| (p.to_owned(), h.to_owned()))
            .unwrap();
        row.checkpoint_ref = Some(format!("{path}#sha256:{}", "0".repeat(64)));
        let mut absent = get(&rig.daemon, &missing).await;
        absent.checkpoint_ref = None;
        store::write(&rig.daemon, move |tx| {
            store::put_handle(tx, &row)?;
            store::put_handle(tx, &absent)?;
            tx.sql
                .execute("UPDATE effect_ledger SET state = 'settled'", [])?;
            Ok(())
        })
        .await
        .unwrap();

        let mut outcomes = rig.hibernator.reconcile_on_boot().await.unwrap();
        outcomes.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            outcomes,
            vec![
                (corrupt.clone(), Reconciled::ReleasedViaHandoff),
                (missing.clone(), Reconciled::ReleasedViaHandoff),
            ]
        );
        for session in [&corrupt, &missing] {
            let released = get(&rig.daemon, session).await;
            assert_eq!(released.state, HandleState::Hibernated);
            assert_eq!(released.external_session_id, None);
            let packet_id = released
                .checkpoint_ref
                .as_deref()
                .and_then(|r| r.strip_prefix(store::HANDOFF_CHECKPOINT_PREFIX))
                .expect("handoff checkpoint ref")
                .to_owned();
            let packet: (String, i64, i64, i64, i64) = rig
                .daemon
                .query_ledger(move |sql| {
                    Ok(sql.query_row(
                        "SELECT thread_id, from_generation, to_generation, covered_from, covered_to FROM handoff_packets WHERE packet_id = ?1",
                        [&packet_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                    )?)
                })
                .await
                .unwrap();
            assert_eq!(packet, (format!("thread-{}", session.agent_id), 2, 3, 1, 3));
        }
        let spawns = spawn_calls(&rig.claude);
        assert!(matches!(
            rig.hibernator.wake(&corrupt).await,
            Ok(WakeOutcome::Resumed { .. })
        ));
        assert_eq!(
            spawn_calls(&rig.claude),
            spawns + 1,
            "continues from the transcript, not native resume"
        );
        assert_eq!(resume_calls(&rig.claude), 0);
        let warm = get(&rig.daemon, &corrupt).await;
        assert_eq!(
            (warm.state, warm.last_delivered_ordinal),
            (HandleState::Warm, 0),
            "the replacement native session starts with an empty baseline"
        );

        let attempt = |turn_id: &str| TurnAttempt {
            intent_key: format!("intent-{turn_id}"),
            turn_id: turn_id.into(),
            turn_generation: 1,
        };
        let replay_for = |attempt: TurnAttempt| {
            let session = corrupt.clone();
            store::write(&rig.daemon, move |tx| {
                store::pending_replay(tx, &session, &attempt)
            })
        };
        let replay = replay_for(attempt("turn-new"))
            .await
            .unwrap()
            .expect("replay stays pending after warm commit");
        assert_eq!(
            (
                replay.covered_from,
                replay.covered_to,
                replay.summary.as_deref()
            ),
            (1, 3, None),
            "a fresh replacement replays from the start, not from the old session's baseline"
        );
        assert_eq!(
            replay
                .messages
                .iter()
                .map(|m| m.ordinal)
                .collect::<Vec<_>>(),
            Vec::<i64>::new(),
            "seeded items carry no text body"
        );
        set_turn(&rig.daemon, "thread-a1", 3, "turn-3").await;
        let cut = replay_for(attempt("turn-3")).await.unwrap().unwrap();
        assert_eq!(
            (cut.covered_from, cut.covered_to),
            (1, 2),
            "the current input is never replayed"
        );

        let (session, session_gen) = (corrupt.clone(), warm.session_gen);
        let accepted = store::write(&rig.daemon, move |tx| {
            let through =
                store::prepare_delivery(tx, &session, &attempt("turn-3"))?.delivered_through;
            store::commit_turn_accepted(tx, &session, session_gen, through)
        })
        .await
        .unwrap();
        assert_eq!(accepted.last_delivered_ordinal, 3);
        assert_eq!(replay_for(attempt("turn-4")).await.unwrap(), None);
        let (session, stale_gen) = (corrupt.clone(), warm.session_gen - 1);
        assert!(matches!(
            store::write(&rig.daemon, move |tx| {
                store::commit_turn_accepted(tx, &session, stale_gen, 4)
            })
            .await,
            Err(StoreError::StaleFence { .. })
        ));
    }

    /// Makes transcript `ordinal` a text item belonging to `turn_id`.
    async fn set_turn(daemon: &AkortDaemon, thread_id: &str, ordinal: u64, turn_id: &str) {
        let (id, thread_id, turn_id) = (
            format!("{thread_id}-{ordinal}"),
            thread_id.to_owned(),
            turn_id.to_owned(),
        );
        store::write(daemon, move |tx| {
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", &id, 2)),
                thread_id,
                turn_id,
                ordinal,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    text: "current input".into(),
                    ..Default::default()
                })),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn resume_unsupported_continues_via_handoff_and_replays_until_accepted() {
        let rig = Rig::new("r3-resume-unsupported");
        let session = key("a1", "acct");
        seed_thread(&rig.daemon, "a1", 3).await;
        let first = rig.warm(&session, 0).await;
        rig.hibernator.hibernate(&session).await.expect("hibernate");
        let spawns = spawn_calls(&rig.claude);
        rig.claude
            .fail_next_launch(PoolError::ResumeUnsupported("no loadSession".into()));

        let Ok(WakeOutcome::Resumed {
            launch,
            session_gen,
        }) = rig.hibernator.wake(&session).await
        else {
            panic!("wake must spawn fresh after an unsupported resume");
        };
        assert_eq!(resume_calls(&rig.claude), 1, "native resume was tried once");
        assert_eq!(spawn_calls(&rig.claude), spawns + 1);
        assert_ne!(launch.external_session_id, first.external_session_id);
        let warm = get(&rig.daemon, &session).await;
        assert_eq!(warm.state, HandleState::Warm);
        assert_eq!(
            warm.external_session_id.as_ref(),
            Some(&launch.external_session_id)
        );
        let packets: i64 = rig
            .daemon
            .query_ledger(|sql| {
                Ok(sql.query_row(
                    "SELECT COUNT(*) FROM handoff_packets WHERE thread_id = 'thread-a1' AND covered_from = 1 AND covered_to = 3",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(packets, 1);

        let attempt = TurnAttempt {
            intent_key: "intent-4".into(),
            turn_id: "turn-4".into(),
            turn_generation: 1,
        };
        let (target, pending) = (session.clone(), attempt.clone());
        let prepared = store::write(&rig.daemon, move |tx| {
            store::prepare_delivery(tx, &target, &pending)
        })
        .await
        .unwrap();
        assert_eq!(prepared.delivered_through, 3);
        let replay = prepared.replay.expect("replay pending for the first turn");
        assert_eq!((replay.covered_from, replay.covered_to), (1, 3));
        let turn = akort_daemon::harness::pool::TurnRequest {
            attempt: attempt.clone(),
            thread_id: "thread-a1".into(),
            text: "next".into(),
            replay: Some(replay),
        };
        let accepted = rig.claude.deliver_turn(&launch, &turn).await.unwrap();
        assert_eq!(rig.claude.deliver_turn(&launch, &turn).await, Ok(accepted));
        assert_eq!(rig.claude.delivered_turns().len(), 1);
        set_turn(&rig.daemon, "thread-a1", 4, "turn-later").await;
        let (target, through) = (session.clone(), prepared.delivered_through);
        let advanced = store::write(&rig.daemon, move |tx| {
            store::commit_turn_accepted(tx, &target, session_gen, through)
        })
        .await
        .unwrap();
        assert_eq!(
            advanced.last_delivered_ordinal, 3,
            "a transcript item committed after preparation was never delivered"
        );
        let target = session.clone();
        assert_eq!(
            store::write(&rig.daemon, move |tx| {
                store::pending_replay(tx, &target, &attempt)
            })
            .await
            .unwrap(),
            None,
            "the handoff packet is fully delivered"
        );
    }

    #[tokio::test]
    async fn replay_resolves_text_and_tool_items_with_roles() {
        let rig = Rig::new("r3-replay-text");
        let session = key("a1", "acct");
        seed_thread(&rig.daemon, "a1", 0).await;
        rig.pin(&session).await;
        held(&rig.daemon, &session).await;
        store::write(&rig.daemon, move |tx| {
            let thread_id = "thread-a1".to_owned();
            let bodies = [
                (
                    1,
                    v1::transcript_item::Body::Text(v1::TextSegment {
                        text: "old".into(),
                        author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
                        ..Default::default()
                    }),
                ),
                (
                    2,
                    v1::transcript_item::Body::Text(v1::TextSegment {
                        text: "please fix".into(),
                        author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
                        ..Default::default()
                    }),
                ),
                (
                    3,
                    v1::transcript_item::Body::Tool(v1::ToolSummary {
                        tool_key: "edit".into(),
                        summary: "edited a.rs".into(),
                        ..Default::default()
                    }),
                ),
                (
                    4,
                    v1::transcript_item::Body::Marker(v1::MarkerNotice::default()),
                ),
                (
                    5,
                    v1::transcript_item::Body::Text(v1::TextSegment {
                        text: "done".into(),
                        author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
                        ..Default::default()
                    }),
                ),
            ];
            for (ordinal, body) in bodies {
                let id = format!("{thread_id}-{ordinal}");
                tx.put(v1::TranscriptItem {
                    r#ref: Some(tx.make_ref("transcript", &id, 1)),
                    thread_id: thread_id.clone(),
                    ordinal,
                    body: Some(body),
                    ..Default::default()
                });
            }
            tx.sql
                .execute("UPDATE effect_ledger SET state = 'settled'", [])?;
            Ok(())
        })
        .await
        .unwrap();
        let mut row = get(&rig.daemon, &session).await;
        row.checkpoint_ref = None;
        store::write(&rig.daemon, move |tx| store::put_handle(tx, &row))
            .await
            .unwrap();
        assert_eq!(
            rig.hibernator.reconcile_on_boot().await.unwrap(),
            vec![(session.clone(), Reconciled::ReleasedViaHandoff)]
        );
        let attempt = TurnAttempt {
            intent_key: "i".into(),
            turn_id: "turn-next".into(),
            turn_generation: 1,
        };
        let replay = store::write(&rig.daemon, move |tx| {
            store::pending_replay(tx, &session, &attempt)
        })
        .await
        .unwrap()
        .expect("pending");
        assert_eq!(
            replay.messages,
            vec![
                ReplayMessage {
                    ordinal: 2,
                    role: ReplayRole::Owner,
                    text: "please fix".into(),
                },
                ReplayMessage {
                    ordinal: 3,
                    role: ReplayRole::Agent,
                    text: "[tool edit] edited a.rs".into(),
                },
                ReplayMessage {
                    ordinal: 5,
                    role: ReplayRole::Agent,
                    text: "done".into(),
                },
            ]
        );
    }
}

// ---- Final pass: claimed dispatches block eviction; akortd's pool runner settles unwired runtimes ----
mod dispatch_runner {
    use std::sync::Arc;
    use std::time::Duration;

    use akort_daemon::fixture::ids;
    use akort_daemon::harness::hibernation::{DispatchGate, Hibernator};
    use akort_daemon::harness::pool::RuntimeTable;
    use akort_daemon::harness::runner::{self, PoolRunner};
    use akort_daemon::harness::session_store as store;
    use akort_daemon::harness::workspace::WorkspaceResolver;
    use akort_daemon::mission::{AgentDispatch, AgentRunner, DispatchAck, DispatchError};
    use common::{meta, open_seeded, owner, phase, rid};
    use tokio::sync::Notify;

    use super::*;

    /// Parks every dispatch until released.
    #[derive(Default)]
    struct ParkedRunner {
        entered: Notify,
        release: Notify,
    }

    impl AgentRunner for ParkedRunner {
        fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
            Box::pin(async move {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(DispatchAck::new(format!("ack-{}", intent.intent_key)))
            })
        }
    }

    async fn enqueue_steer(daemon: &AkortDaemon, agent_id: &str) {
        let agent_id = agent_id.to_owned();
        store::write(daemon, move |tx| {
            let command_id = format!("cmd-{agent_id}");
            let payload = akort_daemon::mission::AgentOutboxPayload::Steer {
                agent_id: agent_id.clone(),
                thread_id: format!("thread-{agent_id}"),
                turn_id: format!("turn-{agent_id}-1"),
                turn_generation: 1,
                method: v1::SteerMethod::SendNow as i32,
                payload_text: "go".into(),
                promoted_item_id: None,
                command_id: command_id.clone(),
                actor: String::new(),
                device_id: String::new(),
                target_bytes: Vec::new(),
                result_ref_bytes: Vec::new(),
                revision: 0,
            };
            tx.enqueue(
                akort_daemon::mission::steer_intent_key(&agent_id, "", "", &command_id),
                akort_daemon::mission::OUTBOX_KIND_STEER,
                ("agents", &agent_id),
                serde_json::to_vec(&payload).expect("payload"),
            );
            Ok(())
        })
        .await
        .expect("enqueue steer");
    }

    #[tokio::test]
    async fn eviction_is_refused_while_a_dispatch_is_claimed_for_the_session() {
        let rig = Rig::new("final-claimed-evict");
        let session = key("a1", "acct");
        seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
        rig.warm(&session, 0).await;
        enqueue_steer(&rig.daemon, "a1").await;
        let parked = Arc::new(ParkedRunner::default());
        let draining = tokio::spawn({
            let (daemon, runner, gate) =
                (rig.daemon.clone(), parked.clone(), rig.hibernator.clone());
            async move { daemon.drain_agent_outbox_gated(runner.as_ref(), gate).await }
        });
        parked.entered.notified().await;

        assert!(matches!(
            rig.hibernator.hibernate(&session).await,
            Err(HibernationError::Store(StoreError::Busy(
                Busy::DispatchClaimed(1)
            )))
        ));
        assert_eq!(get(&rig.daemon, &session).await.state, HandleState::Warm);
        assert_eq!(rig.claude.live_sessions(&session), 1);

        parked.release.notify_one();
        draining.await.unwrap().expect("drain");
        assert_eq!(
            rig.hibernator.hibernate(&session).await.unwrap().state,
            HandleState::Hibernated
        );
    }

    fn coordinator_target() -> v1::Target {
        v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            mission_id: Some(ids::MISSION_LIVE.into()),
            thread_id: Some(ids::THREAD_COORDINATOR.into()),
            entity_id: Some(ids::AGENT_COORDINATOR.into()),
            ..Default::default()
        }
    }

    async fn idle_coordinator(daemon: &AkortDaemon) {
        store::write(daemon, |tx| {
            let backlog: Vec<String> = tx
                .rows::<v1::QueueItem>()
                .iter()
                .filter(|(_, item)| item.thread_id == ids::THREAD_COORDINATOR)
                .map(|(id, _)| id.clone())
                .collect();
            for id in backlog {
                tx.remove::<v1::QueueItem>(&id);
            }
            let waves: Vec<String> = tx
                .rows::<v1::Wave>()
                .iter()
                .filter(|(_, wave)| wave.parent_id == ids::AGENT_COORDINATOR)
                .map(|(id, _)| id.clone())
                .collect();
            for id in waves {
                tx.remove::<v1::Wave>(&id);
            }
            store::put_live_pin(
                tx,
                &SessionKey {
                    agent_id: ids::AGENT_COORDINATOR.into(),
                    harness_key: "claude".into(),
                    provider_key: "claude".into(),
                    account_key: ids::ACCOUNT_CLAUDE_TEAM.into(),
                },
            );
            Ok(())
        })
        .await
        .expect("idle coordinator");
    }

    async fn send(daemon: &AkortDaemon, text: &str) -> v1::Receipt {
        let staged = daemon
            .submit(
                &owner(),
                v1::StageBatchRequest {
                    meta: meta(coordinator_target(), 0),
                    batch_id: rid(),
                    purpose: Some(v1::StagePurpose::MessageBody as i32),
                    ordinal: 0,
                    digest: akort_daemon::staging::digest(text.as_bytes()),
                    chunk: text.as_bytes().to_vec(),
                    final_chunk: true,
                },
            )
            .await
            .expect("stage")
            .result
            .expect("staged ref");
        daemon
            .submit(
                &owner(),
                v1::SendRequest {
                    meta: meta(coordinator_target(), 0),
                    message_ref: Some(staged),
                    ..Default::default()
                },
            )
            .await
            .expect("send")
    }

    async fn receipt(daemon: &AkortDaemon, id: &str) -> v1::Receipt {
        match daemon
            .get_receipt(
                &owner(),
                v1::ReceiptQuery {
                    environment_id: ids::ENV_LOCAL.into(),
                    device_id: owner().device,
                    client_request_id: id.to_owned(),
                },
            )
            .await
            .expect("get_receipt")
            .lookup
        {
            Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => receipt,
            other => panic!("expected receipt, got {other:?}"),
        }
    }

    fn ledger(daemon: &Arc<AkortDaemon>) -> Arc<akort_daemon::harness::settle::TurnLedger> {
        Arc::new(akort_daemon::harness::settle::TurnLedger::new(
            daemon.clone(),
        ))
    }

    fn production(daemon: &Arc<AkortDaemon>) -> (RuntimeTable, Arc<Hibernator>) {
        let registry = akort_daemon::harness::providers::production_runtimes(Arc::new(
            akort_daemon::process::ProcfsHost,
        ));
        let hibernator = Arc::new(
            Hibernator::new(
                daemon.clone(),
                Arc::new(FakeSampler::new(10.0)),
                common::clock(),
                Arc::new(akort_daemon::process::ProcfsHost),
            )
            .with_launch_specs(test_specs())
            .with_registry(&registry)
            .with_launch_specs(Arc::new(WorkspaceResolver::default())),
        );
        (registry, hibernator)
    }

    #[tokio::test]
    async fn unmapped_workspace_fails_the_send_with_a_reason_and_the_next_send_is_accepted() {
        let dir = TestDir::new("final-pool-runner");
        let daemon = open_seeded(&dir, common::clock());
        idle_coordinator(&daemon).await;
        let (registry, hibernator) = production(&daemon);
        let runner = PoolRunner::new(
            daemon.clone(),
            &registry,
            hibernator.clone(),
            ledger(&daemon),
        );

        let first = send(&daemon, "hello").await;
        assert_eq!(phase(&first), v1::ReceiptPhase::Accepted);
        daemon
            .drain_agent_outbox_gated(&runner, hibernator.clone())
            .await
            .expect("drain");
        let settled = receipt(&daemon, &first.client_request_id).await;
        assert_eq!(phase(&settled), v1::ReceiptPhase::Failed, "{settled:?}");
        let issue = settled.issue.clone().expect("issue");
        assert_eq!(issue.code, Some(v1::IssueCode::ProviderFailure as i32));
        assert!(
            format!("{:?}", issue.provider).contains("launch spec"),
            "{issue:?}"
        );

        let second = send(&daemon, "again").await;
        assert_eq!(phase(&second), v1::ReceiptPhase::Accepted, "{second:?}");
    }

    #[tokio::test]
    async fn akortd_wiring_starts_a_gated_worker_and_shutdown_closes_claims_first() {
        let dir = TestDir::new("final-shutdown-order");
        let daemon = open_seeded(&dir, common::clock());
        idle_coordinator(&daemon).await;
        let (registry, hibernator) = production(&daemon);
        let worker =
            runner::spawn_outbox_worker(&daemon, &registry, hibernator.clone(), ledger(&daemon))
                .expect("worker starts");
        let now = tokio::time::Instant::now();
        runner::shutdown_dispatch(
            &hibernator,
            Some(worker),
            now + Duration::from_secs(1),
            now + Duration::from_secs(1),
        )
        .await;
        assert!(!hibernator.admission_open());
        let queued = send(&daemon, "after shutdown").await;
        assert_eq!(phase(&queued), v1::ReceiptPhase::Accepted);
        let report = daemon
            .drain_agent_outbox_gated(
                &PoolRunner::new(
                    daemon.clone(),
                    &registry,
                    hibernator.clone(),
                    ledger(&daemon),
                ),
                hibernator,
            )
            .await
            .expect("drain");
        assert_eq!(
            report.claimed, 0,
            "closed admission claims nothing: {report:?}"
        );
        assert_eq!(
            phase(&receipt(&daemon, &queued.client_request_id).await),
            v1::ReceiptPhase::Accepted
        );
    }
}

#[tokio::test]
async fn boot_does_not_resume_a_second_account_while_the_first_is_held() {
    let rig = Rig::new("review-boot-hold");
    let held = key("a1", "previous");
    let resume = key("a1", "current");
    seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
    rig.warm(&held, 0).await;
    rig.warm(&resume, 0).await;
    let cold = rig.hibernator.hibernate(&resume).await.unwrap();

    let (held_key, resume_key) = (held.clone(), resume.clone());
    store::write(&rig.daemon, move |tx| {
        let pending = store::reserve_resume(tx, &resume_key, cold.fence(), false)?;
        assert_eq!(pending.launch_marker, LaunchMarker::PreSpawn);
        let previous = store::load(tx.sql, &held_key)?.expect("previous session");
        store::hold_for_recovery(tx, &held_key, previous.fence())?;
        Ok(())
    })
    .await
    .expect("persist the resume reservation and the independently held account");

    struct UnknownHost;
    impl ProcessHost for UnknownHost {
        fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
            Liveness::Unknown
        }
    }

    let Rig {
        _dir,
        daemon,
        clock,
        sampler,
        claude,
        hibernator,
    } = rig;
    drop(hibernator);
    common::shutdown(daemon);
    let daemon = AkortDaemon::open(DaemonConfig::new(_dir.path()).with_clock(clock.clone()))
        .expect("reopen daemon");
    let hibernator = Hibernator::new(daemon.clone(), sampler, clock, Arc::new(UnknownHost))
        .with_launch_specs(test_specs())
        .with_adapter("claude", claude.clone());
    let before = resume_calls(&claude);
    let outcomes = hibernator
        .reconcile_on_boot()
        .await
        .expect("boot reconciliation");
    assert_eq!(get(&daemon, &held).await.state, HandleState::RecoveryHold);
    assert_eq!(
        resume_calls(&claude),
        before,
        "boot must leave the alternate account cold until Owner recovery: {outcomes:?}"
    );
}

struct AdvanceTurnOnTerminate {
    adapter: Arc<FakeAdapter>,
    daemon: Arc<AkortDaemon>,
}

impl RuntimeAdapter for AdvanceTurnOnTerminate {
    fn adapter_key(&self) -> &'static str {
        self.adapter.adapter_key()
    }

    fn runtime_class(&self) -> RuntimeClass {
        self.adapter.runtime_class()
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        self.adapter.spawn(key, spec, binding)
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        self.adapter.resume(key, spec, external, binding)
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        self.adapter.reattach(key, binding)
    }

    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async move {
            let terminated = self.adapter.terminate(launch).await?;
            store::write(&self.daemon, |tx| {
                tx.internal().agents.get_mut("a1").unwrap().turn_generation += 1;
                Ok(())
            })
            .await
            .expect("advance the turn while eviction is in progress");
            Ok(terminated)
        })
    }
}

#[tokio::test]
async fn maintenance_does_not_resume_a_second_account_while_the_first_is_held() {
    let rig = Rig::new("review-maintenance-hold");
    let held = key("a1", "previous");
    let resume = key("a1", "current");
    seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
    rig.warm(&held, 0).await;
    rig.warm(&resume, 0).await;

    let held_key = held.clone();
    store::write(&rig.daemon, move |tx| {
        tx.internal()
            .agents
            .entry("a1".into())
            .or_default()
            .turn_settled = true;
        let previous = store::load(tx.sql, &held_key)?.expect("previous session");
        store::hold_for_recovery(tx, &held_key, previous.fence())?;
        Ok(())
    })
    .await
    .expect("enter recovery hold on the previous account");

    let hibernator = Hibernator::new(
        rig.daemon.clone(),
        rig.sampler.clone(),
        rig.clock.clone(),
        Arc::new(ExitedHost),
    )
    .with_launch_specs(test_specs())
    .with_adapter(
        "claude",
        Arc::new(AdvanceTurnOnTerminate {
            adapter: rig.claude.clone(),
            daemon: rig.daemon.clone(),
        }),
    );
    let before = resume_calls(&rig.claude);
    let report = hibernator.tick().await.expect("hibernation tick");
    assert_eq!(
        get(&rig.daemon, &held).await.state,
        HandleState::RecoveryHold
    );
    assert_eq!(
        resume_calls(&rig.claude),
        before,
        "maintenance must not relaunch the alternate account before Owner recovery: {report:?}"
    );
}

#[tokio::test]
async fn a_held_account_fences_every_launch_of_another_account_until_its_release() {
    let rig = Rig::new("held-account-fences-launch");
    let held = key("a1", "previous");
    let other = key("a1", "current");
    seed_agent(&rig.daemon, "a1", v1::AgentState::Waiting).await;
    rig.warm(&held, 0).await;
    rig.warm(&other, 0).await;
    let cold = rig.hibernator.hibernate(&other).await.unwrap().fence();
    let (held_key, other_key) = (held.clone(), other.clone());
    let refused = store::write(&rig.daemon, move |tx| {
        let previous = store::load(tx.sql, &held_key)?.expect("previous session");
        store::hold_for_recovery(tx, &held_key, previous.fence())?;
        assert!(store::agent_has_recovery_hold(tx, "a1")?);
        Ok(store::reserve_resume(tx, &other_key, cold, false).err())
    })
    .await
    .unwrap();
    assert!(
        matches!(
            refused,
            Some(StoreError::Blocked(DispatchBlock::RecoveryHold))
        ),
        "{refused:?}"
    );
    assert_eq!(
        get(&rig.daemon, &other).await.state,
        HandleState::Hibernated
    );

    // Stands in for the Owner's ResumeAgent release (L7b); after it the other account resumes as usual.
    let (held_key, other_key) = (held.clone(), other.clone());
    let reserved = store::write(&rig.daemon, move |tx| {
        let mut previous = store::load(tx.sql, &held_key)?.expect("previous session");
        previous.state = HandleState::Hibernated;
        store::put_handle(tx, &previous)?;
        assert!(!store::agent_has_recovery_hold(tx, "a1")?);
        store::reserve_resume(tx, &other_key, cold, false)
    })
    .await
    .expect("resumes once released");
    assert_eq!(reserved.launch_marker, LaunchMarker::PreSpawn);
}

/// Owner recovery of a held session (C scope): only an Owner pass acts, and it is always a proven cold transition.
mod owner_live_release {
    use akort_daemon::fixture::ids;
    use akort_daemon::harness::hibernation::{DispatchGate, DispatchGateDecision, DispatchPoll};
    use akort_daemon::harness::pool::RuntimeTable;
    use akort_daemon::harness::runner::PoolRunner;
    use akort_daemon::harness::settle::TurnLedger;
    use akort_daemon::mission::{AgentRunner, HeldRecovery};
    use akort_daemon::state::{ActiveAttempt, AttemptKey, AttemptKind, AttemptPhase};
    use common::{assert_accepted, entity, meta, open_seeded, owner, rid};

    use super::*;

    const AGENT: &str = ids::AGENT_COORDINATOR;

    /// Inspects nothing it could prove: boot cannot confirm a shared host's exit.
    struct UnknownHost;

    impl ProcessHost for UnknownHost {
        fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
            Liveness::Unknown
        }
    }

    /// Leaves cold sessions cold, so a test can look at one before the next drain resumes it.
    struct NoResumes;

    impl DispatchGate for NoResumes {
        fn await_dispatchable<'a>(&'a self, _: &'a str) -> Io<'a, DispatchGateDecision> {
            Box::pin(async { DispatchGateDecision::Blocked(DispatchBlock::FenceMoved) })
        }

        fn poll_dispatchable(self: Arc<Self>, _: String) -> Io<'static, DispatchPoll> {
            Box::pin(async { DispatchPoll::Pending })
        }
    }

    struct LiveRig {
        _dir: TestDir,
        daemon: Arc<AkortDaemon>,
        adapter: Arc<FakeAdapter>,
        hibernator: Arc<Hibernator>,
        runner: PoolRunner,
        session: SessionKey,
    }

    impl LiveRig {
        /// The coordinator, idle on a warm Multiplexed session that a Stop's cancel left in `recovery_hold`.
        async fn held(label: &str) -> Self {
            let dir = TestDir::new(label);
            let daemon = open_seeded(&dir, common::clock());
            let session = SessionKey {
                agent_id: AGENT.into(),
                harness_key: "codex".into(),
                provider_key: "codex".into(),
                account_key: ids::ACCOUNT_CLAUDE_TEAM.into(),
            };
            let pinned = session.clone();
            store::write(&daemon, move |tx| {
                let backlog: Vec<String> = tx
                    .rows::<v1::QueueItem>()
                    .iter()
                    .filter(|(_, item)| item.thread_id == ids::THREAD_COORDINATOR)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in backlog {
                    tx.remove::<v1::QueueItem>(&id);
                }
                let waves: Vec<String> = tx
                    .rows::<v1::Wave>()
                    .iter()
                    .filter(|(_, wave)| wave.parent_id == AGENT)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in waves {
                    tx.remove::<v1::Wave>(&id);
                }
                store::put_live_pin(tx, &pinned);
                // F520: the dispatch gate needs a complete route identity (model, role, mission).
                let mut pin = tx.get::<v1::Pin>(AGENT).cloned().expect("pin");
                if let Some(route) = pin.route.as_mut().filter(|r| r.model_key.is_empty()) {
                    route.model_key = "gpt-test".into();
                }
                if let Some(route) = pin.route.as_mut().filter(|r| r.pool_key.is_empty()) {
                    route.pool_key = "codex-pool".into();
                }
                tx.put(pin);
                let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
                meta.active_attempt = None;
                meta.turn_settled = true;
                if meta.mission_id.is_empty() {
                    meta.mission_id = ids::MISSION_LIVE.into();
                }
                let mut agent = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
                if agent.role_key.is_empty() {
                    agent.role_key = "coordinator".into();
                }
                agent.state = Some(v1::AgentState::Waiting as i32);
                tx.put(agent);
                Ok(())
            })
            .await
            .expect("idle coordinator");
            let adapter = Arc::new(FakeAdapter::new("codex", RuntimeClass::Multiplexed));
            let registry = RuntimeTable::empty().with(adapter.clone() as Arc<dyn RuntimeAdapter>);
            let hibernator = Arc::new(
                Hibernator::new(
                    daemon.clone(),
                    Arc::new(FakeSampler::new(10.0)),
                    common::clock(),
                    Arc::new(UnknownHost),
                )
                .with_registry(&registry)
                .with_providers(
                    akort_daemon::harness::providers::production(&Default::default())
                        .expect("installed providers"),
                )
                .with_launch_specs(test_specs()),
            );
            let runner = PoolRunner::new(
                daemon.clone(),
                &registry,
                hibernator.clone(),
                Arc::new(TurnLedger::manual(daemon.clone())),
            );
            let turn = store::write(&daemon, |tx| Ok(store::turn_fence(tx, AGENT)))
                .await
                .unwrap();
            let launched = hibernator
                .launch_fresh(&session, turn)
                .await
                .expect("launch");
            assert!(
                matches!(launched, WakeOutcome::Resumed { .. }),
                "{launched:?}"
            );
            let held = session.clone();
            store::write(&daemon, move |tx| {
                let handle = store::load(tx.sql, &held)?.expect("session");
                store::hold_for_recovery(tx, &held, handle.fence())?;
                Ok(())
            })
            .await
            .unwrap();
            Self {
                _dir: dir,
                daemon,
                adapter,
                hibernator,
                runner,
                session,
            }
        }

        async fn state(&self) -> HandleState {
            get(&self.daemon, &self.session).await.state
        }

        /// The Owner's ResumeAgent, then the pass drain step 1b runs for it.
        async fn owner_pass(&self) -> HeldRecovery {
            let before = self.reattaches();
            let outcome = self.owner_resume_and_pass().await;
            assert!(
                self.reattaches() > before,
                "the Owner pass reached the session"
            );
            outcome
        }

        async fn owner_resume_and_pass(&self) -> HeldRecovery {
            let resumed = self
                .submit_owner(v1::ResumeAgentRequest {
                    meta: meta(entity(AGENT), 0),
                    ..Default::default()
                })
                .await;
            assert_accepted(&resumed);
            self.runner.recover_held(AGENT).await
        }

        async fn set_checkpoint(&self, raw: &str) {
            let (key, raw) = (self.session.clone(), raw.to_owned());
            store::write(&self.daemon, move |tx| {
                let mut handle = store::load(tx.sql, &key)?.expect("session");
                handle.checkpoint_ref = Some(raw);
                store::put_handle(tx, &handle)
            })
            .await
            .unwrap();
        }

        async fn open_attempt(&self) {
            let key = self.session.clone();
            store::write(&self.daemon, move |tx| {
                let handle = store::load(tx.sql, &key)?.expect("session");
                tx.internal()
                    .agents
                    .get_mut(AGENT)
                    .expect("meta")
                    .active_attempt = Some(ActiveAttempt {
                    intent_key: "open-attempt".into(),
                    turn_id: "turn-open".into(),
                    turn_generation: 1,
                    kind: AttemptKind::Send,
                    key: AttemptKey {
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

        /// The Owner-facing transcript marker that native context was discarded.
        fn recovered_cold(&self) -> bool {
            super::common::agent_transcripts(&self.daemon)
                .iter()
                .any(|item| {
                    matches!(
                        &item.body,
                        Some(v1::transcript_item::Body::Marker(marker))
                            if marker.label.starts_with(akort_daemon::mission::OWNER_RECOVERED_COLD)
                    )
                })
        }

        fn reattaches(&self) -> usize {
            self.adapter
                .calls()
                .iter()
                .filter(|call| matches!(call, FakeCall::Reattach { .. }))
                .count()
        }

        async fn submit_owner<R>(&self, request: R) -> v1::Receipt
        where
            R: akort_daemon::Command,
        {
            self.daemon.submit(&owner(), request).await.expect("submit")
        }

        async fn drain(&self) {
            self.drain_through(self.hibernator.clone()).await;
        }

        async fn drain_through(&self, gate: Arc<dyn DispatchGate>) {
            self.daemon
                .drain_agent_outbox_gated(&self.runner, gate)
                .await
                .expect("drain");
        }
    }

    fn coordinator_target() -> v1::Target {
        v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            mission_id: Some(ids::MISSION_LIVE.into()),
            thread_id: Some(ids::THREAD_COORDINATOR.into()),
            entity_id: Some(AGENT.into()),
            ..Default::default()
        }
    }

    /// C scope: no Warm release of a live session. The Owner's resume proves the shared-host binding gone (verified,
    /// then terminated), discards its native context, and the next Send launches a fresh session.
    #[tokio::test]
    async fn owner_resume_cold_recovers_a_verified_live_held_session_and_the_next_send_dispatches_fresh()
     {
        let rig = LiveRig::held("olr-cold").await;
        let staged = rig
            .submit_owner(v1::StageBatchRequest {
                meta: meta(coordinator_target(), 0),
                batch_id: rid(),
                purpose: Some(v1::StagePurpose::MessageBody as i32),
                ordinal: 0,
                digest: akort_daemon::staging::digest(b"queued while held"),
                chunk: b"queued while held".to_vec(),
                final_chunk: true,
            })
            .await
            .result
            .expect("staged ref");
        let sent = rig
            .submit_owner(v1::SendRequest {
                meta: meta(coordinator_target(), 0),
                message_ref: Some(staged),
                ..Default::default()
            })
            .await;
        assert_accepted(&sent);
        rig.drain().await;
        assert_eq!(rig.state().await, HandleState::RecoveryHold);
        assert!(
            rig.adapter.delivered_turns().is_empty(),
            "the hold gates the Send"
        );

        let resumed = rig
            .submit_owner(v1::ResumeAgentRequest {
                meta: meta(entity(AGENT), 0),
                ..Default::default()
            })
            .await;
        assert_accepted(&resumed);
        rig.drain_through(Arc::new(NoResumes)).await;
        let released = get(&rig.daemon, &rig.session).await;
        assert_eq!(released.state, HandleState::Hibernated);
        assert_eq!(
            released.external_session_id, None,
            "native context discarded"
        );
        assert_eq!(rig.adapter.live_sessions(&rig.session), 0, "unbound");
        assert!(rig.recovered_cold());
        rig.drain().await;
        rig.hibernator.join_resumes().await;
        rig.drain().await;
        let delivered = rig.adapter.delivered_turns();
        assert!(
            delivered
                .iter()
                .any(|turn| turn.text.contains("queued while held")),
            "{delivered:?}"
        );
        assert_eq!(rig.state().await, HandleState::Warm);
        let spawns = rig
            .adapter
            .calls()
            .iter()
            .filter(|call| matches!(call, FakeCall::Spawn(_)))
            .count();
        assert_eq!(spawns, 2, "the original launch, then a fresh one");
    }

    #[tokio::test]
    async fn owner_resume_keeps_the_hold_when_the_reattach_fails() {
        let rig = LiveRig::held("olr-reattach-fails").await;
        rig.adapter.script_reattach(Err(ReattachRefused::Mismatch));
        assert!(matches!(
            rig.owner_pass().await,
            HeldRecovery::StillHeld { .. }
        ));
        assert_eq!(rig.state().await, HandleState::RecoveryHold);
        assert!(!rig.recovered_cold());
    }

    /// VL #2: an exact durable unbind (`Absent`) proves a shared-host session gone; the Owner's pass recovers it cold.
    #[tokio::test]
    async fn owner_resume_recovers_an_exactly_unbound_shared_host_session() {
        let rig = LiveRig::held("olr-absent").await;
        rig.adapter.script_reattach(Err(ReattachRefused::Absent));
        assert_eq!(rig.owner_pass().await, HeldRecovery::Released);
        assert_eq!(rig.state().await, HandleState::Hibernated);
        assert!(rig.recovered_cold());
    }

    /// VL #2: rows a Warm release would refuse (`fresh:`, another live pin, another held session) are never stuck: the
    /// Owner's cold transition recovers each; a `retire:` row of a stale restart is recovered cold, never warm.
    #[tokio::test]
    async fn owner_resume_recovers_rows_that_could_never_go_warm() {
        let rig = LiveRig::held("olr-fresh-marker").await;
        rig.set_checkpoint("fresh:3").await;
        assert_eq!(rig.owner_pass().await, HeldRecovery::Released);
        assert_eq!(rig.state().await, HandleState::Hibernated);

        let rig = LiveRig::held("olr-other-pin").await;
        store::write(&rig.daemon, |tx| {
            store::put_live_pin(
                tx,
                &SessionKey {
                    account_key: "acct-elsewhere".into(),
                    ..SessionKey {
                        agent_id: AGENT.into(),
                        harness_key: "codex".into(),
                        provider_key: "codex".into(),
                        account_key: String::new(),
                    }
                },
            );
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(rig.owner_pass().await, HeldRecovery::Released);
        assert_eq!(rig.state().await, HandleState::Hibernated);

        let rig = LiveRig::held("olr-retire-marker").await;
        rig.set_checkpoint("retire:restart-intent").await;
        assert_eq!(rig.owner_pass().await, HeldRecovery::Released);
        let row = get(&rig.daemon, &rig.session).await;
        assert_eq!(row.state, HandleState::Hibernated);
        assert_eq!(row.external_session_id, None, "never kept natively");
    }

    /// VL #2: two held sessions of one agent no longer block each other; one Owner resume recovers both.
    #[tokio::test]
    async fn owner_resume_recovers_two_held_sessions_of_one_agent() {
        let rig = LiveRig::held("olr-two-held").await;
        let other = SessionKey {
            account_key: "acct-second".into(),
            ..rig.session.clone()
        };
        let spec = LaunchSpec::default();
        let prepared = rig.adapter.prepare(&other, &spec).await.expect("prepare");
        let binding = SessionBinding::fresh(prepared);
        let launched = rig
            .adapter
            .spawn(&other, &spec, &binding)
            .await
            .expect("spawn");
        let (held, first) = (other.clone(), rig.session.clone());
        store::write(&rig.daemon, move |tx| {
            let warm = SessionHandle {
                key: held.clone(),
                external_session_id: Some(launched.external_session_id.clone()),
                state: HandleState::Warm,
                resume_attempt_id: Some(binding.resume_attempt_id.clone()),
                control_channel_uri: launched.control_channel_uri.clone(),
                session_bind_token: Some(launched.session_bind_token.clone()),
                ..store::load(tx.sql, &first)?.expect("first session")
            };
            store::put_handle(tx, &warm)?;
            store::hold_for_recovery(tx, &held, warm.fence())?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(rig.owner_pass().await, HeldRecovery::Released);
        assert_eq!(rig.state().await, HandleState::Hibernated);
        assert_eq!(
            get(&rig.daemon, &other).await.state,
            HandleState::Hibernated
        );
    }

    #[tokio::test]
    async fn owner_resume_keeps_the_hold_while_an_attempt_is_open() {
        let rig = LiveRig::held("olr-open-attempt").await;
        rig.open_attempt().await;
        let before = rig.reattaches();
        assert!(matches!(
            rig.owner_resume_and_pass().await,
            HeldRecovery::StillHeld { .. }
        ));
        assert_eq!(rig.state().await, HandleState::RecoveryHold);
        assert!(!rig.recovered_cold());
        assert_eq!(
            rig.reattaches(),
            before,
            "the authorizing tx refuses before any provider call"
        );
        assert_eq!(
            rig.adapter.live_sessions(&rig.session),
            1,
            "the binding stays until its open attempt is resolved"
        );
    }

    /// Commits the Owner's Stop while a recovery pass awaits the provider's reattach, as a concurrent RPC would.
    struct StopDuringReattach {
        fake: Arc<FakeAdapter>,
        daemon: Arc<AkortDaemon>,
    }

    impl RuntimeAdapter for StopDuringReattach {
        fn adapter_key(&self) -> &'static str {
            self.fake.adapter_key()
        }

        fn runtime_class(&self) -> RuntimeClass {
            self.fake.runtime_class()
        }

        fn spawn<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<SessionLaunch, PoolError>> {
            self.fake.spawn(key, spec, binding)
        }

        fn resume<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            external: &'a str,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<SessionLaunch, PoolError>> {
            self.fake.resume(key, spec, external, binding)
        }

        fn reattach<'a>(
            &'a self,
            key: &'a SessionKey,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<Reattached, ReattachRefused>> {
            Box::pin(async move {
                let stopped = self
                    .daemon
                    .submit(
                        &owner(),
                        v1::StopAgentRequest {
                            meta: meta(entity(AGENT), 0),
                            turn_id: String::new(),
                        },
                    )
                    .await
                    .expect("stop");
                assert_accepted(&stopped);
                self.fake.reattach(key, binding).await
            })
        }

        fn terminate<'a>(
            &'a self,
            launch: &'a SessionLaunch,
        ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
            self.fake.terminate(launch)
        }
    }

    /// Round-1 P1-6: a Stop that commits while the Owner's pass awaits the provider drops the claimed request, so the
    /// terminate that would follow re-reads its claim and refuses.
    #[tokio::test]
    async fn a_stop_during_the_provider_await_makes_the_later_terminate_refuse() {
        let rig = LiveRig::held("olr-stop-mid-await").await;
        let resumed = rig
            .submit_owner(v1::ResumeAgentRequest {
                meta: meta(entity(AGENT), 0),
                ..Default::default()
            })
            .await;
        assert_accepted(&resumed);
        let hooked = Arc::new(StopDuringReattach {
            fake: rig.adapter.clone(),
            daemon: rig.daemon.clone(),
        });
        let registry = RuntimeTable::empty().with(hooked as Arc<dyn RuntimeAdapter>);
        let hibernator = Arc::new(
            Hibernator::new(
                rig.daemon.clone(),
                Arc::new(FakeSampler::new(10.0)),
                common::clock(),
                Arc::new(UnknownHost),
            )
            .with_registry(&registry)
            .with_launch_specs(test_specs()),
        );
        let runner = PoolRunner::new(
            rig.daemon.clone(),
            &registry,
            hibernator,
            Arc::new(TurnLedger::manual(rig.daemon.clone())),
        );
        assert!(matches!(
            runner.recover_held(AGENT).await,
            HeldRecovery::StillHeld { .. }
        ));
        assert_eq!(rig.state().await, HandleState::RecoveryHold);
        assert!(!rig.recovered_cold());
        assert!(
            !rig.adapter
                .calls()
                .iter()
                .any(|call| matches!(call, FakeCall::Terminate(_))),
            "the Stop voided the claim before the terminate"
        );
        assert_eq!(rig.adapter.live_sessions(&rig.session), 1);
    }

    #[tokio::test]
    async fn boot_and_maintenance_never_release_a_live_held_session() {
        let rig = LiveRig::held("olr-boot").await;
        let before = rig.reattaches();
        let booted = rig.hibernator.reconcile_on_boot().await.expect("boot");
        assert_eq!(
            booted,
            vec![(rig.session.clone(), Reconciled::RecoveryHold)]
        );
        rig.hibernator.tick().await.expect("tick");
        assert_eq!(rig.state().await, HandleState::RecoveryHold);
        assert_eq!(
            rig.reattaches(),
            before,
            "boot never reaches the live release"
        );
        assert_eq!(rig.adapter.live_sessions(&rig.session), 1);
    }

    /// Reports every recorded process alive, so only a signal could end it.
    struct AliveHost;

    impl ProcessHost for AliveHost {
        fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
            Liveness::Alive
        }
    }

    #[tokio::test]
    async fn boot_never_signals_a_live_recorded_subprocess_in_recovery_hold() {
        let dir = TestDir::new("olr-boot-no-signal");
        let clock = common::clock();
        let daemon = AkortDaemon::open(DaemonConfig::new(dir.path()).with_clock(clock.clone()))
            .expect("open daemon");
        seed_agent(&daemon, "a1", v1::AgentState::Waiting).await;
        let claude = Arc::new(FakeAdapter::new(
            "claude",
            RuntimeClass::PerSessionSubprocess,
        ));
        let mut config = akort_daemon::harness::hibernation::HibernatorConfig::from_daemon(&daemon);
        config.exit_timeout = std::time::Duration::from_millis(200);
        let hibernator = Hibernator::new(
            daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            clock,
            Arc::new(AliveHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter("claude", claude.clone())
        .with_config(config);
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .expect("spawn sleep");
        let session = key("a1", "acct");
        let mut launch = spawn_fresh(&*claude, &session).await;
        launch.pid = Some(child.id());
        launch.start_identity = Some("alive".into());
        let held = session.clone();
        store::write(&daemon, move |tx| {
            store::put_live_pin(tx, &held);
            let warm = store::create_warm(tx, &held, &launch, 0)?;
            store::hold_for_recovery(tx, &held, warm.fence())?;
            Ok(())
        })
        .await
        .expect("held subprocess");

        let booted = hibernator.reconcile_on_boot().await.expect("boot");
        let survived = child.try_wait().expect("try_wait").is_none();
        let _ = child.kill();
        let _ = child.wait();
        assert!(survived, "boot signalled the held subprocess");
        assert_eq!(booted, vec![(session.clone(), Reconciled::RecoveryHold)]);
        assert_eq!(
            get(&daemon, &session).await.state,
            HandleState::RecoveryHold
        );
    }

    /// VL #4: boot is read-only for every state, not only held rows: a live recorded subprocess behind a `warm` or a
    /// `hibernating` row is held for the Owner and never signalled.
    #[tokio::test]
    async fn boot_never_signals_a_live_subprocess_behind_a_warm_or_hibernating_row() {
        for state in [HandleState::Warm, HandleState::Hibernating] {
            let dir = TestDir::new(&format!("olr-boot-read-only-{}", state.as_str()));
            let clock = common::clock();
            let daemon = AkortDaemon::open(DaemonConfig::new(dir.path()).with_clock(clock.clone()))
                .expect("open daemon");
            seed_agent(&daemon, "a1", v1::AgentState::Waiting).await;
            let claude = Arc::new(FakeAdapter::new(
                "claude",
                RuntimeClass::PerSessionSubprocess,
            ));
            let mut config =
                akort_daemon::harness::hibernation::HibernatorConfig::from_daemon(&daemon);
            config.exit_timeout = std::time::Duration::from_millis(200);
            let hibernator = Hibernator::new(
                daemon.clone(),
                Arc::new(FakeSampler::new(10.0)),
                clock,
                Arc::new(AliveHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter("claude", claude.clone())
            .with_config(config);
            let mut child = std::process::Command::new("sleep")
                .arg("600")
                .spawn()
                .expect("spawn sleep");
            let session = key("a1", "acct");
            let mut launch = spawn_fresh(&*claude, &session).await;
            launch.pid = Some(child.id());
            launch.start_identity = Some("alive".into());
            let row = session.clone();
            store::write(&daemon, move |tx| {
                store::put_live_pin(tx, &row);
                let warm = store::create_warm(tx, &row, &launch, 0)?;
                if state == HandleState::Hibernating {
                    store::put_handle(tx, &SessionHandle { state, ..warm })?;
                }
                Ok(())
            })
            .await
            .expect("live subprocess row");

            let booted = hibernator.reconcile_on_boot().await.expect("boot");
            let survived = child.try_wait().expect("try_wait").is_none();
            let _ = child.kill();
            let _ = child.wait();
            assert!(survived, "boot signalled a live {state:?} subprocess");
            assert_eq!(booted, vec![(session.clone(), Reconciled::RecoveryHold)]);
        }
    }

    #[tokio::test]
    async fn h1_local_v1_terminate_checks_exact_binding_token() {
        use akort_daemon::harness::adapters::local_v1::{LocalOpenAiV1, LocalV1Config};

        let adapter = LocalOpenAiV1::new(unused_endpoint());
        let session = SessionKey {
            agent_id: "a1".into(),
            harness_key: "local-v1".into(),
            provider_key: "local".into(),
            account_key: "acct".into(),
        };
        let launch = spawn_fresh(&adapter, &session).await;
        let wrong_token = SessionLaunch {
            session_bind_token: "wrong-bind-token".into(),
            ..launch.clone()
        };
        assert_eq!(
            adapter.terminate(&wrong_token).await,
            Ok(TerminateOutcome::NotRunning),
            "wrong bind token must never unbind a resident session"
        );
        let replacement = LocalOpenAiV1::new(LocalV1Config::default());
        assert_eq!(
            replacement.terminate(&launch).await,
            Ok(TerminateOutcome::NotRunning),
            "replacement adapter has no record of the session"
        );
        assert_eq!(
            adapter.terminate(&launch).await,
            Ok(TerminateOutcome::Unbound),
            "owning adapter proves termination of its exact binding with Unbound"
        );
        assert_eq!(
            adapter.terminate(&launch).await,
            Ok(TerminateOutcome::Unbound),
            "owning adapter retains exit proof for the exact unbound binding across retries"
        );
        assert_eq!(
            adapter.terminate(&wrong_token).await,
            Ok(TerminateOutcome::NotRunning),
            "wrong bind token still reports NotRunning after unbind"
        );
        assert_eq!(
            replacement.terminate(&launch).await,
            Ok(TerminateOutcome::NotRunning),
            "replacement adapter still reports NotRunning after owning adapter unbound"
        );
    }

    #[tokio::test]
    async fn h1_local_v1_terminate_fences_in_flight_post_and_waits_for_stream_exit() {
        use akort_daemon::harness::adapters::local_v1::{LocalOpenAiV1, LocalV1Config};
        use akort_daemon::harness::pool::{TurnObserver, TurnOutcome, TurnRequest};
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // Part A: stalled POST awaiting HTTP response headers — terminate must fence & abort before returning Unbound.
        let stalled_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let stalled_addr = stalled_listener.local_addr().expect("addr");
        let accepted_post = Arc::new(tokio::sync::Notify::new());
        let accepted_post_srv = accepted_post.clone();
        let hold_socket = Arc::new(tokio::sync::Notify::new());
        let hold_socket_srv = hold_socket.clone();
        let stalled_server = tokio::spawn(async move {
            let (mut socket, _) = stalled_listener.accept().await.expect("accept");
            let mut buf = [0u8; 512];
            let _ = socket.read(&mut buf).await;
            accepted_post_srv.notify_one();
            hold_socket_srv.notified().await;
            drop(socket);
        });

        let adapter_a = Arc::new(LocalOpenAiV1::new(LocalV1Config {
            base_url: Some(format!("http://{stalled_addr}/v1")),
            request_timeout: std::time::Duration::from_secs(30),
            ..LocalV1Config::default()
        }));
        let session = SessionKey {
            agent_id: "a1".into(),
            harness_key: "local-v1".into(),
            provider_key: "local".into(),
            account_key: "acct".into(),
        };
        let launch_a = spawn_fresh(adapter_a.as_ref(), &session).await;
        let turn_a = TurnRequest {
            attempt: TurnAttempt {
                intent_key: "send:stalled:1".into(),
                turn_id: "turn-stalled".into(),
                turn_generation: 1,
            },
            thread_id: "th-stalled".into(),
            text: "hello".into(),
            replay: None,
        };
        let deliver_adapter = adapter_a.clone();
        let deliver_launch = launch_a.clone();
        let deliver_task =
            tokio::spawn(
                async move { deliver_adapter.deliver_turn(&deliver_launch, &turn_a).await },
            );
        accepted_post.notified().await;

        let term_res = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            adapter_a.terminate(&launch_a),
        )
        .await
        .expect("terminate must abort stalled POST promptly");
        assert_eq!(term_res, Ok(TerminateOutcome::Unbound));
        let deliver_res = deliver_task.await.expect("deliver task joined");
        assert!(
            matches!(deliver_res, Err(PoolError::TurnRejected(_))),
            "stalled POST must be rejected when terminated before headers: {deliver_res:?}"
        );
        hold_socket.notify_one();
        let _ = stalled_server.await;

        // Part B: active streaming SSE turn with slow observer — terminate must NOT return Unbound until observer finishes.
        struct SlowObserver {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
            settled: Arc<AtomicBool>,
        }
        impl TurnObserver for SlowObserver {
            fn on_usage<'a>(
                &'a self,
                _agent_id: &'a str,
                _sample: akort_daemon::mcp::advisories::UsageSample,
            ) -> Io<'a, ()> {
                Box::pin(async {})
            }

            fn on_file_edit<'a>(
                &'a self,
                _agent_id: &'a str,
                _path: &'a str,
                _lines_changed: u64,
            ) -> Io<'a, ()> {
                Box::pin(async {})
            }

            fn on_command<'a>(
                &'a self,
                _agent_id: &'a str,
                _sample: akort_daemon::mcp::advisories::CommandSample,
            ) -> Io<'a, ()> {
                Box::pin(async {})
            }

            fn on_turn_settled<'a>(
                &'a self,
                _agent_id: &'a str,
                _attempt: &'a TurnAttempt,
                _outcome: TurnOutcome,
            ) -> Io<'a, ()> {
                Box::pin(async move {
                    self.entered.notify_one();
                    self.release.notified().await;
                    self.settled.store(true, Ordering::SeqCst);
                })
            }
        }

        let stream_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind stream");
        let stream_addr = stream_listener.local_addr().expect("stream addr");
        let stream_hold = Arc::new(tokio::sync::Notify::new());
        let stream_hold_srv = stream_hold.clone();
        let stream_server = tokio::spawn(async move {
            let (mut socket, _) = stream_listener.accept().await.expect("accept stream");
            let mut buf = [0u8; 512];
            let _ = socket.read(&mut buf).await;
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
            let _ = socket.write_all(headers.as_bytes()).await;
            let _ = socket.flush().await;
            stream_hold_srv.notified().await;
            drop(socket);
        });

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let settled = Arc::new(AtomicBool::new(false));
        let adapter_b = Arc::new(
            LocalOpenAiV1::new(LocalV1Config {
                base_url: Some(format!("http://{stream_addr}/v1")),
                request_timeout: std::time::Duration::from_secs(30),
                ..LocalV1Config::default()
            })
            .with_observer(Arc::new(SlowObserver {
                entered: entered.clone(),
                release: release.clone(),
                settled: settled.clone(),
            })),
        );
        let launch_b = spawn_fresh(adapter_b.as_ref(), &session).await;
        let turn_b = TurnRequest {
            attempt: TurnAttempt {
                intent_key: "send:stream:1".into(),
                turn_id: "turn-stream".into(),
                turn_generation: 1,
            },
            thread_id: "th-stream".into(),
            text: "stream".into(),
            replay: None,
        };
        adapter_b
            .deliver_turn(&launch_b, &turn_b)
            .await
            .expect("accepted stream");

        let term_adapter = adapter_b.clone();
        let term_launch = launch_b.clone();
        let term_task = tokio::spawn(async move { term_adapter.terminate(&term_launch).await });
        entered.notified().await;
        assert!(
            !term_task.is_finished(),
            "terminate must NOT return Unbound while observer callback is still running"
        );
        assert!(!settled.load(Ordering::SeqCst));
        release.notify_one();
        let term_res = tokio::time::timeout(std::time::Duration::from_secs(5), term_task)
            .await
            .expect("terminate finishes once observer completes")
            .expect("join");
        assert_eq!(term_res, Ok(TerminateOutcome::Unbound));
        assert!(
            settled.load(Ordering::SeqCst),
            "observer must have completely settled before Unbound returned"
        );
        stream_hold.notify_one();
        let _ = stream_server.await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn h1_replacement_local_v1_not_running_never_proves_text_cancel_exit() {
        use akort_daemon::harness::adapters::local_v1::{LocalOpenAiV1, LocalV1Config};
        use akort_daemon::harness::runner::PoolRunner;
        use akort_daemon::harness::settle::TurnLedger;
        use akort_daemon::mission::{OUTBOX_KIND_CANCEL_TURN, cancel_intent_key};
        use akort_daemon::state::{
            ActiveAttempt, AttemptDaemon, AttemptKey, AttemptKind, AttemptPhase,
        };

        let dir = TestDir::new("h1-replacement-local-v1");
        let clock = common::clock();
        let daemon = AkortDaemon::open(
            DaemonConfig::new(dir.path())
                .with_environment(akort_daemon::fixture::ids::ENV_LOCAL, "local")
                .with_clock(clock.clone()),
        )
        .expect("open daemon");
        seed_agent(&daemon, "a1", v1::AgentState::Running).await;
        let session = SessionKey {
            agent_id: "a1".into(),
            harness_key: "local-v1".into(),
            provider_key: "local".into(),
            account_key: "acct".into(),
        };
        let owner_adapter = Arc::new(LocalOpenAiV1::new(unused_endpoint()));
        let launch = spawn_fresh(owner_adapter.as_ref(), &session).await;
        let attempt = ActiveAttempt {
            intent_key: "send:h1:1".into(),
            turn_id: "turn-h1".into(),
            turn_generation: 1,
            pin_generation: 1,
            session_gen: 1,
            session_bind_token: launch.session_bind_token.clone(),
            key: AttemptKey {
                harness_key: session.harness_key.clone(),
                provider_key: session.provider_key.clone(),
                account_key: session.account_key.clone(),
            },
            kind: AttemptKind::Send,
            phase: AttemptPhase::Accepted {
                provider_turn_id: Some("pt-h1".into()),
            },
        };
        let cancel_key = cancel_intent_key(&attempt.intent_key);
        let current_inst = akort_daemon::daemon::DaemonInstance::current()
            .expect("current daemon instance")
            .encode();
        let (s_clone, l_clone, a_clone, c_clone, inst) = (
            session.clone(),
            launch.clone(),
            attempt.clone(),
            cancel_key.clone(),
            current_inst,
        );
        store::write(&daemon, move |tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", "a1", 1)),
                thread_id: "th-a1".into(),
                state: Some(v1::AgentState::Running as i32),
                ..Default::default()
            });
            let meta = tx.internal().agents.entry("a1".into()).or_default();
            meta.turn_id = a_clone.turn_id.clone();
            meta.turn_generation = a_clone.turn_generation;
            meta.turn_settled = false;
            meta.active_attempt = Some(a_clone.clone());
            meta.attempt_daemon = Some(AttemptDaemon {
                intent_key: a_clone.intent_key.clone(),
                turn_id: a_clone.turn_id.clone(),
                turn_generation: a_clone.turn_generation,
                instance: inst,
                in_process: true,
            });
            store::put_live_pin(tx, &s_clone);
            let warm = store::create_warm(tx, &s_clone, &l_clone, 0)?;
            store::hold_for_recovery(tx, &s_clone, warm.fence())?;
            tx.sql.execute(
                "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                 VALUES (?1, ?2, 'agents', 'a1', 'corrupt-text-cancel', 'pending', 0)",
                rusqlite::params![c_clone, OUTBOX_KIND_CANCEL_TURN],
            )?;
            tx.internal()
                .uncertain_outbox_intents
                .insert(c_clone, "undecodable outbox payload".into());
            Ok(())
        })
        .await
        .expect("seed held TEXT cancel");

        let resumed = daemon
            .submit(
                &common::owner(),
                v1::ResumeAgentRequest {
                    meta: common::meta(common::entity("a1"), 0),
                    ..Default::default()
                },
            )
            .await
            .expect("owner resume");
        common::assert_accepted(&resumed);

        // Replacement LocalOpenAiV1 does NOT own `launch`: its `NotRunning` must NEVER prove exit!
        let replacement = Arc::new(LocalOpenAiV1::new(LocalV1Config::default()));
        let rep_registry =
            akort_daemon::harness::pool::RuntimeTable::empty().with(replacement.clone());
        let rep_hib = Arc::new(
            Hibernator::new(
                daemon.clone(),
                Arc::new(FakeSampler::new(10.0)),
                clock.clone(),
                Arc::new(akort_daemon::process::ProcfsHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter("local-v1", replacement),
        );
        let rep_runner = PoolRunner::new(
            daemon.clone(),
            &rep_registry,
            rep_hib.clone(),
            Arc::new(TurnLedger::manual(daemon.clone())),
        );
        daemon
            .drain_agent_outbox_gated(&rep_runner, rep_hib)
            .await
            .expect("drain with replacement");
        assert_eq!(
            get(&daemon, &session).await.state,
            HandleState::RecoveryHold,
            "replacement LocalOpenAiV1 NotRunning must NEVER settle a TEXT cancel"
        );
        let cancel_state: String = daemon
            .query_ledger({
                let key = cancel_key.clone();
                move |conn| {
                    Ok(conn.query_row(
                        "SELECT state FROM outbox WHERE intent_key = ?1",
                        [&key],
                        |row| row.get(0),
                    )?)
                }
            })
            .await
            .expect("cancel state");
        assert_eq!(cancel_state, "pending");

        // Now run with the OWNING LocalOpenAiV1 adapter: it proves termination via `Unbound`!
        let own_registry =
            akort_daemon::harness::pool::RuntimeTable::empty().with(owner_adapter.clone());
        let own_hib = Arc::new(
            Hibernator::new(
                daemon.clone(),
                Arc::new(FakeSampler::new(10.0)),
                clock,
                Arc::new(akort_daemon::process::ProcfsHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter("local-v1", owner_adapter),
        );
        let own_runner = PoolRunner::new(
            daemon.clone(),
            &own_registry,
            own_hib.clone(),
            Arc::new(TurnLedger::manual(daemon.clone())),
        );
        daemon
            .drain_agent_outbox_gated(&own_runner, own_hib)
            .await
            .expect("drain with owner adapter");
        assert_eq!(
            get(&daemon, &session).await.state,
            HandleState::Hibernated,
            "owning LocalOpenAiV1 Unbound settles the TEXT cancel and releases cold"
        );
        let cancel_state: String = daemon
            .query_ledger(move |conn| {
                Ok(conn.query_row(
                    "SELECT state FROM outbox WHERE intent_key = ?1",
                    [&cancel_key],
                    |row| row.get(0),
                )?)
            })
            .await
            .expect("cancel state");
        assert_eq!(cancel_state, "done");
        assert!(
            daemon.read(|s| s.internal.agents["a1"].active_attempt.is_none()),
            "open attempt settled once owning adapter unbound it"
        );
    }

    #[tokio::test]
    async fn h1_text_cancel_stamped_by_live_other_daemon_never_settles() {
        use akort_daemon::daemon::{DaemonInstance, instance_gone};
        use akort_daemon::mission::{OUTBOX_KIND_CANCEL_TURN, cancel_intent_key};
        use akort_daemon::state::{
            ActiveAttempt, AttemptDaemon, AttemptKey, AttemptKind, AttemptPhase,
        };

        let dir = TestDir::new("h1-live-other-daemon-cancel");
        let daemon = AkortDaemon::open(DaemonConfig::new(dir.path())).expect("open daemon");
        seed_agent(&daemon, "a1", v1::AgentState::Running).await;
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
        struct ToggleHost(Arc<std::sync::atomic::AtomicBool>);
        impl ProcessHost for ToggleHost {
            fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
                if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                    Liveness::Alive
                } else {
                    Liveness::Exited
                }
            }
        }
        let host = ToggleHost(alive.clone());
        let other = DaemonInstance {
            pid: 424242,
            start_identity: "procfs:boot-other:999".into(),
        };
        let session = SessionKey {
            agent_id: "a1".into(),
            harness_key: "local-v1".into(),
            provider_key: "local".into(),
            account_key: "acct".into(),
        };
        let attempt = ActiveAttempt {
            intent_key: "send:h1:other".into(),
            turn_id: "turn-other".into(),
            turn_generation: 1,
            pin_generation: 1,
            session_gen: 1,
            session_bind_token: "tok-other".into(),
            key: AttemptKey {
                harness_key: session.harness_key.clone(),
                provider_key: session.provider_key.clone(),
                account_key: session.account_key.clone(),
            },
            kind: AttemptKind::Send,
            phase: AttemptPhase::Accepted {
                provider_turn_id: None,
            },
        };
        let cancel_key = cancel_intent_key(&attempt.intent_key);
        let (a_clone, c_clone, other_enc) = (attempt.clone(), cancel_key.clone(), other.encode());
        store::write(&daemon, move |tx| {
            let meta = tx.internal().agents.entry("a1".into()).or_default();
            meta.active_attempt = Some(a_clone.clone());
            meta.attempt_daemon = Some(AttemptDaemon {
                intent_key: a_clone.intent_key.clone(),
                turn_id: a_clone.turn_id.clone(),
                turn_generation: a_clone.turn_generation,
                instance: other_enc,
                in_process: true,
            });
            tx.sql.execute(
                "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                 VALUES (?1, ?2, 'agents', 'a1', 'corrupt-text-cancel', 'pending', 0)",
                rusqlite::params![c_clone, OUTBOX_KIND_CANCEL_TURN],
            )?;
            tx.internal()
                .uncertain_outbox_intents
                .insert(c_clone, "undecodable outbox payload".into());
            Ok(())
        })
        .await
        .expect("seed other-daemon cancel");

        let current_inst = DaemonInstance {
            pid: 111111,
            start_identity: "procfs:boot-current:111".into(),
        }
        .encode();
        let (s_probe, inst) = (session.clone(), current_inst.clone());
        let while_alive = store::write(&daemon, move |tx| {
            store::owner_settles_on(tx, &s_probe, &inst, &|enc| instance_gone(enc, &host), None)
        })
        .await
        .expect("check while alive");
        assert!(
            while_alive.is_none(),
            "TEXT cancel for an in-process attempt stamped by a live other daemon must NOT settle: {while_alive:?}"
        );

        alive.store(false, std::sync::atomic::Ordering::SeqCst);
        let host_after = ToggleHost(alive);
        let (s_probe, inst) = (session.clone(), current_inst);
        let after_exit = store::write(&daemon, move |tx| {
            store::owner_settles_on(
                tx,
                &s_probe,
                &inst,
                &|enc| instance_gone(enc, &host_after),
                None,
            )
        })
        .await
        .expect("check after exit");
        assert!(
            after_exit
                .as_ref()
                .is_some_and(|settles| settles.process_exit_proven),
            "once the stamped process verifiably exits, Owner recovery proves exit and may settle the TEXT cancel: {after_exit:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn h2_rebuilding_hibernator_in_original_daemon_never_settles_live_acked_seed() {
        use akort_daemon::state::{
            ActiveAttempt, AttemptDaemon, AttemptKey, AttemptKind, AttemptPhase,
        };

        let dir = TestDir::new("h2-rebuild-original-daemon-seed");
        let clock = common::clock();
        // Brand-new daemon: predecessors() is empty (so fresh_boot() is true in the original daemon!).
        let daemon = AkortDaemon::open(DaemonConfig::new(dir.path()).with_clock(clock.clone()))
            .expect("open daemon");
        seed_agent(&daemon, "a1", v1::AgentState::Running).await;
        let local = Arc::new(FakeAdapter::new("local-v1", RuntimeClass::InProcess));
        let session = SessionKey {
            agent_id: "a1".into(),
            harness_key: "local-v1".into(),
            provider_key: "local".into(),
            account_key: "acct".into(),
        };
        let launch = spawn_fresh(&*local, &session).await;
        let seed = ActiveAttempt {
            intent_key: "restart:h2:seed".into(),
            turn_id: "turn-h2-seed".into(),
            turn_generation: 1,
            pin_generation: 1,
            session_gen: 1,
            session_bind_token: launch.session_bind_token.clone(),
            key: AttemptKey {
                harness_key: session.harness_key.clone(),
                provider_key: session.provider_key.clone(),
                account_key: session.account_key.clone(),
            },
            kind: AttemptKind::Seed,
            phase: AttemptPhase::Accepted {
                provider_turn_id: Some("seed-ack-h2".into()),
            },
        };
        let current_inst = akort_daemon::daemon::DaemonInstance::current()
            .expect("current daemon instance")
            .encode();
        let (s_clone, l_clone, seed_clone, inst) =
            (session.clone(), launch.clone(), seed.clone(), current_inst);
        store::write(&daemon, move |tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", "a1", 1)),
                thread_id: "th-a1".into(),
                state: Some(v1::AgentState::Running as i32),
                ..Default::default()
            });
            store::put_live_pin(tx, &s_clone);
            store::create_warm(tx, &s_clone, &l_clone, 0)?;
            let meta = tx.internal().agents.entry("a1".into()).or_default();
            meta.turn_id = seed_clone.turn_id.clone();
            meta.turn_generation = seed_clone.turn_generation;
            meta.turn_settled = false;
            meta.active_attempt = Some(seed_clone.clone());
            meta.attempt_daemon = Some(AttemptDaemon {
                intent_key: seed_clone.intent_key.clone(),
                turn_id: seed_clone.turn_id.clone(),
                turn_generation: seed_clone.turn_generation,
                instance: inst,
                in_process: true,
            });
            Ok(())
        })
        .await
        .expect("seed acked in-process seed");

        // Rebuild the Hibernator in the SAME original daemon while the seed is still live.
        let rebuilt = Hibernator::new(
            daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            clock,
            Arc::new(akort_daemon::process::ProcfsHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter("local-v1", local);
        let outcomes = rebuilt.reconcile_on_boot().await.expect("reconcile");
        assert_eq!(
            outcomes,
            vec![(session.clone(), Reconciled::RecoveryHold)],
            "rebuilding the hibernator in the original daemon must NEVER settle a live acked seed"
        );
        assert_eq!(
            daemon.read(|s| s.internal.agents["a1"].active_attempt.clone()),
            Some(seed),
            "live acked seed stays open when absence is not proven inside the settlement tx"
        );
    }

    #[tokio::test]
    async fn h2_ambiguous_effects_hold_without_consuming_boot_absence() {
        use akort_daemon::daemon::DaemonInstance;
        use akort_daemon::state::{
            ActiveAttempt, AttemptDaemon, AttemptKey, AttemptKind, AttemptPhase,
        };

        let dir = TestDir::new("h2-ambiguous-effects-preserve-absence");
        let clock = common::clock();
        let dead = DaemonInstance {
            pid: 999999,
            start_identity: "procfs:dead-boot:1".into(),
        };
        let daemon = AkortDaemon::open(DaemonConfig::new(dir.path()).with_clock(clock.clone()))
            .expect("open daemon");
        let local = Arc::new(FakeAdapter::new("local-v1", RuntimeClass::InProcess));
        let session_a = SessionKey {
            agent_id: "a1".into(),
            harness_key: "local-v1".into(),
            provider_key: "local".into(),
            account_key: "acct-a".into(),
        };
        let session_b = SessionKey {
            agent_id: "a1".into(),
            harness_key: "local-v1".into(),
            provider_key: "local".into(),
            account_key: "acct-b".into(),
        };
        let launch_a = spawn_fresh(&*local, &session_a).await;
        let launch_b = spawn_fresh(&*local, &session_b).await;
        let seed = ActiveAttempt {
            intent_key: "restart:h2:ambiguous".into(),
            turn_id: "turn-h2-ambiguous".into(),
            turn_generation: 1,
            pin_generation: 1,
            session_gen: 1,
            session_bind_token: launch_a.session_bind_token.clone(),
            key: AttemptKey {
                harness_key: session_a.harness_key.clone(),
                provider_key: session_a.provider_key.clone(),
                account_key: session_a.account_key.clone(),
            },
            kind: AttemptKind::Seed,
            phase: AttemptPhase::Accepted {
                provider_turn_id: Some("seed-ack-ambiguous".into()),
            },
        };
        let (sa, sb, la, lb, seed_clone, dead_enc) = (
            session_a.clone(),
            session_b.clone(),
            launch_a.clone(),
            launch_b.clone(),
            seed.clone(),
            dead.encode(),
        );
        store::write(&daemon, move |tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", "a1", 1)),
                thread_id: "th-a1".into(),
                state: Some(v1::AgentState::Running as i32),
                ..Default::default()
            });
            store::put_live_pin(tx, &sa);
            store::create_warm(tx, &sa, &la, 0)?;
            store::create_warm(tx, &sb, &lb, 0)?;
            let meta = tx.internal().agents.entry("a1".into()).or_default();
            meta.turn_id = seed_clone.turn_id.clone();
            meta.turn_generation = seed_clone.turn_generation;
            meta.turn_settled = false;
            meta.active_attempt = Some(seed_clone.clone());
            meta.attempt_daemon = Some(AttemptDaemon {
                intent_key: seed_clone.intent_key.clone(),
                turn_id: seed_clone.turn_id.clone(),
                turn_generation: seed_clone.turn_generation,
                instance: dead_enc,
                in_process: true,
            });
            // Claimed effect with two sessions on agent "a1" makes attribution ambiguous (`settle_interrupted_effects` returns None).
            tx.sql.execute(
                "INSERT INTO effect_ledger (effect_key, mission_id, target_kind, target_id, claim_generation, state, claimed_cursor)
                 VALUES ('eff-ambiguous-1', 'm', 'agents', 'a1', 1, 'claimed', 1)",
                [],
            )?;
            Ok(())
        })
        .await
        .expect("seed ambiguous effects");

        let hib = Hibernator::new(
            daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            clock,
            Arc::new(ExitedHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter("local-v1", local);
        let outcomes = hib.reconcile_on_boot().await.expect("reconcile");
        assert!(
            outcomes.contains(&(session_a.clone(), Reconciled::RecoveryHold)),
            "ambiguous effects must hold the seed: {outcomes:?}"
        );
        assert_eq!(
            daemon.read(|s| s.internal.agents["a1"].active_attempt.clone()),
            Some(seed.clone()),
            "seed remains open"
        );
        assert_eq!(
            daemon.read(|s| s.internal.agents["a1"].boot_absence.clone()),
            Some(seed),
            "holding on ambiguous effects must NOT consume boot_absence"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn h3_procfs_less_flock_instance_recovers_across_real_restart() {
        use akort_daemon::daemon::DaemonInstance;
        use akort_daemon::state::{
            ActiveAttempt, AttemptDaemon, AttemptKey, AttemptKind, AttemptPhase,
        };

        let dir = TestDir::new("h3-real-restart-flock");
        let flock_dir = TestDir::new("h3-real-restart-flock-dir");
        let clock = common::clock();
        let (flock_inst, lease) =
            DaemonInstance::new_flock_in(flock_dir.path()).expect("mint private flock identity");
        let session = SessionKey {
            agent_id: "a1".into(),
            harness_key: "local-v1".into(),
            provider_key: "local".into(),
            account_key: "acct".into(),
        };
        let local1 = Arc::new(FakeAdapter::new("local-v1", RuntimeClass::InProcess));
        let launch = spawn_fresh(&*local1, &session).await;
        let seed = ActiveAttempt {
            intent_key: "restart:h3:flock".into(),
            turn_id: "turn-h3-flock".into(),
            turn_generation: 1,
            pin_generation: 1,
            session_gen: 1,
            session_bind_token: launch.session_bind_token.clone(),
            key: AttemptKey {
                harness_key: session.harness_key.clone(),
                provider_key: session.provider_key.clone(),
                account_key: session.account_key.clone(),
            },
            kind: AttemptKind::Seed,
            phase: AttemptPhase::Accepted {
                provider_turn_id: Some("seed-ack-flock".into()),
            },
        };

        // 1. Daemon 1 runs with its procfs-less `flock:v1:` identity, then releases the store lock while its process lease stays alive.
        {
            let d1 = AkortDaemon::open(
                DaemonConfig::new(dir.path())
                    .with_clock(clock.clone())
                    .with_process(flock_inst.clone()),
            )
            .expect("open daemon 1");
            let (s_clone, l_clone, seed_clone, inst_enc) = (
                session.clone(),
                launch.clone(),
                seed.clone(),
                flock_inst.encode(),
            );
            store::write(&d1, move |tx| {
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", "a1", 1)),
                    thread_id: "th-a1".into(),
                    state: Some(v1::AgentState::Running as i32),
                    ..Default::default()
                });
                store::put_live_pin(tx, &s_clone);
                store::create_warm(tx, &s_clone, &l_clone, 0)?;
                let meta = tx.internal().agents.entry("a1".into()).or_default();
                meta.turn_id = seed_clone.turn_id.clone();
                meta.turn_generation = seed_clone.turn_generation;
                meta.turn_settled = false;
                meta.active_attempt = Some(seed_clone.clone());
                meta.attempt_daemon = Some(AttemptDaemon {
                    intent_key: seed_clone.intent_key.clone(),
                    turn_id: seed_clone.turn_id.clone(),
                    turn_generation: seed_clone.turn_generation,
                    instance: inst_enc,
                    in_process: true,
                });
                Ok(())
            })
            .await
            .expect("seed flock attempt");
            d1.shutdown();
        }

        // 2. Daemon 2 opens the store while Daemon 1's flock lease is still held (alive): must hold!
        {
            let d2 = AkortDaemon::open(DaemonConfig::new(dir.path()).with_clock(clock.clone()))
                .expect("open daemon 2");
            let local2 = Arc::new(FakeAdapter::new("local-v1", RuntimeClass::InProcess));
            let hib2 = Hibernator::new(
                d2.clone(),
                Arc::new(FakeSampler::new(10.0)),
                clock.clone(),
                Arc::new(akort_daemon::process::ProcfsHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter("local-v1", local2);
            let outcomes = hib2.reconcile_on_boot().await.expect("boot 2");
            assert_eq!(
                outcomes,
                vec![(session.clone(), Reconciled::RecoveryHold)],
                "live flock predecessor must stay held across store reopen"
            );
            assert_eq!(
                d2.read(|s| s.internal.agents["a1"].active_attempt.clone()),
                Some(seed.clone())
            );
            // Reset handle back to Warm to simulate Daemon 3 opening after real process exit.
            let s_reset = session.clone();
            store::write(&d2, move |tx| {
                let mut row = store::load(tx.sql, &s_reset)?.expect("handle");
                row.state = HandleState::Warm;
                store::put_handle(tx, &row)?;
                Ok(())
            })
            .await
            .expect("reset warm");
            d2.shutdown();
        }

        // 3. Daemon 1's process exits (kernel releases flock lease): Daemon 3 automatically proves exit and recovers!
        drop(lease);
        let d3 = AkortDaemon::open(DaemonConfig::new(dir.path()).with_clock(clock.clone()))
            .expect("open daemon 3");
        let local3 = Arc::new(FakeAdapter::new("local-v1", RuntimeClass::InProcess));
        let hib3 = Hibernator::new(
            d3.clone(),
            Arc::new(FakeSampler::new(10.0)),
            clock,
            Arc::new(akort_daemon::process::ProcfsHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter("local-v1", local3);
        let recovered = hib3.reconcile_on_boot().await.expect("boot 3");
        assert_eq!(
            recovered,
            vec![(session.clone(), Reconciled::SeedSettledInterrupted)],
            "procfs-less flock identity recovers automatically across a real restart once exited"
        );
        assert_eq!(
            d3.read(|s| s.internal.agents["a1"].active_attempt.clone()),
            None
        );
        d3.shutdown();
    }

    #[tokio::test]
    async fn h3_legacy_uuid_recovers_via_observed_boot_reboot_and_clean_drain() {
        use akort_daemon::daemon::DaemonInstance;
        use akort_daemon::harness::adapters::local_v1::{LocalOpenAiV1, LocalV1Config};
        use akort_daemon::state::{
            ActiveAttempt, AttemptDaemon, AttemptKey, AttemptKind, AttemptPhase,
        };

        // Part A: pre-upgrade bare legacy UUID without handoff holds on boot #1 and same-boot restart, then recovers after OS reboot.
        let dir = TestDir::new("h3-legacy-observed-boot");
        let clock = common::clock();
        let daemon = AkortDaemon::open(DaemonConfig::new(dir.path()).with_clock(clock.clone()))
            .expect("open daemon");
        let local = Arc::new(FakeAdapter::new("local-v1", RuntimeClass::InProcess));
        let session = SessionKey {
            agent_id: "a1".into(),
            harness_key: "local-v1".into(),
            provider_key: "local".into(),
            account_key: "acct".into(),
        };
        let launch = spawn_fresh(&*local, &session).await;
        let legacy_uuid = uuid::Uuid::now_v7().to_string();
        assert!(DaemonInstance::is_legacy_uuid(&legacy_uuid));
        let seed = ActiveAttempt {
            intent_key: "restart:h3:legacy".into(),
            turn_id: "turn-h3-legacy".into(),
            turn_generation: 1,
            pin_generation: 1,
            session_gen: 1,
            session_bind_token: launch.session_bind_token.clone(),
            key: AttemptKey {
                harness_key: session.harness_key.clone(),
                provider_key: session.provider_key.clone(),
                account_key: session.account_key.clone(),
            },
            kind: AttemptKind::Seed,
            phase: AttemptPhase::Accepted {
                provider_turn_id: Some("seed-ack-h3".into()),
            },
        };
        let (s_clone, l_clone, seed_clone, legacy_clone) = (
            session.clone(),
            launch.clone(),
            seed.clone(),
            legacy_uuid.clone(),
        );
        store::write(&daemon, move |tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", "a1", 1)),
                thread_id: "th-a1".into(),
                state: Some(v1::AgentState::Running as i32),
                ..Default::default()
            });
            store::put_live_pin(tx, &s_clone);
            store::create_warm(tx, &s_clone, &l_clone, 0)?;
            let meta = tx.internal().agents.entry("a1".into()).or_default();
            meta.turn_id = seed_clone.turn_id.clone();
            meta.turn_generation = seed_clone.turn_generation;
            meta.turn_settled = false;
            meta.active_attempt = Some(seed_clone.clone());
            meta.attempt_daemon = Some(AttemptDaemon {
                intent_key: seed_clone.intent_key.clone(),
                turn_id: seed_clone.turn_id.clone(),
                turn_generation: seed_clone.turn_generation,
                instance: legacy_clone,
                in_process: true,
            });
            Ok(())
        })
        .await
        .expect("seed legacy UUID attempt");

        // Boot 1 on boot-A: observes legacy UUID and stays held.
        let hib_boot1 = Hibernator::new(
            daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            clock.clone(),
            Arc::new(akort_daemon::process::ProcfsHost),
        )
        .with_boot_id(Some("boot-A".into()))
        .with_launch_specs(test_specs())
        .with_adapter("local-v1", local.clone());
        assert_eq!(
            hib_boot1.reconcile_on_boot().await.expect("boot 1"),
            vec![(session.clone(), Reconciled::RecoveryHold)]
        );
        assert_eq!(
            daemon.read(|s| s.internal.agents["a1"].active_attempt.clone()),
            Some(seed.clone())
        );

        // Same-boot restart (still boot-A): MUST still hold.
        let s_reset = session.clone();
        store::write(&daemon, move |tx| {
            let mut row = store::load(tx.sql, &s_reset)?.expect("handle");
            row.state = HandleState::Warm;
            store::put_handle(tx, &row)?;
            Ok(())
        })
        .await
        .expect("reset warm");
        assert_eq!(
            hib_boot1.reconcile_on_boot().await.expect("same boot"),
            vec![(session.clone(), Reconciled::RecoveryHold)]
        );

        // Real OS reboot (boot-B != boot-A): boot proves legacy UUID process died with boot-A and recovers!
        let s_reset = session.clone();
        store::write(&daemon, move |tx| {
            let mut row = store::load(tx.sql, &s_reset)?.expect("handle");
            row.state = HandleState::Warm;
            store::put_handle(tx, &row)?;
            Ok(())
        })
        .await
        .expect("reset warm");
        let hib_boot2 = Hibernator::new(
            daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            clock.clone(),
            Arc::new(akort_daemon::process::ProcfsHost),
        )
        .with_boot_id(Some("boot-B".into()))
        .with_launch_specs(test_specs())
        .with_adapter("local-v1", local);
        assert_eq!(
            hib_boot2.reconcile_on_boot().await.expect("after reboot"),
            vec![(session.clone(), Reconciled::SeedSettledInterrupted)]
        );
        assert_eq!(
            daemon.read(|s| s.internal.agents["a1"].active_attempt.clone()),
            None
        );
        daemon.shutdown();

        // Part B: authorized shutdown lifecycle (`Hibernator::drain`) terminates live LocalOpenAiV1 sessions and writes self CleanDrain for successor recovery.
        let dir_b = TestDir::new("h3-clean-drain-handoff");
        let owner_inst = DaemonInstance {
            pid: 555555,
            start_identity: "procfs:boot-drain:55".into(),
        };
        let successor_inst = DaemonInstance {
            pid: 666666,
            start_identity: "procfs:boot-drain:66".into(),
        };
        let seed_b = {
            let d1 = AkortDaemon::open(
                DaemonConfig::new(dir_b.path())
                    .with_clock(clock.clone())
                    .with_process(owner_inst.clone()),
            )
            .expect("open drain daemon 1");
            let adapter1 = Arc::new(LocalOpenAiV1::new(unused_endpoint()));
            let launch1 = spawn_fresh(adapter1.as_ref(), &session).await;
            let seed1 = ActiveAttempt {
                intent_key: "restart:h3:drain".into(),
                turn_id: "turn-h3-drain".into(),
                turn_generation: 1,
                pin_generation: 1,
                session_gen: 1,
                session_bind_token: launch1.session_bind_token.clone(),
                key: AttemptKey {
                    harness_key: session.harness_key.clone(),
                    provider_key: session.provider_key.clone(),
                    account_key: session.account_key.clone(),
                },
                kind: AttemptKind::Seed,
                phase: AttemptPhase::Accepted {
                    provider_turn_id: Some("seed-ack-drain".into()),
                },
            };
            let (s_clone, l_clone, seed_clone, inst_enc) = (
                session.clone(),
                launch1.clone(),
                seed1.clone(),
                owner_inst.encode(),
            );
            store::write(&d1, move |tx| {
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", "a1", 1)),
                    thread_id: "th-a1".into(),
                    state: Some(v1::AgentState::Running as i32),
                    ..Default::default()
                });
                store::put_live_pin(tx, &s_clone);
                store::create_warm(tx, &s_clone, &l_clone, 0)?;
                let meta = tx.internal().agents.entry("a1".into()).or_default();
                meta.turn_id = seed_clone.turn_id.clone();
                meta.turn_generation = seed_clone.turn_generation;
                meta.turn_settled = false;
                meta.active_attempt = Some(seed_clone.clone());
                meta.attempt_daemon = Some(AttemptDaemon {
                    intent_key: seed_clone.intent_key.clone(),
                    turn_id: seed_clone.turn_id.clone(),
                    turn_generation: seed_clone.turn_generation,
                    instance: inst_enc,
                    in_process: true,
                });
                Ok(())
            })
            .await
            .expect("seed drain attempt");
            let hib1 = Hibernator::new(
                d1.clone(),
                Arc::new(FakeSampler::new(10.0)),
                clock.clone(),
                Arc::new(AliveHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter("local-v1", adapter1.clone());
            let far = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            hib1.drain(far, far).await;
            d1.shutdown();
            seed1
        };

        let d2 = AkortDaemon::open(
            DaemonConfig::new(dir_b.path())
                .with_clock(clock.clone())
                .with_process(successor_inst),
        )
        .expect("open drain successor");
        let hib2 = Hibernator::new(
            d2.clone(),
            Arc::new(FakeSampler::new(10.0)),
            clock,
            Arc::new(AliveHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter(
            "local-v1",
            Arc::new(LocalOpenAiV1::new(LocalV1Config::default())),
        );
        assert_eq!(
            hib2.reconcile_on_boot().await.expect("successor boot"),
            vec![(session.clone(), Reconciled::SeedSettledInterrupted)],
            "authorized drain handoff lets successor settle cleanly: {seed_b:?}"
        );
        assert_eq!(
            d2.read(|s| s.internal.agents["a1"].active_attempt.clone()),
            None
        );
        d2.shutdown();
    }

    #[tokio::test]
    async fn h1_local_v1_terminate_waits_for_earlier_overlapping_observer_after_second_turn() {
        use akort_daemon::Io;
        use akort_daemon::harness::adapters::local_v1::{LocalOpenAiV1, LocalV1Config};
        use akort_daemon::harness::pool::{TurnAttempt, TurnObserver, TurnOutcome, TurnRequest};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        struct OverlappingObserver {
            t1_entered: Arc<tokio::sync::Notify>,
            t1_release: Arc<tokio::sync::Notify>,
            t1_done: Arc<AtomicBool>,
            t2_done: Arc<AtomicBool>,
        }
        impl TurnObserver for OverlappingObserver {
            fn on_usage<'a>(
                &'a self,
                _agent_id: &'a str,
                _sample: akort_daemon::mcp::advisories::UsageSample,
            ) -> Io<'a, ()> {
                Box::pin(async {})
            }
            fn on_file_edit<'a>(
                &'a self,
                _agent_id: &'a str,
                _path: &'a str,
                _lines_changed: u64,
            ) -> Io<'a, ()> {
                Box::pin(async {})
            }
            fn on_command<'a>(
                &'a self,
                _agent_id: &'a str,
                _sample: akort_daemon::mcp::advisories::CommandSample,
            ) -> Io<'a, ()> {
                Box::pin(async {})
            }
            fn on_turn_settled<'a>(
                &'a self,
                _agent_id: &'a str,
                attempt: &'a TurnAttempt,
                _outcome: TurnOutcome,
            ) -> Io<'a, ()> {
                let is_t1 = attempt.intent_key == "send:overlap:1";
                Box::pin(async move {
                    if is_t1 {
                        self.t1_entered.notify_one();
                        self.t1_release.notified().await;
                        self.t1_done.store(true, Ordering::SeqCst);
                    } else {
                        self.t2_done.store(true, Ordering::SeqCst);
                    }
                })
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let t2_hold = Arc::new(tokio::sync::Notify::new());
        let t2_hold_srv = t2_hold.clone();
        let req_count = Arc::new(AtomicUsize::new(0));
        let req_count_srv = req_count.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let n = req_count_srv.fetch_add(1, Ordering::SeqCst);
                let hold = t2_hold_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    if n == 0 {
                        // Turn 1 completes immediately so `session.active` clears while Turn 1's observer stays blocked.
                        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                        let _ = socket.flush().await;
                    } else {
                        // Turn 2 stays open streaming until cancelled.
                        let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
                        let _ = socket.write_all(headers.as_bytes()).await;
                        let _ = socket.flush().await;
                        hold.notified().await;
                    }
                });
            }
        });

        let t1_entered = Arc::new(tokio::sync::Notify::new());
        let t1_release = Arc::new(tokio::sync::Notify::new());
        let t1_done = Arc::new(AtomicBool::new(false));
        let t2_done = Arc::new(AtomicBool::new(false));
        let adapter = Arc::new(
            LocalOpenAiV1::new(LocalV1Config {
                base_url: Some(format!("http://{addr}/v1")),
                request_timeout: std::time::Duration::from_secs(30),
                ..LocalV1Config::default()
            })
            .with_observer(Arc::new(OverlappingObserver {
                t1_entered: t1_entered.clone(),
                t1_release: t1_release.clone(),
                t1_done: t1_done.clone(),
                t2_done: t2_done.clone(),
            })),
        );
        let session = SessionKey {
            agent_id: "a-overlap".into(),
            harness_key: "local-v1".into(),
            provider_key: "local".into(),
            account_key: "acct".into(),
        };
        let launch = spawn_fresh(adapter.as_ref(), &session).await;

        adapter
            .deliver_turn(
                &launch,
                &TurnRequest {
                    attempt: TurnAttempt {
                        intent_key: "send:overlap:1".into(),
                        turn_id: "turn-1".into(),
                        turn_generation: 1,
                    },
                    thread_id: "th-overlap".into(),
                    text: "first".into(),
                    replay: None,
                },
            )
            .await
            .expect("deliver turn 1");
        // Wait until Turn 1 has cleared `session.active` and entered its slow observer.
        t1_entered.notified().await;

        // Start Turn 2 while Turn 1's observer callback is still running.
        adapter
            .deliver_turn(
                &launch,
                &TurnRequest {
                    attempt: TurnAttempt {
                        intent_key: "send:overlap:2".into(),
                        turn_id: "turn-2".into(),
                        turn_generation: 2,
                    },
                    thread_id: "th-overlap".into(),
                    text: "second".into(),
                    replay: None,
                },
            )
            .await
            .expect("deliver turn 2");

        let term_adapter = adapter.clone();
        let term_launch = launch.clone();
        let term_task = tokio::spawn(async move { term_adapter.terminate(&term_launch).await });

        // Wait until Turn 2's fast observer has settled; terminate MUST still wait for Turn 1's observer.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !t2_done.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "turn 2 never settled on cancel"
            );
            tokio::task::yield_now().await;
        }
        assert!(
            !term_task.is_finished(),
            "terminate must NOT return Unbound while earlier turn 1 observer is still running"
        );
        assert!(!t1_done.load(Ordering::SeqCst));

        t1_release.notify_one();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), term_task)
            .await
            .expect("terminate finishes once turn 1 observer completes")
            .expect("join");
        assert_eq!(outcome, Ok(TerminateOutcome::Unbound));
        assert!(t1_done.load(Ordering::SeqCst));
        assert!(t2_done.load(Ordering::SeqCst));
        t2_hold.notify_one();
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn h1_owner_recovery_rejects_unbound_proof_for_mismatched_gen_or_bind_token() {
        use akort_daemon::harness::adapters::local_v1::LocalOpenAiV1;
        use akort_daemon::harness::runner::PoolRunner;
        use akort_daemon::harness::settle::TurnLedger;
        use akort_daemon::state::{
            ActiveAttempt, AttemptDaemon, AttemptKey, AttemptKind, AttemptPhase,
        };

        let dir = TestDir::new("h1-mismatched-binding-proof");
        let clock = common::clock();
        let daemon = AkortDaemon::open(
            DaemonConfig::new(dir.path())
                .with_environment(akort_daemon::fixture::ids::ENV_LOCAL, "local")
                .with_clock(clock.clone()),
        )
        .expect("open daemon");
        seed_agent(&daemon, "a1", v1::AgentState::Running).await;
        let session = SessionKey {
            agent_id: "a1".into(),
            harness_key: "local-v1".into(),
            provider_key: "local".into(),
            account_key: "acct".into(),
        };
        let adapter = Arc::new(LocalOpenAiV1::new(unused_endpoint()));
        let launch = spawn_fresh(adapter.as_ref(), &session).await;
        // Pre-unbind `launch` so `adapter.terminate(&launch)` returns `Ok(Unbound)` from retry history.
        assert_eq!(
            adapter.terminate(&launch).await.expect("pre-unbind"),
            TerminateOutcome::Unbound
        );

        // Held attempt names a DIFFERENT bind token than `handle`/`launch` (same daemon process).
        let mismatched = ActiveAttempt {
            intent_key: "send:mismatch:1".into(),
            turn_id: "turn-mismatch".into(),
            turn_generation: 1,
            pin_generation: 1,
            session_gen: 1,
            session_bind_token: "other-live-bind-token".into(),
            key: AttemptKey {
                harness_key: session.harness_key.clone(),
                provider_key: session.provider_key.clone(),
                account_key: session.account_key.clone(),
            },
            kind: AttemptKind::Send,
            phase: AttemptPhase::Accepted {
                provider_turn_id: None,
            },
        };
        let current_inst = akort_daemon::daemon::DaemonInstance::current()
            .expect("current daemon instance")
            .encode();
        let (s_clone, l_clone, a_clone) = (session.clone(), launch.clone(), mismatched.clone());
        store::write(&daemon, move |tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", "a1", 1)),
                thread_id: "th-a1".into(),
                state: Some(v1::AgentState::Running as i32),
                ..Default::default()
            });
            let meta = tx.internal().agents.entry("a1".into()).or_default();
            meta.turn_id = a_clone.turn_id.clone();
            meta.turn_generation = a_clone.turn_generation;
            meta.turn_settled = false;
            meta.active_attempt = Some(a_clone.clone());
            meta.attempt_daemon = Some(AttemptDaemon {
                intent_key: a_clone.intent_key.clone(),
                turn_id: a_clone.turn_id.clone(),
                turn_generation: a_clone.turn_generation,
                instance: current_inst,
                in_process: true,
            });
            store::put_live_pin(tx, &s_clone);
            let warm = store::create_warm(tx, &s_clone, &l_clone, 0)?;
            store::hold_for_recovery(tx, &s_clone, warm.fence())?;
            Ok(())
        })
        .await
        .expect("seed mismatched attempt");

        let resumed = daemon
            .submit(
                &common::owner(),
                v1::ResumeAgentRequest {
                    meta: common::meta(common::entity("a1"), 0),
                    ..Default::default()
                },
            )
            .await
            .expect("owner resume");
        common::assert_accepted(&resumed);

        let registry = akort_daemon::harness::pool::RuntimeTable::empty().with(adapter.clone());
        let hib = Arc::new(
            Hibernator::new(
                daemon.clone(),
                Arc::new(FakeSampler::new(10.0)),
                clock,
                Arc::new(akort_daemon::process::ProcfsHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter("local-v1", adapter),
        );
        let runner = PoolRunner::new(
            daemon.clone(),
            &registry,
            hib.clone(),
            Arc::new(TurnLedger::manual(daemon.clone())),
        );
        daemon
            .drain_agent_outbox_gated(&runner, hib.clone())
            .await
            .expect("drain");

        assert_eq!(
            get(&daemon, &session).await.state,
            HandleState::RecoveryHold,
            "Unbound proof for handle's bind token must NEVER settle an attempt bound to a different token"
        );
        assert_eq!(
            daemon.read(|s| s.internal.agents["a1"].active_attempt.clone()),
            Some(mismatched.clone())
        );

        // Now match bind token but mismatch `session_gen` (2 != 1): Unbound proof must STILL be rejected!
        let mismatched_gen = ActiveAttempt {
            session_gen: 2,
            session_bind_token: launch.session_bind_token.clone(),
            ..mismatched
        };
        let gen_clone = mismatched_gen.clone();
        store::write(&daemon, move |tx| {
            tx.internal()
                .agents
                .get_mut("a1")
                .expect("meta")
                .active_attempt = Some(gen_clone);
            Ok(())
        })
        .await
        .expect("update attempt to mismatched gen");
        daemon
            .drain_agent_outbox_gated(&runner, hib)
            .await
            .expect("drain mismatched gen");
        assert_eq!(
            get(&daemon, &session).await.state,
            HandleState::RecoveryHold,
            "Unbound proof for handle's gen=1 must NEVER settle an attempt at gen=2"
        );
        assert_eq!(
            daemon.read(|s| s.internal.agents["a1"].active_attempt.clone()),
            Some(mismatched_gen)
        );
        daemon.shutdown();
    }

    #[tokio::test]
    async fn h3_replacement_adapter_drain_never_writes_clean_drain_for_open_attempt() {
        use akort_daemon::daemon::DaemonInstance;
        use akort_daemon::harness::adapters::local_v1::{LocalOpenAiV1, LocalV1Config};
        use akort_daemon::state::{
            ActiveAttempt, AttemptDaemon, AttemptKey, AttemptKind, AttemptPhase,
        };

        let dir = TestDir::new("h3-replacement-drain-no-clean-drain");
        let clock = common::clock();
        let owner_inst = DaemonInstance {
            pid: 551111,
            start_identity: "procfs:boot-rep-drain:55".into(),
        };
        let successor_inst = DaemonInstance {
            pid: 662222,
            start_identity: "procfs:boot-rep-drain:66".into(),
        };
        let session = SessionKey {
            agent_id: "a1".into(),
            harness_key: "local-v1".into(),
            provider_key: "local".into(),
            account_key: "acct".into(),
        };

        let seed = {
            let d1 = AkortDaemon::open(
                DaemonConfig::new(dir.path())
                    .with_clock(clock.clone())
                    .with_process(owner_inst.clone()),
            )
            .expect("open daemon 1");
            // Original adapter still owns the binding; replacement adapter returns NotRunning!
            let original_adapter = Arc::new(LocalOpenAiV1::new(unused_endpoint()));
            let launch = spawn_fresh(original_adapter.as_ref(), &session).await;
            let seed1 = ActiveAttempt {
                intent_key: "restart:h3:rep-drain".into(),
                turn_id: "turn-h3-rep-drain".into(),
                turn_generation: 1,
                pin_generation: 1,
                session_gen: 1,
                session_bind_token: launch.session_bind_token.clone(),
                key: AttemptKey {
                    harness_key: session.harness_key.clone(),
                    provider_key: session.provider_key.clone(),
                    account_key: session.account_key.clone(),
                },
                kind: AttemptKind::Seed,
                phase: AttemptPhase::Accepted {
                    provider_turn_id: Some("seed-ack-rep".into()),
                },
            };
            let (s_clone, l_clone, seed_clone, inst_enc) = (
                session.clone(),
                launch.clone(),
                seed1.clone(),
                owner_inst.encode(),
            );
            store::write(&d1, move |tx| {
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", "a1", 1)),
                    thread_id: "th-a1".into(),
                    state: Some(v1::AgentState::Running as i32),
                    ..Default::default()
                });
                store::put_live_pin(tx, &s_clone);
                store::create_warm(tx, &s_clone, &l_clone, 0)?;
                let meta = tx.internal().agents.entry("a1".into()).or_default();
                meta.turn_id = seed_clone.turn_id.clone();
                meta.turn_generation = seed_clone.turn_generation;
                meta.turn_settled = false;
                meta.active_attempt = Some(seed_clone.clone());
                meta.attempt_daemon = Some(AttemptDaemon {
                    intent_key: seed_clone.intent_key.clone(),
                    turn_id: seed_clone.turn_id.clone(),
                    turn_generation: seed_clone.turn_generation,
                    instance: inst_enc,
                    in_process: true,
                });
                Ok(())
            })
            .await
            .expect("seed open attempt");

            // Drain with a REPLACEMENT adapter that returns NotRunning instead of Unbound.
            let replacement_hib = Hibernator::new(
                d1.clone(),
                Arc::new(FakeSampler::new(10.0)),
                clock.clone(),
                Arc::new(AliveHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter(
                "local-v1",
                Arc::new(LocalOpenAiV1::new(LocalV1Config::default())),
            );
            let far = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            replacement_hib.drain(far, far).await;
            drop(original_adapter);
            d1.shutdown();
            seed1
        };

        let d2 = AkortDaemon::open(
            DaemonConfig::new(dir.path())
                .with_clock(clock.clone())
                .with_process(successor_inst),
        )
        .expect("open successor");
        let hib2 = Hibernator::new(
            d2.clone(),
            Arc::new(FakeSampler::new(10.0)),
            clock,
            Arc::new(AliveHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter(
            "local-v1",
            Arc::new(LocalOpenAiV1::new(LocalV1Config::default())),
        );
        assert_eq!(
            hib2.reconcile_on_boot().await.expect("successor boot"),
            vec![(session.clone(), Reconciled::RecoveryHold)],
            "replacement adapter NotRunning during drain must NEVER write CleanDrain"
        );
        assert_eq!(
            d2.read(|s| s.internal.agents["a1"].active_attempt.clone()),
            Some(seed)
        );
        d2.shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn h3_dropping_hibernator_retains_process_flock_lease_while_process_alive() {
        use akort_daemon::daemon::DaemonInstance;
        use akort_daemon::state::{
            ActiveAttempt, AttemptDaemon, AttemptKey, AttemptKind, AttemptPhase,
        };

        let dir = TestDir::new("h3-process-lifetime-flock");
        let clock = common::clock();
        let flock_inst = DaemonInstance::process_flock_in(&dir.path().join("instances"))
            .expect("mint process-lifetime flock");
        let successor_inst = DaemonInstance {
            pid: 777777,
            start_identity: "procfs:boot-flock-successor:77".into(),
        };
        let session = SessionKey {
            agent_id: "a1".into(),
            harness_key: "local-v1".into(),
            provider_key: "local".into(),
            account_key: "acct".into(),
        };

        let seed = {
            let d1 = AkortDaemon::open(
                DaemonConfig::new(dir.path())
                    .with_clock(clock.clone())
                    .with_process(flock_inst.clone()),
            )
            .expect("open daemon 1");
            let local1 = Arc::new(FakeAdapter::new("local-v1", RuntimeClass::InProcess));
            let launch1 = spawn_fresh(local1.as_ref(), &session).await;
            let seed1 = ActiveAttempt {
                intent_key: "restart:h3:proc-flock".into(),
                turn_id: "turn-h3-proc-flock".into(),
                turn_generation: 1,
                pin_generation: 1,
                session_gen: 1,
                session_bind_token: launch1.session_bind_token.clone(),
                key: AttemptKey {
                    harness_key: session.harness_key.clone(),
                    provider_key: session.provider_key.clone(),
                    account_key: session.account_key.clone(),
                },
                kind: AttemptKind::Seed,
                phase: AttemptPhase::Accepted {
                    provider_turn_id: Some("seed-ack-proc-flock".into()),
                },
            };
            let (s_clone, l_clone, seed_clone, inst_enc) = (
                session.clone(),
                launch1.clone(),
                seed1.clone(),
                flock_inst.encode(),
            );
            store::write(&d1, move |tx| {
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", "a1", 1)),
                    thread_id: "th-a1".into(),
                    state: Some(v1::AgentState::Running as i32),
                    ..Default::default()
                });
                store::put_live_pin(tx, &s_clone);
                store::create_warm(tx, &s_clone, &l_clone, 0)?;
                let meta = tx.internal().agents.entry("a1".into()).or_default();
                meta.turn_id = seed_clone.turn_id.clone();
                meta.turn_generation = seed_clone.turn_generation;
                meta.turn_settled = false;
                meta.active_attempt = Some(seed_clone.clone());
                meta.attempt_daemon = Some(AttemptDaemon {
                    intent_key: seed_clone.intent_key.clone(),
                    turn_id: seed_clone.turn_id.clone(),
                    turn_generation: seed_clone.turn_generation,
                    instance: inst_enc,
                    in_process: true,
                });
                Ok(())
            })
            .await
            .expect("seed flock attempt");
            let hib1 = Hibernator::new(
                d1.clone(),
                Arc::new(FakeSampler::new(10.0)),
                clock.clone(),
                Arc::new(akort_daemon::process::ProcfsHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter("local-v1", local1);
            // Explicitly drop the hibernator and shut down d1 while this OS process stays alive.
            drop(hib1);
            d1.shutdown();
            seed1
        };

        assert!(
            !flock_inst.verifiably_gone(&akort_daemon::process::ProcfsHost),
            "process-lifetime flock lease must stay locked after dropping Hibernator while process is alive"
        );
        let d2 = AkortDaemon::open(
            DaemonConfig::new(dir.path())
                .with_clock(clock.clone())
                .with_process(successor_inst),
        )
        .expect("open daemon 2");
        let hib2 = Hibernator::new(
            d2.clone(),
            Arc::new(FakeSampler::new(10.0)),
            clock,
            Arc::new(akort_daemon::process::ProcfsHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter(
            "local-v1",
            Arc::new(FakeAdapter::new("local-v1", RuntimeClass::InProcess)),
        );
        assert_eq!(
            hib2.reconcile_on_boot().await.expect("successor boot"),
            vec![(session.clone(), Reconciled::RecoveryHold)],
            "live process-lifetime flock must keep successor in RecoveryHold after Hibernator drop"
        );
        assert_eq!(
            d2.read(|s| s.internal.agents["a1"].active_attempt.clone()),
            Some(seed)
        );
        d2.shutdown();
    }

    #[tokio::test]
    async fn h3_drain_respects_late_deadline_when_in_process_terminate_stalls() {
        use akort_daemon::Io;
        use akort_daemon::daemon::DaemonInstance;
        use akort_daemon::harness::adapters::local_v1::{LocalOpenAiV1, LocalV1Config};
        use akort_daemon::harness::pool::{TurnAttempt, TurnObserver, TurnOutcome, TurnRequest};
        use akort_daemon::state::{
            ActiveAttempt, AttemptDaemon, AttemptKey, AttemptKind, AttemptPhase,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        struct BlockingObserver {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }
        impl TurnObserver for BlockingObserver {
            fn on_usage<'a>(
                &'a self,
                _agent_id: &'a str,
                _sample: akort_daemon::mcp::advisories::UsageSample,
            ) -> Io<'a, ()> {
                Box::pin(async {})
            }
            fn on_file_edit<'a>(
                &'a self,
                _agent_id: &'a str,
                _path: &'a str,
                _lines_changed: u64,
            ) -> Io<'a, ()> {
                Box::pin(async {})
            }
            fn on_command<'a>(
                &'a self,
                _agent_id: &'a str,
                _sample: akort_daemon::mcp::advisories::CommandSample,
            ) -> Io<'a, ()> {
                Box::pin(async {})
            }
            fn on_turn_settled<'a>(
                &'a self,
                _agent_id: &'a str,
                _attempt: &'a TurnAttempt,
                _outcome: TurnOutcome,
            ) -> Io<'a, ()> {
                Box::pin(async move {
                    self.entered.notify_one();
                    self.release.notified().await;
                })
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv_hold = Arc::new(tokio::sync::Notify::new());
        let srv_hold_bg = srv_hold.clone();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 512];
            let _ = socket.read(&mut buf).await;
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
            let _ = socket.write_all(headers.as_bytes()).await;
            let _ = socket.flush().await;
            srv_hold_bg.notified().await;
        });

        let dir = TestDir::new("h3-drain-late-deadline");
        let clock = common::clock();
        let owner_inst = DaemonInstance {
            pid: 553333,
            start_identity: "procfs:boot-deadline:55".into(),
        };
        let successor_inst = DaemonInstance {
            pid: 664444,
            start_identity: "procfs:boot-deadline:66".into(),
        };
        let session = SessionKey {
            agent_id: "a1".into(),
            harness_key: "local-v1".into(),
            provider_key: "local".into(),
            account_key: "acct".into(),
        };
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let seed = {
            let d1 = AkortDaemon::open(
                DaemonConfig::new(dir.path())
                    .with_clock(clock.clone())
                    .with_process(owner_inst.clone()),
            )
            .expect("open d1");
            let adapter = Arc::new(
                LocalOpenAiV1::new(LocalV1Config {
                    base_url: Some(format!("http://{addr}/v1")),
                    request_timeout: std::time::Duration::from_secs(30),
                    ..LocalV1Config::default()
                })
                .with_observer(Arc::new(BlockingObserver {
                    entered: entered.clone(),
                    release: release.clone(),
                })),
            );
            let launch = spawn_fresh(adapter.as_ref(), &session).await;
            adapter
                .deliver_turn(
                    &launch,
                    &TurnRequest {
                        attempt: TurnAttempt {
                            intent_key: "restart:h3:deadline".into(),
                            turn_id: "turn-h3-deadline".into(),
                            turn_generation: 1,
                        },
                        thread_id: "th-a1".into(),
                        text: "stalled".into(),
                        replay: None,
                    },
                )
                .await
                .expect("deliver turn");
            let seed1 = ActiveAttempt {
                intent_key: "restart:h3:deadline".into(),
                turn_id: "turn-h3-deadline".into(),
                turn_generation: 1,
                pin_generation: 1,
                session_gen: 1,
                session_bind_token: launch.session_bind_token.clone(),
                key: AttemptKey {
                    harness_key: session.harness_key.clone(),
                    provider_key: session.provider_key.clone(),
                    account_key: session.account_key.clone(),
                },
                kind: AttemptKind::Seed,
                phase: AttemptPhase::Accepted {
                    provider_turn_id: Some("seed-ack-deadline".into()),
                },
            };
            let (s_clone, l_clone, seed_clone, inst_enc) = (
                session.clone(),
                launch.clone(),
                seed1.clone(),
                owner_inst.encode(),
            );
            store::write(&d1, move |tx| {
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", "a1", 1)),
                    thread_id: "th-a1".into(),
                    state: Some(v1::AgentState::Running as i32),
                    ..Default::default()
                });
                store::put_live_pin(tx, &s_clone);
                store::create_warm(tx, &s_clone, &l_clone, 0)?;
                let meta = tx.internal().agents.entry("a1".into()).or_default();
                meta.turn_id = seed_clone.turn_id.clone();
                meta.turn_generation = seed_clone.turn_generation;
                meta.turn_settled = false;
                meta.active_attempt = Some(seed_clone.clone());
                meta.attempt_daemon = Some(AttemptDaemon {
                    intent_key: seed_clone.intent_key.clone(),
                    turn_id: seed_clone.turn_id.clone(),
                    turn_generation: seed_clone.turn_generation,
                    instance: inst_enc,
                    in_process: true,
                });
                Ok(())
            })
            .await
            .expect("seed deadline attempt");
            let hib1 = Hibernator::new(
                d1.clone(),
                Arc::new(FakeSampler::new(10.0)),
                clock.clone(),
                Arc::new(AliveHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter("local-v1", adapter);

            let now = tokio::time::Instant::now();
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                hib1.drain(
                    now + std::time::Duration::from_millis(20),
                    now + std::time::Duration::from_millis(80),
                ),
            )
            .await
            .expect("drain must return at late_deadline even when observer blocks terminate");
            release.notify_one();
            srv_hold.notify_one();
            let _ = server.await;
            d1.shutdown();
            seed1
        };

        let d2 = AkortDaemon::open(
            DaemonConfig::new(dir.path())
                .with_clock(clock.clone())
                .with_process(successor_inst),
        )
        .expect("open successor");
        let hib2 = Hibernator::new(
            d2.clone(),
            Arc::new(FakeSampler::new(10.0)),
            clock,
            Arc::new(AliveHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter(
            "local-v1",
            Arc::new(LocalOpenAiV1::new(LocalV1Config::default())),
        );
        assert_eq!(
            hib2.reconcile_on_boot().await.expect("successor boot"),
            vec![(session.clone(), Reconciled::RecoveryHold)],
            "timed-out drain must NEVER write CleanDrain"
        );
        assert_eq!(
            d2.read(|s| s.internal.agents["a1"].active_attempt.clone()),
            Some(seed)
        );
        d2.shutdown();
    }
}
