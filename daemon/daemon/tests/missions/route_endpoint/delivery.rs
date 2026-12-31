//! A turn sent the way production sends it: through the dispatch gate, then the local-v1 adapter.

use std::future::Future;
use std::pin::Pin;

use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_harness::hibernation::Hibernator;
use akort_daemon_harness::memory::FakeSampler;
use akort_daemon_harness::runner::PoolRunner;
use akort_daemon_harness::settle::TurnLedger;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::session::{RuntimeClass, SessionLaunch};
use akort_daemon_kernel::state::AgentMeta;
use akort_daemon_mission::harness::session_store::{self as store, DispatchCheck};
use akort_daemon_mission::mission::{
    AgentDispatch, AgentDispatchAction, AgentRunner, DispatchError, ReconcileOutcome,
};
use akort_daemon_runtime::bound;
use akort_daemon_workspace::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_providers::pool::{
    ReattachRefused, Reattached, TerminateOutcome, TurnAccepted, TurnReconcile, TurnRequest,
};
use akort_providers::registry::RuntimeTable;

use super::*;

type Step = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The real adapter, with one step the owner takes after the gate and before the send.
struct Between {
    inner: LocalOpenAiV1,
    step: Mutex<Option<Step>>,
}

impl RuntimeAdapter for Between {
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
        self.inner.resume(key, spec, external_session_id, binding)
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

    fn deliver_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        Box::pin(async move {
            let step = self.step.lock().take();
            if let Some(step) = step {
                step.await;
            }
            self.inner.deliver_turn(launch, turn).await
        })
    }

    fn reconcile_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        self.inner.reconcile_turn(launch, intent_key)
    }
}

struct DefaultSpecs;

impl LaunchSpecSource for DefaultSpecs {
    fn launch_spec(
        &self,
        _state: &akort_daemon_kernel::state::DaemonState,
        _key: &SessionKey,
    ) -> Result<LaunchSpec, WorkspaceError> {
        Ok(LaunchSpec::default())
    }
}

/// One warm session of an implementer pinned to the owner's endpoint.
struct Line {
    agent: String,
    daemon: Arc<AkortDaemon>,
    adapter: Arc<Between>,
    runner: PoolRunner,
}

impl Line {
    async fn open(host: &Host) -> Self {
        let daemon = host.daemon.clone();
        let agent = format!("courier-{}", uuid::Uuid::now_v7());
        let id = agent.clone();
        let seeded = daemon.host(move |tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &id, 1)),
                thread_id: "thread-courier".into(),
                role_key: "implementer".into(),
                state: Some(v1::AgentState::Waiting as i32),
                ..Default::default()
            });
            let meta = AgentMeta {
                mission_id: ids::MISSION_LIVE.into(),
                ..Default::default()
            };
            tx.internal().agents.insert(id.clone(), meta);
            tx.put(v1::Pin {
                r#ref: Some(tx.make_ref("pins", &id, 1)),
                agent_id: id.clone(),
                account_key: ACCOUNT.into(),
                generation: 1,
                route: Some(local_route()),
                ..Default::default()
            });
            Ok(())
        });
        seeded.await.expect("host").expect("courier");
        let ledger = Arc::new(TurnLedger::manual(daemon.clone()));
        let adapter = Arc::new(Between {
            inner: host.adapter_with(ledger.clone()),
            step: Mutex::default(),
        });
        let table = RuntimeTable::empty().with(adapter.clone());
        let sampler = Arc::new(FakeSampler::new(10.0));
        let hibernator = Hibernator::new(
            daemon.clone(),
            sampler,
            common::clock(),
            Arc::new(ProcfsHost),
        )
        .with_registry(&table)
        .with_launch_specs(Arc::new(DefaultSpecs));
        let runner = PoolRunner::new(daemon.clone(), &table, Arc::new(hibernator), ledger);
        let key = SessionKey {
            agent_id: agent.clone(),
            harness_key: ids::HARNESS_LOCAL_V1.into(),
            provider_key: ids::HARNESS_LOCAL_V1.into(),
            account_key: ACCOUNT.into(),
        };
        let binding = SessionBinding::fresh(Prepared::default());
        let launch = adapter.spawn(&key, &LaunchSpec::default(), &binding).await;
        let launch = launch.expect("a session");
        let warm =
            bound::harness::write(&daemon, move |tx| store::create_warm(tx, &key, &launch, 0));
        warm.await.expect("warm");
        Self {
            agent,
            daemon,
            adapter,
            runner,
        }
    }

    fn intent_key(&self, turn: u64) -> String {
        format!("intent-{}-{turn}", self.agent)
    }

    /// Claims and dispatches turn `turn`; a second claim of it is a retry.
    async fn send(&self, turn: u64) -> Result<(), DispatchError> {
        let intent_key = self.intent_key(turn);
        let (claimed, agent) = (intent_key.clone(), self.agent.clone());
        let claim = self.daemon.host(move |tx| {
            let payload = serde_json::json!({ "origin": store::turn_fence(tx, &agent) });
            let generation = tx.sql.query_row(
                "INSERT INTO outbox (intent_key, kind, payload, state, claim_generation, created_cursor, target_kind, target_id)
                 VALUES (?1, 'send_agent', ?3, 'claimed', 1, 0, 'agents', ?2)
                 ON CONFLICT(intent_key) DO UPDATE SET state = 'claimed', claim_generation = claim_generation + 1
                 RETURNING claim_generation",
                rusqlite::params![claimed, agent, payload.to_string().into_bytes()],
                |row| row.get::<_, u32>(0),
            );
            let meta = tx.internal().agents.get_mut(&agent).expect("courier");
            meta.active_attempt = None;
            meta.turn_id = format!("turn-{turn}");
            meta.turn_generation = turn;
            meta.turn_settled = false;
            Ok(u64::from(generation.expect("claim")))
        });
        let claim_generation = claim.await.expect("host").expect("claim");
        let agent = self.agent.clone();
        let authorization = bound::harness::write(&self.daemon, move |tx| {
            Ok(match store::check_dispatch(tx, &agent) {
                DispatchCheck::Authorized(authorization) => authorization,
                other => panic!("not authorized: {other:?}"),
            })
        });
        let authorization = authorization.await.expect("authorize");
        let intent = AgentDispatch {
            intent_key,
            claim_generation,
            agent_id: self.agent.clone(),
            thread_id: "thread-courier".into(),
            turn_id: format!("turn-{turn}"),
            turn_generation: turn,
            command_id: format!("cmd-{turn}"),
            action: AgentDispatchAction::Send {
                payload_text: "hello".into(),
            },
            attachments: Vec::new(),
            origin: store::TurnFence {
                turn_gen: authorization.turn_gen,
                pin_gen: authorization.pin_gen,
            },
            authorization: Some(authorization),
        };
        self.runner.dispatch(intent).await.map(drop)
    }
}

