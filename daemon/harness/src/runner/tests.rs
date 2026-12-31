use std::path::PathBuf;

use super::*;
use crate::daemon::test_support::{self as ts, TempDir};
use crate::memory::FakeSampler;
use crate::mission::{AgentOutboxPayload, OUTBOX_KIND_SEND, send_intent_key};
use crate::pool::SessionBinding;
use crate::pool::{
    FakeAdapter, FakeCall, LaunchSpec, Prepared, ReattachRefused, Reattached, RuntimeClass,
    TerminateOutcome, TurnAccepted, TurnObserver, TurnOutcome,
};
use crate::workspace::{LaunchSpecSource, WorkspaceError};

/// A `FakeAdapter` whose turn delivery and reconciliation are scripted and recorded.
/// Idempotent per `intent_key` like a real runtime: a repeat delivery returns the first ack and is not re-sent.
pub(super) struct TurnAdapter {
    pub(super) inner: FakeAdapter,
    deliver: Mutex<Result<TurnAccepted, PoolError>>,
    reconcile: Mutex<Option<TurnReconcile>>,
    accepted: Mutex<BTreeMap<String, TurnAccepted>>,
    turns: Mutex<Vec<(SessionLaunch, TurnRequest)>>,
    /// When set, the next acceptance (delivery or reconcile) moves `a1`'s session out of `warm`, so its commit fails.
    unwarm_on_accept: Mutex<Option<Arc<AkortDaemon>>>,
    /// When set, `spawn` signals the first `Notify` and waits on the second before launching.
    pub(super) hold_spawn: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    /// When set, the runtime reports the turn completed before `deliver_turn` returns.
    pub(super) settle_on_accept: Mutex<Option<Arc<dyn TurnObserver>>>,
    /// When set, a failing delivery first reports this provider signal, as a rejected request does.
    reject_with: Mutex<Option<(Arc<dyn TurnObserver>, crate::ProviderSignal)>>,
}

impl TurnAdapter {
    fn accepting() -> Arc<Self> {
        Arc::new(Self {
            inner: FakeAdapter::new("claude", RuntimeClass::PerSessionSubprocess),
            deliver: Mutex::new(Ok(TurnAccepted {
                runtime_ack_id: "rt-ack".into(),
            })),
            reconcile: Mutex::new(None),
            accepted: Mutex::new(BTreeMap::new()),
            turns: Mutex::new(Vec::new()),
            unwarm_on_accept: Mutex::new(None),
            hold_spawn: Mutex::new(None),
            settle_on_accept: Mutex::new(None),
            reject_with: Mutex::new(None),
        })
    }

    fn deliver_fails(&self, error: PoolError) {
        *self.deliver.lock() = Err(error);
    }

    pub(super) fn turns(&self) -> Vec<(SessionLaunch, TurnRequest)> {
        self.turns.lock().clone()
    }
}

impl RuntimeAdapter for TurnAdapter {
    fn adapter_key(&self) -> &'static str {
        self.inner.adapter_key()
    }

    fn runtime_class(&self) -> RuntimeClass {
        self.inner.runtime_class()
    }

    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        self.inner.prepare(key, spec)
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            let hold = self.hold_spawn.lock().take();
            if let Some((entered, release)) = hold {
                entered.notify_one();
                release.notified().await;
            }
            self.inner.spawn(key, spec, binding).await
        })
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
            if let Some(ack) = self.accepted.lock().get(&turn.attempt.intent_key) {
                return Ok(ack.clone());
            }
            self.turns.lock().push((launch.clone(), turn.clone()));
            let rejected = self.deliver.lock().is_err();
            let reject_with = self.reject_with.lock().clone().filter(|_| rejected);
            if let Some((observer, signal)) = reject_with {
                observer
                    .on_provider_error("a1", &turn.attempt, signal)
                    .await;
            }
            let accepted = self.deliver.lock().clone()?;
            self.accepted
                .lock()
                .insert(turn.attempt.intent_key.clone(), accepted.clone());
            self.unwarm_if_armed().await;
            let settle = self.settle_on_accept.lock().take();
            if let Some(observer) = settle {
                observer
                    .on_turn_settled("a1", &turn.attempt, TurnOutcome::Completed)
                    .await;
            }
            Ok(accepted)
        })
    }

    fn reconcile_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        Box::pin(async move {
            if let Some(scripted) = self.reconcile.lock().clone() {
                return scripted;
            }
            let accepted = self.accepted.lock().get(intent_key).cloned();
            match accepted {
                Some(ack) => {
                    self.unwarm_if_armed().await;
                    TurnReconcile::Accepted(ack)
                }
                None => TurnReconcile::NotExecuted,
            }
        })
    }
}