impl Host {
    /// One admitted turn over a new session.
    pub(super) async fn deliver(&self) {
        let line = Line::open(self).await;
        line.send(1).await.expect("a delivered turn");
    }
}

/// The owner moves the endpoint after the gate admitted the turn; returns the refused dispatch.
async fn moved_after_admission(host: &Arc<Host>, line: &Line, to: Option<String>) {
    let owner = Arc::clone(host);
    *line.adapter.step.lock() = Some(Box::pin(async move {
        let change = |row: &mut v1::AccountSource| match to {
            Some(url) => row.base_url = Some(url),
            None => row.enabled = false,
        };
        owner.update(change).await;
    }));
    let sent = line.send(1).await;
    assert!(line.adapter.step.lock().is_none(), "the gate admitted it");
    assert!(matches!(sent, Err(DispatchError::Transient(_))), "{sent:?}");
    let proven = line.runner.reconcile(&line.intent_key(1)).await;
    assert!(
        matches!(proven, Ok(ReconcileOutcome::NotExecuted)),
        "{proven:?}"
    );
}

#[tokio::test]
async fn a_turn_admitted_to_the_old_address_is_gated_again_before_the_new_one() {
    let host = Arc::new(Host::new("route-race"));
    let calls = Arc::default();
    let (first, second) = (serve("first", &calls).await, serve("second", &calls).await);
    host.add(&first, None).await;
    let line = Line::open(&host).await;
    moved_after_admission(&host, &line, Some(second)).await;
    assert!(calls.lock().is_empty(), "neither address was called");
    line.send(1).await.expect("the retry passes the gate");
    assert_eq!(*calls.lock(), ["second"]);
    host.daemon.shutdown();
}

#[tokio::test]
async fn an_approval_for_the_old_address_never_reaches_the_new_one() {
    let host = Arc::new(Host::new("route-race-approved"));
    let calls = Arc::default();
    let (first, second) = (serve("first", &calls).await, serve("second", &calls).await);
    host.add(&first, None).await;
    host.route_implementers(true).await;
    let (_, card) = host.spawned().await;
    host.grant(card.expect("card").1, ApprovalScope::Role).await;
    let line = Line::open(&host).await;
    moved_after_admission(&host, &line, Some(second)).await;
    let retried = line.send(1).await;
    assert!(retried.is_err(), "the gate asks the owner again");
    assert!(calls.lock().is_empty());
    host.daemon.shutdown();
}

#[tokio::test]
async fn an_endpoint_disabled_after_admission_is_not_called() {
    let host = Arc::new(Host::new("route-race-disabled"));
    let calls = Arc::default();
    host.add(&serve("own", &calls).await, None).await;
    let line = Line::open(&host).await;
    moved_after_admission(&host, &line, None).await;
    assert!(line.send(1).await.is_err());
    assert!(calls.lock().is_empty());
    host.daemon.shutdown();
}