impl TurnAdapter {
    async fn unwarm_if_armed(&self) {
        let armed = self.unwarm_on_accept.lock().take();
        if let Some(daemon) = armed {
            set_handle_state(&daemon, HandleState::Hibernating).await;
        }
    }
}

/// Moves agent `a1`'s session row to `state`, keeping its generation and launch identity.
async fn set_handle_state(daemon: &AkortDaemon, state: HandleState) {
    store::write(daemon, move |tx| {
        let key = ts::key("a1", "claude", "acct");
        let mut handle = store::load(tx.sql, &key)?.unwrap();
        handle.state = state;
        store::put_handle(tx, &handle)
    })
    .await
    .unwrap();
}

async fn stop_agent(daemon: &AkortDaemon) {
    store::write(daemon, |tx| {
        let mut agent = tx.get::<v1::Agent>("a1").cloned().unwrap();
        agent.state = Some(v1::AgentState::Stopped as i32);
        tx.put(agent);
        Ok(())
    })
    .await
    .unwrap();
}

/// Agent `a1`'s state, current turn id and whether that turn is settled.
pub(super) fn turn_state(daemon: &AkortDaemon) -> (Option<v1::AgentState>, String, bool) {
    daemon.read(|state| {
        let meta = state.internal.agents.get("a1").unwrap();
        (
            state
                .get::<v1::Agent>("a1")
                .and_then(crate::state::agent_state),
            meta.turn_id.clone(),
            meta.turn_settled,
        )
    })
}

/// Pins `key` with a complete governed route identity: model, role, mission and an active account.
pub(super) async fn pin_governed(daemon: &AkortDaemon, key: &SessionKey) {
    ts::pin(daemon, key).await;
    let key = key.clone();
    store::write(daemon, move |tx| {
        let mut pin = tx.get::<v1::Pin>(&key.agent_id).cloned().unwrap();
        if let Some(route) = pin.route.as_mut() {
            route.model_key = "claude-sonnet".into();
            route.pool_key = "claude-pool".into();
        }
        tx.put(pin);
        let mut agent = tx.get::<v1::Agent>(&key.agent_id).cloned().unwrap();
        agent.role_key = "test-worker".into();
        tx.put(agent);
        if let Some(meta) = tx.internal().agents.get_mut(&key.agent_id) {
            meta.mission_id = "m1".into();
        }
        if tx.get::<v1::Account>(&key.account_key).is_none() {
            tx.put(v1::Account {
                r#ref: Some(tx.make_ref("accounts", &key.account_key, 1)),
                harness_key: key.harness_key.clone(),
                label: key.account_key.clone(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                health: Some(v1::AccountHealth::Healthy as i32),
                ..Default::default()
            });
            crate::routing::accounts::register_source(
                tx,
                &key.harness_key,
                &key.account_key,
                &key.account_key,
                100,
                crate::routing::accounts::SourceBinding::OwnHome,
            )
            .expect("source");
        }
        Ok(())
    })
    .await
    .unwrap();
}

pub(super) struct FixedSpec(pub(super) Result<PathBuf, WorkspaceError>);

impl LaunchSpecSource for FixedSpec {
    fn launch_spec(
        &self,
        _state: &crate::state::DaemonState,
        _key: &SessionKey,
    ) -> Result<LaunchSpec, WorkspaceError> {
        Ok(LaunchSpec {
            cwd: self.0.clone()?,
            ..LaunchSpec::default()
        })
    }
}

pub(super) struct Rig {
    _dir: TempDir,
    pub(super) daemon: Arc<AkortDaemon>,
    pub(super) adapter: Arc<TurnAdapter>,
    pub(super) hibernator: Arc<Hibernator>,
    pub(super) ledger: Arc<TurnLedger>,
    pub(super) runner: PoolRunner,
    pub(super) key: SessionKey,
}

pub(super) async fn rig(label: &str, spec: FixedSpec) -> Rig {
    let dir = TempDir::new(label);
    let daemon = ts::open(&dir, ts::clock());
    let key = ts::key("a1", "claude", "acct");
    store::write(&daemon, |tx| {
        let agent = v1::Agent {
            r#ref: Some(tx.make_ref("agents", "a1", 1)),
            thread_id: "thread-a1".into(),
            state: Some(v1::AgentState::Waiting as i32),
            ..Default::default()
        };
        tx.put(agent);
        tx.internal().agents.insert(
            "a1".into(),
            crate::state::AgentMeta {
                turn_generation: 0,
                ..Default::default()
            },
        );
        Ok(())
    })
    .await
    .unwrap();
    pin_governed(&daemon, &key).await;
    let adapter = TurnAdapter::accepting();
    let registry = RuntimeTable::empty().with(adapter.clone());
    let hibernator = Arc::new(
        Hibernator::new(
            daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            ts::clock(),
            Arc::new(crate::process::ProcfsHost),
        )
        .with_registry(&registry)
        .with_launch_specs(Arc::new(spec)),
    );
    let ledger = Arc::new(TurnLedger::new(daemon.clone()));
    let runner = PoolRunner::new(
        daemon.clone(),
        &registry,
        hibernator.clone(),
        ledger.clone(),
    );
    Rig {
        _dir: dir,
        daemon,
        adapter,
        hibernator,
        ledger,
        runner,
        key,
    }
}

impl Rig {
    pub(super) async fn warm(&self) {
        let mut handle = ts::handle(&self.key, HandleState::Warm);
        handle.launch_marker = store::LaunchMarker::Running;
        handle.session_bind_token = Some("bind-1".into());
        ts::seed(&self.daemon, handle).await;
    }

    pub(super) fn open_attempt_cleared(&self) -> bool {
        self.daemon.read(|state| {
            state
                .internal
                .agents
                .get("a1")
                .is_some_and(|meta| meta.active_attempt.is_none())
        })
    }

    pub(super) async fn enqueue_send(&self, text: &str) -> String {
        self.enqueue_command("cmd-1", text).await
    }

    pub(super) async fn enqueue_command(&self, command_id: &str, text: &str) -> String {
        let intent_key = send_intent_key("a1", "", "", command_id);
        let (key, text, command_id) = (intent_key.clone(), text.to_owned(), command_id.to_owned());
        store::write(&self.daemon, move |tx| {
            let turn_generation = tx
                .internal_ref()
                .agents
                .get("a1")
                .map_or(1, |meta| meta.turn_generation + 1);
            let mut payload = serde_json::to_value(AgentOutboxPayload::Send {
                agent_id: "a1".into(),
                thread_id: "thread-a1".into(),
                turn_id: format!("turn-a1-{turn_generation}"),
                turn_generation,
                payload_text: text,
                attachments: Vec::new(),
                command_id,
                actor: String::new(),
                device_id: String::new(),
                target_bytes: Vec::new(),
                result_ref_bytes: Vec::new(),
                revision: 0,
            })
            .unwrap();
            payload["origin"] = serde_json::to_value(store::turn_fence(tx, "a1")).unwrap();
            tx.enqueue(
                key,
                OUTBOX_KIND_SEND,
                ("agents", "a1"),
                serde_json::to_vec(&payload).unwrap(),
            );
            Ok(())
        })
        .await
        .unwrap();
        intent_key
    }

    pub(super) async fn drain(&self) -> crate::mission::AgentOutboxReport {
        self.daemon
            .drain_agent_outbox_gated(&self.runner, self.hibernator.clone())
            .await
            .unwrap()
    }

    /// A dispatch authorized by the real gate, as the outbox worker would hand it over.
    pub(super) async fn dispatch(&self, action: AgentDispatchAction) -> AgentDispatch {
        let authorization = store::write(&self.daemon, |tx| {
            Ok(match store::check_dispatch(tx, "a1") {
                store::DispatchCheck::Authorized(auth) => auth,
                other => panic!("not authorized: {other:?}"),
            })
        })
        .await
        .unwrap();
        let origin = TurnFence {
            turn_gen: authorization.turn_gen,
            pin_gen: authorization.pin_gen,
        };
        let payload = serde_json::json!({ "pre_reservation_claim": 1, "origin": origin });
        self.daemon
            .host(move |tx| {
                tx.sql
                    .execute(
                        "INSERT OR IGNORE INTO outbox (intent_key, kind, payload, state, claim_generation, created_cursor, target_kind, target_id)
                             VALUES ('intent-1', ?1, ?2, 'claimed', 1, 0, 'agents', 'a1')",
                        rusqlite::params![crate::mission::OUTBOX_KIND_SEND, payload.to_string().into_bytes()],
                    )
                    .unwrap();
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        AgentDispatch {
            intent_key: "intent-1".into(),
            claim_generation: 1,
            agent_id: "a1".into(),
            thread_id: "thread-a1".into(),
            turn_id: "turn-a1-1".into(),
            turn_generation: 1,
            command_id: "cmd-1".into(),
            action,
            attachments: Vec::new(),
            origin,
            authorization: Some(authorization),
        }
    }
}

pub(super) fn send(text: &str) -> AgentDispatchAction {
    AgentDispatchAction::Send {
        payload_text: text.into(),
    }
}

pub(super) fn no_spec() -> FixedSpec {
    FixedSpec(Err(WorkspaceError::NoWorkspace("a1".into())))
}

async fn claims(daemon: &AkortDaemon) -> usize {
    store::write(daemon, |tx| {
        Ok(crate::mission::claimed_dispatch_keys(tx.sql, "a1")?.len())
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn warm_authorized_send_reaches_deliver_turn_through_the_gate() {
    let rig = rig("runner-warm", no_spec()).await;
    rig.warm().await;
    let intent_key = rig.enqueue_send("hello").await;

    let report = rig.drain().await;

    assert_eq!((report.settled, report.failed), (1, 0), "{report:?}");
    let turns = rig.adapter.turns();
    assert_eq!(turns.len(), 1);
    let (launch, turn) = &turns[0];
    assert_eq!(launch.external_session_id, "ext-acct");
    assert_eq!(turn.text, "hello");
    assert_eq!(turn.thread_id, "thread-a1");
    assert_eq!(
        turn.attempt,
        TurnAttempt {
            intent_key,
            turn_id: "turn-a1-1".into(),
            turn_generation: 1,
        }
    );
    assert_eq!(turn.replay, None);
    assert!(
        !rig.adapter
            .inner
            .calls()
            .iter()
            .any(|call| matches!(call, FakeCall::Spawn(_))),
        "a warm-authorized dispatch never launches"
    );
}

#[tokio::test]
async fn not_wired_delivery_settles_not_executed_through_the_gate() {
    let rig = rig("runner-not-wired", no_spec()).await;
    rig.warm().await;
    rig.adapter.deliver_fails(PoolError::NotWired {
        adapter_key: "claude",
        operation: "deliver_turn",
    });
    rig.enqueue_send("hello").await;

    let report = rig.drain().await;

    assert_eq!((report.settled, report.failed), (0, 1), "{report:?}");
    assert_eq!(rig.adapter.turns().len(), 1);
    assert_eq!(
        claims(&rig.daemon).await,
        0,
        "the claim is settled, not held"
    );
}

#[tokio::test]
async fn fresh_launch_uses_the_launch_spec_source_then_delivers() {
    let dir = TempDir::new("runner-fresh-cwd");
    let rig = rig("runner-fresh", FixedSpec(Ok(dir.0.clone()))).await;

    let ack = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;

    assert_eq!(ack.map(|ack| ack.runtime_ack_id), Ok("rt-ack".to_owned()));
    let specs = rig.adapter.inner.launch_specs();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].1.cwd, dir.0);
    let recorded = ts::get(&rig.daemon, &specs[0].0).await;
    assert_eq!(recorded.state, HandleState::Warm);
    let turns = rig.adapter.turns();
    assert_eq!(turns.len(), 1);
    assert_eq!(
        Some(turns[0].0.external_session_id.clone()),
        recorded.external_session_id
    );
}

#[tokio::test]
async fn unresolvable_workspace_fails_closed_without_spawning() {
    let rig = rig("runner-no-ws", no_spec()).await;

    let result = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;

    assert!(
        matches!(&result, Err(DispatchError::Permanent(reason)) if reason.contains("has no workspace")),
        "{result:?}"
    );
    assert!(rig.adapter.inner.calls().is_empty());
    assert!(rig.adapter.turns().is_empty());
}

#[tokio::test]
async fn send_now_without_an_accepted_turn_is_permanent_and_an_unclaimed_restart_touches_nothing() {
    let rig = rig("runner-steer", no_spec()).await;
    rig.warm().await;
    let steer = AgentDispatchAction::Steer {
        method: v1::SteerMethod::SendNow,
        payload_text: "x".into(),
        promoted_item_id: None,
    };
    let result = rig.runner.dispatch(rig.dispatch(steer).await).await;
    assert!(
        matches!(&result, Err(DispatchError::Permanent(reason)) if reason.contains("no accepted turn")),
        "{result:?}"
    );
    let restart = AgentDispatch {
        intent_key: "restart-unclaimed".into(),
        ..rig
            .dispatch(AgentDispatchAction::RestartAgent {
                context_policy: v1::ContextPolicy::default(),
            })
            .await
    };
    let result = rig.runner.dispatch(restart).await;
    assert!(
        matches!(result, Err(DispatchError::Transient(_))),
        "a restart without its claimed row is fenced, never planned: {result:?}"
    );
    assert!(rig.adapter.turns().is_empty());
    assert!(rig.adapter.inner.calls().is_empty());
}

#[tokio::test]
async fn a_failed_launch_requeues_the_claim_durably() {
    let dir = TempDir::new("runner-reconcile-cwd");
    let rig = rig("runner-reconcile", FixedSpec(Ok(dir.0.clone()))).await;
    rig.adapter
        .inner
        .fail_next_launch(PoolError::Launch("boom".into()));

    let failed = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;
    assert!(
        matches!(failed, Err(DispatchError::Transient(_))),
        "{failed:?}"
    );
    assert_eq!(
        outbox_row(&rig.daemon, "intent-1").await.0,
        "pending",
        "proven undelivered, so requeued durably rather than remembered in memory"
    );
    assert!(
        matches!(
            rig.runner.reconcile("intent-1").await,
            Ok(ReconcileOutcome::Uncertain(_))
        ),
        "no in-memory record is left to answer from"
    );
}

#[tokio::test]
async fn reconcile_asks_the_runtime_after_a_lost_delivery() {
    let rig = rig("runner-reconcile-delivered", no_spec()).await;
    rig.warm().await;
    rig.adapter
        .deliver_fails(PoolError::Launch("pipe closed".into()));
    let failed = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;
    assert!(
        matches!(failed, Err(DispatchError::Transient(_))),
        "{failed:?}"
    );
    *rig.adapter.reconcile.lock() = Some(TurnReconcile::Accepted(TurnAccepted {
        runtime_ack_id: "rt-late".into(),
    }));
    assert!(
        matches!(
            rig.runner.reconcile("intent-1").await,
            Ok(ReconcileOutcome::Confirmed(DispatchAck { runtime_ack_id, active: Some(active) }))
                if runtime_ack_id == "rt-late" && matches!(active.phase, AttemptPhase::Accepted { .. })
        ),
        "the confirmed acceptance lands on its reservation"
    );
}

#[tokio::test]
async fn an_unrecorded_acceptance_is_not_acked_and_the_retry_acks_once() {
    let rig = rig("runner-commit-fails", no_spec()).await;
    rig.warm().await;
    *rig.adapter.unwarm_on_accept.lock() = Some(rig.daemon.clone());

    let first = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;
    assert!(
        matches!(&first, Err(DispatchError::Transient(reason)) if reason.contains("not recorded")),
        "{first:?}"
    );

    set_handle_state(&rig.daemon, HandleState::Warm).await;
    *rig.adapter.unwarm_on_accept.lock() = Some(rig.daemon.clone());
    assert!(
        matches!(
            rig.runner.reconcile("intent-1").await,
            Err(DispatchError::Transient(_))
        ),
        "a reconcile that cannot commit does not confirm"
    );

    set_handle_state(&rig.daemon, HandleState::Warm).await;
    assert!(matches!(
        rig.runner.reconcile("intent-1").await,
        Ok(ReconcileOutcome::Confirmed(DispatchAck { runtime_ack_id, active: Some(_) }))
            if runtime_ack_id == "rt-ack"
    ));
    let again = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;
    assert_eq!(again.map(|ack| ack.runtime_ack_id), Ok("rt-ack".to_owned()));
    assert_eq!(
        rig.adapter.turns().len(),
        1,
        "the input reached the runtime once"
    );
}

#[tokio::test]
async fn a_rejected_turn_is_permanent_and_never_reconciled() {
    let rig = rig("runner-turn-rejected", no_spec()).await;
    rig.warm().await;
    rig.adapter
        .deliver_fails(PoolError::TurnRejected("input too large".into()));

    let failed = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;

    assert!(
        matches!(
            &failed,
            Err(DispatchError::Rejected { shown, detail })
                if detail.contains("input too large") && !shown.contains("input too large")
        ),
        "{failed:?}"
    );
    assert_eq!(rig.adapter.turns().len(), 1);
    assert!(matches!(
        rig.runner.reconcile("intent-1").await,
        Ok(ReconcileOutcome::Uncertain(_))
    ));
}

async fn outbox_row(daemon: &AkortDaemon, intent_key: &str) -> (String, i64) {
    let intent_key = intent_key.to_owned();
    store::write(daemon, move |tx| {
        Ok(tx.sql.query_row(
            "SELECT state, claim_generation FROM outbox WHERE intent_key = ?1",
            [intent_key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    })
    .await
    .unwrap()
}

fn refused_429() -> PoolError {
    PoolError::Refused {
        error: Box::new(PoolError::TurnRejected("HTTP 429".into())),
        signal: Box::new(crate::ProviderSignal {
            http_status: Some(429),
            retry_after_ms: Some(30_000),
            ..Default::default()
        }),
    }
}

#[tokio::test]
async fn a_refused_429_holds_and_requeues_the_exact_claim_in_one_tx() {
    let rig = rig("runner-refused-429", no_spec()).await;
    rig.warm().await;
    rig.adapter.deliver_fails(refused_429());
    let intent_key = rig.enqueue_send("hi").await;
    let claimed = rig.drain().await;
    assert_eq!(claimed.retryable, 1, "{claimed:?}");
    let (state, generation) = outbox_row(&rig.daemon, &intent_key).await;
    assert_eq!(
        state, "pending",
        "durably requeued, so a restart never closes it as unknown"
    );
    let meta = rig
        .daemon
        .read(|s| s.internal.agents.get("a1").cloned().unwrap());
    assert!(
        matches!(
            meta.hold.as_ref().map(|hold| &hold.reason),
            Some(crate::state::HoldReason::Outage { class, retry_after_until_ms: Some(_), .. })
                if *class == v1::ErrorClass::MicroRateLimit as i32
        ),
        "{:?}",
        meta.hold
    );
    assert_eq!(meta.active_attempt, None, "the reservation is released");
    assert!(
        rig.ledger.ticket(&intent_key).is_none(),
        "the ledger entry is forgotten"
    );
    let requeued_again = rig
        .daemon
        .host(move |tx| crate::mission::requeue_claim(tx, &intent_key, generation as u64))
        .await
        .unwrap()
        .unwrap();
    assert!(!requeued_again, "the worker's later requeue is a CAS miss");
    assert_eq!(rig.adapter.turns().len(), 1, "delivered once");
}

#[tokio::test]
async fn an_outage_signal_without_a_typed_refusal_never_holds() {
    let rig = rig("runner-ambiguous-signal", no_spec()).await;
    rig.warm().await;
    let bridge: Arc<dyn TurnObserver> =
        Arc::new(crate::outage::HealthBridge::new(rig.ledger.clone()));
    let signal = crate::ProviderSignal {
        http_status: Some(503),
        ..Default::default()
    };
    *rig.adapter.reject_with.lock() = Some((bridge, signal));
    rig.adapter
        .deliver_fails(PoolError::Launch("response lost".into()));

    let failed = rig.runner.dispatch(rig.dispatch(send("hi")).await).await;

    assert!(
        matches!(&failed, Err(DispatchError::Transient(reason)) if !reason.contains("held")),
        "{failed:?}"
    );
    let meta = rig
        .daemon
        .read(|s| s.internal.agents.get("a1").cloned().unwrap());
    assert_eq!(meta.hold, None, "an observer signal is no proof of refusal");
    assert_eq!(outbox_row(&rig.daemon, "intent-1").await.0, "claimed");
}

#[tokio::test]
async fn a_stop_after_the_claim_settles_without_delivering_to_the_warm_session() {
    let rig = rig("runner-stop-warm", no_spec()).await;
    rig.warm().await;
    let claimed = rig.dispatch(send("hi")).await;
    stop_agent(&rig.daemon).await;

    let result = rig.runner.dispatch(claimed).await;

    assert!(
        matches!(&result, Err(DispatchError::NotExecuted(reason)) if reason.contains("Stopped")),
        "{result:?}"
    );
    assert!(
        rig.adapter.turns().is_empty(),
        "nothing reached the runtime"
    );
}

#[tokio::test]
async fn a_moved_pin_requeues_without_delivering() {
    let rig = rig("runner-pin-moved", no_spec()).await;
    rig.warm().await;
    let claimed = rig.dispatch(send("hi")).await;
    pin_governed(&rig.daemon, &rig.key).await;

    let result = rig.runner.dispatch(claimed).await;

    assert!(
        matches!(&result, Err(DispatchError::Transient(reason)) if reason.contains("FenceMoved")),
        "{result:?}"
    );
    assert_eq!(
        outbox_row(&rig.daemon, "intent-1").await.0,
        "pending",
        "the refusing reservation tx gives the gate the claim back"
    );
    assert!(rig.adapter.turns().is_empty());
}

#[tokio::test]
async fn a_stop_during_a_fresh_launch_delivers_nothing() {
    let dir = TempDir::new("runner-stop-fresh-cwd");
    let rig = rig("runner-stop-fresh", FixedSpec(Ok(dir.0.clone()))).await;
    let (entered, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    *rig.adapter.hold_spawn.lock() = Some((entered.clone(), release.clone()));
    let claimed = rig.dispatch(send("hi")).await;

    let (result, ()) = tokio::join!(rig.runner.dispatch(claimed), async {
        entered.notified().await;
        stop_agent(&rig.daemon).await;
        release.notify_one();
    });

    assert!(
        matches!(
            result,
            Err(DispatchError::NotExecuted(_) | DispatchError::Transient(_))
        ),
        "{result:?}"
    );
    assert!(
        rig.adapter.turns().is_empty(),
        "nothing reached the runtime"
    );
}
