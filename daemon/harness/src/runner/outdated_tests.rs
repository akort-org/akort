//! Sessions left behind by a new login or key: relaunched once, with their conversation, and never under a busy neighbour.

mod seed;

use std::time::Duration;

use super::tests::{FixedSpec, Rig, no_spec, pin_governed, rig, send};
use super::*;
use crate::daemon::test_support::{self as ts, TempDir};
use crate::memory::FakeSampler;
use crate::mission::{OUTBOX_KIND_RESTART_AGENT, RestartProgress, RestartRotation};
use crate::outage::HealthBridge;
use crate::pool::{
    FakeAdapter, FakeCall, LaunchSpec, Prepared, Reattached, SessionBinding, TerminateOutcome,
    TurnAccepted, TurnObserver, TurnOutcome,
};
use crate::settle::Settled;

const BOUND: Duration = Duration::from_secs(20);

/// One fake host per account; each session it opens records the login the host runs on.
struct HostAdapter {
    inner: FakeAdapter,
    runs_on: Mutex<Option<AccountStamp>>,
    opened: Mutex<BTreeMap<String, Option<AccountStamp>>>,
    records: bool,
    /// Signs the account in again while the next delivery is on its way.
    sign_in_during_delivery: Mutex<Option<Arc<AkortDaemon>>>,
    /// Signs the account in again while the next login check reads the record, so after the check read the current login.
    sign_in_during_check: Mutex<Option<Arc<AkortDaemon>>>,
}

impl RuntimeAdapter for HostAdapter {
    fn adapter_key(&self) -> &'static str {
        self.inner.adapter_key()
    }

    fn runtime_class(&self) -> RuntimeClass {
        self.inner.runtime_class()
    }

    fn launched_account(&self, launch: &SessionLaunch) -> Option<AccountStamp> {
        let signing_in = self.sign_in_during_check.lock().take();
        if let Some(daemon) = signing_in {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(sign_in(&daemon));
            });
        }
        self.opened
            .lock()
            .get(&launch.session_bind_token)
            .copied()
            .flatten()
    }

    fn records_launched_account(&self) -> bool {
        self.records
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
        let stamp = *self.runs_on.lock();
        self.opened
            .lock()
            .insert(binding.session_bind_token.clone(), stamp);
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
            let signing_in = self.sign_in_during_delivery.lock().take();
            if let Some(daemon) = signing_in {
                sign_in(&daemon).await;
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

/// A new login of the account: its epoch rises, and running hosts know nothing of it.
async fn sign_in(daemon: &AkortDaemon) {
    store::write(daemon, |tx| {
        crate::storage::commit_check::expect_silent_change(tx);
        accounts::advance_credential_epoch(tx.sql, "acct")
            .map(drop)
            .map_err(|error| StoreError::Corrupt(error.to_string()))
    })
    .await
    .unwrap();
}

async fn current_login(daemon: &AkortDaemon) -> AccountStamp {
    let login = store::write(daemon, |tx| {
        accounts::credential_state(tx.sql, "acct")
            .map_err(|error| StoreError::Corrupt(error.to_string()))
    })
    .await
    .unwrap()
    .expect("the account has a source");
    AccountStamp {
        generation: login.generation,
        credential_epoch: login.epoch,
    }
}

struct World {
    rig: Rig,
    host: Arc<HostAdapter>,
    _cwd: TempDir,
}

impl World {
    async fn new(label: &str, class: RuntimeClass, records: bool) -> Self {
        let cwd = TempDir::new(&format!("{label}-cwd"));
        let mut rig = rig(label, no_spec()).await;
        let host = Arc::new(HostAdapter {
            inner: FakeAdapter::new("claude", class),
            runs_on: Mutex::new(Some(current_login(&rig.daemon).await)),
            opened: Mutex::default(),
            records,
            sign_in_during_delivery: Mutex::new(None),
            sign_in_during_check: Mutex::new(None),
        });
        let registry = RuntimeTable::empty().with(host.clone());
        rig.hibernator = Arc::new(
            Hibernator::new(
                rig.daemon.clone(),
                Arc::new(FakeSampler::new(10.0)),
                ts::clock(),
                Arc::new(crate::process::ProcfsHost),
            )
            .with_registry(&registry)
            .with_launch_specs(Arc::new(FixedSpec(Ok(cwd.0.clone())))),
        );
        rig.runner = PoolRunner::new(
            rig.daemon.clone(),
            &registry,
            rig.hibernator.clone(),
            rig.ledger.clone(),
        );
        Self {
            rig,
            host,
            _cwd: cwd,
        }
    }

    /// One shared host, and agent `a1` warm on it after a conversation of two messages.
    async fn shared(label: &str) -> Self {
        let world = Self::new(label, RuntimeClass::Multiplexed, true).await;
        world.converse().await;
        world
    }

    async fn converse(&self) {
        self.open(&self.rig.key).await;
        store::write(&self.rig.daemon, |tx| {
            for ordinal in 1..=2u64 {
                let id = format!("item-{ordinal}");
                tx.put(v1::TranscriptItem {
                    r#ref: Some(tx.make_ref("transcript", &id, 1)),
                    thread_id: "thread-a1".into(),
                    ordinal,
                    body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                        text: format!("message {ordinal}"),
                        ..Default::default()
                    })),
                    ..Default::default()
                });
            }
            tx.sql.execute(
                "UPDATE session_handles SET last_delivered_ordinal = 2 WHERE agent_id = 'a1'",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn open(&self, key: &SessionKey) {
        let spec = LaunchSpec::default();
        let binding = SessionBinding::fresh(self.host.prepare(key, &spec).await.unwrap());
        let launch = self.host.spawn(key, &spec, &binding).await.unwrap();
        let key = key.clone();
        store::write(&self.rig.daemon, move |tx| {
            store::create_warm(tx, &key, &launch, 0)
        })
        .await
        .unwrap();
    }

    /// Agent `b1`, idle on the same host as `a1`.
    async fn neighbour(&self) -> SessionKey {
        let key = ts::key("b1", "claude", "acct");
        store::write(&self.rig.daemon, |tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", "b1", 1)),
                thread_id: "thread-b1".into(),
                state: Some(v1::AgentState::Waiting as i32),
                ..Default::default()
            });
            tx.internal().agents.insert("b1".into(), Default::default());
            Ok(())
        })
        .await
        .unwrap();
        pin_governed(&self.rig.daemon, &key).await;
        self.open(&key).await;
        key
    }

    async fn new_login(&self) {
        sign_in(&self.rig.daemon).await;
        *self.host.runs_on.lock() = Some(current_login(&self.rig.daemon).await);
    }

    async fn deliver(&self) -> Result<DispatchAck, DispatchError> {
        let dispatch = self.rig.dispatch(send("hi")).await;
        tokio::time::timeout(BOUND, self.rig.runner.dispatch(dispatch))
            .await
            .expect("the dispatch ends")
    }

    async fn state_of(&self, key: &SessionKey) -> HandleState {
        ts::get(&self.rig.daemon, key).await.state
    }

    fn spawns(&self, key: &SessionKey) -> usize {
        self.count(|call| matches!(call, FakeCall::Spawn(spawned) if spawned == key))
    }

    fn stops(&self) -> usize {
        self.count(|call| matches!(call, FakeCall::Terminate(_)))
    }

    fn count(&self, which: impl Fn(&FakeCall) -> bool) -> usize {
        let calls = self.host.inner.calls();
        calls.iter().filter(|call| which(call)).count()
    }

    async fn outbox_state(&self) -> String {
        store::write(&self.rig.daemon, |tx| {
            Ok(tx.sql.query_row(
                "SELECT state FROM outbox WHERE intent_key = 'intent-1'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap()
    }

    fn sign_in_required(&self) -> bool {
        self.rig.daemon.read(|state| {
            state
                .get::<v1::Account>("acct")
                .is_some_and(|account| account.sign_in_required.is_some())
        })
    }
}

fn unauthorized() -> crate::ProviderSignal {
    crate::ProviderSignal {
        http_status: Some(401),
        credential_rejected: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn t46_a_warm_session_relaunches_after_a_rotation_and_gets_its_conversation_replayed() {
    let world = World::shared("outdated-rotation").await;
    world.new_login().await;

    let sent = world.deliver().await;

    assert!(sent.is_ok(), "{sent:?}");
    assert_eq!((world.spawns(&world.rig.key), world.stops()), (2, 1));
    let session = ts::get(&world.rig.daemon, &world.rig.key).await;
    assert_eq!((session.state, session.session_gen), (HandleState::Warm, 2));
    let turns = world.host.inner.delivered_turns();
    assert_eq!(turns.len(), 1);
    let replay = turns[0]
        .replay
        .as_ref()
        .expect("the conversation comes along");
    assert_eq!(
        (
            replay.covered_from,
            replay.covered_to,
            replay.messages.len()
        ),
        (1, 2, 2)
    );
}

#[tokio::test]
async fn a_session_on_the_current_login_is_left_alone() {
    let world = World::shared("outdated-current").await;
    let sent = world.deliver().await;
    assert!(sent.is_ok(), "{sent:?}");
    assert_eq!((world.spawns(&world.rig.key), world.stops()), (1, 0));
    assert_eq!(world.host.inner.delivered_turns()[0].replay, None);
}

#[tokio::test]
async fn a_missing_record_relaunches_only_where_the_adapter_keeps_records() {
    for (records, spawns) in [(true, 2), (false, 1)] {
        let world = World::new("outdated-record", RuntimeClass::Multiplexed, records).await;
        world.converse().await;
        world.host.opened.lock().clear();
        let sent = world.deliver().await;
        assert!(sent.is_ok(), "{records}: {sent:?}");
        assert_eq!(world.spawns(&world.rig.key), spawns, "{records}");
    }
}

#[tokio::test]
async fn a_busy_neighbour_keeps_every_session_on_the_host() {
    let world = World::shared("outdated-busy").await;
    let neighbour = world.neighbour().await;
    let key = neighbour.clone();
    store::write(&world.rig.daemon, move |tx| {
        let meta = tx.internal().agents.get_mut("b1").unwrap();
        meta.active_attempt = Some(ActiveAttempt {
            intent_key: "intent-b".into(),
            turn_id: "turn-b1-1".into(),
            turn_generation: 1,
            kind: AttemptKind::Send,
            key: AttemptKey {
                harness_key: key.harness_key,
                provider_key: key.provider_key,
                account_key: key.account_key,
            },
            session_gen: 1,
            session_bind_token: "bind-b".into(),
            pin_generation: 1,
            phase: AttemptPhase::Accepted {
                provider_turn_id: None,
            },
        });
        Ok(())
    })
    .await
    .unwrap();
    world.new_login().await;

    let waits = world.deliver().await;

    assert!(
        matches!(&waits, Err(DispatchError::Transient(reason)) if reason.contains("1 busy")),
        "{waits:?}"
    );
    assert_eq!(world.stops(), 0);
    for key in [&world.rig.key, &neighbour] {
        assert_eq!(world.state_of(key).await, HandleState::Warm);
    }
    assert_eq!(world.outbox_state().await, "pending");
}

#[tokio::test]
async fn idle_neighbours_are_hibernated_before_the_host_is_replaced() {
    let world = World::shared("outdated-idle").await;
    let neighbour = world.neighbour().await;
    world.new_login().await;

    let sent = world.deliver().await;

    assert!(sent.is_ok(), "{sent:?}");
    let paused = ts::get(&world.rig.daemon, &neighbour).await;
    assert_eq!(paused.state, HandleState::Hibernated);
    assert!(
        paused.external_session_id.is_some(),
        "it resumes its own session later"
    );
    assert_eq!(world.state_of(&world.rig.key).await, HandleState::Warm);
    assert_eq!((world.spawns(&world.rig.key), world.stops()), (2, 2));
}

#[tokio::test]
async fn a_neighbour_on_hold_refuses_the_message_before_anything_stops() {
    let world = World::shared("outdated-held").await;
    let neighbour = world.neighbour().await;
    let mut held = ts::get(&world.rig.daemon, &neighbour).await;
    held.state = HandleState::RecoveryHold;
    ts::seed(&world.rig.daemon, held).await;
    world.new_login().await;

    let refused = world.deliver().await;

    assert!(
        matches!(&refused, Err(DispatchError::NotExecuted(reason)) if reason.contains("b1 is on hold")),
        "{refused:?}"
    );
    assert_eq!(world.stops(), 0);
}

#[tokio::test]
async fn a_relaunch_that_still_reports_the_old_login_refuses_the_message_and_never_loops() {
    let world = World::shared("outdated-loop").await;
    // The host process itself is never replaced, so it stays on its old login.
    sign_in(&world.rig.daemon).await;

    let refused = world.deliver().await;

    assert!(
        matches!(&refused, Err(DispatchError::NotExecuted(reason)) if reason.contains("older login")),
        "{refused:?}"
    );
    assert_eq!((world.spawns(&world.rig.key), world.stops()), (2, 1));
    assert!(world.host.inner.delivered_turns().is_empty());
}

#[derive(Debug, Clone, Copy)]
enum Moved {
    Stop,
    Pin,
    Claim,
}

#[tokio::test]
async fn a_stop_pin_or_claim_that_moved_stops_nothing() {
    for moved in [Moved::Stop, Moved::Pin, Moved::Claim] {
        let world = World::shared("outdated-moved").await;
        world.new_login().await;
        let dispatch = world.rig.dispatch(send("hi")).await;
        match moved {
            Moved::Pin => pin_governed(&world.rig.daemon, &world.rig.key).await,
            Moved::Stop | Moved::Claim => store::write(&world.rig.daemon, move |tx| {
                if matches!(moved, Moved::Claim) {
                    tx.sql.execute(
                        "UPDATE outbox SET claim_generation = 2 WHERE intent_key = 'intent-1'",
                        [],
                    )?;
                    return Ok(());
                }
                let mut agent = tx.get::<v1::Agent>("a1").cloned().unwrap();
                agent.state = Some(v1::AgentState::Stopped as i32);
                tx.put(agent);
                Ok(())
            })
            .await
            .unwrap(),
        }
        let claim = OutboxClaim {
            intent_key: dispatch.intent_key.clone(),
            claim_generation: dispatch.claim_generation,
        };
        let auth = dispatch.authorization.as_ref().unwrap();
        let hibernator = &world.rig.hibernator;
        let released = hibernator
            .release_outdated(&world.rig.key, 1, auth, &claim, "of a test")
            .await
            .unwrap();
        let expected = match moved {
            Moved::Stop => DispatchBlock::Stopped,
            Moved::Pin | Moved::Claim => DispatchBlock::FenceMoved,
        };
        assert_eq!(released, Err(expected), "{moved:?}");
        assert_eq!(world.stops(), 0, "{moved:?}");
        assert_eq!(world.state_of(&world.rig.key).await, HandleState::Warm);
    }
}

#[tokio::test]
async fn an_unproven_exit_holds_the_session_and_relaunches_nothing() {
    let class = RuntimeClass::PerSessionSubprocess;
    let world = World::new("outdated-unproven", class, true).await;
    // A subprocess session without a recorded process: nothing can prove its exit.
    world.rig.warm().await;

    let waits = world.deliver().await;

    assert!(
        matches!(&waits, Err(DispatchError::Transient(reason)) if reason.contains("RecoveryHold")),
        "{waits:?}"
    );
    let state = world.state_of(&world.rig.key).await;
    assert_eq!(state, HandleState::RecoveryHold);
    assert_eq!(world.spawns(&world.rig.key), 0);
}

#[tokio::test]
async fn t46_a_refusal_marks_only_the_login_it_was_dispatched_under() {
    for signed_in_meanwhile in [false, true] {
        let world = World::shared("outdated-refusal").await;
        world.host.inner.fail_next_delivery(PoolError::Refused {
            error: Box::new(PoolError::TurnRejected("HTTP 401".into())),
            signal: Box::new(unauthorized()),
        });
        if signed_in_meanwhile {
            let daemon = world.rig.daemon.clone();
            *world.host.sign_in_during_delivery.lock() = Some(daemon);
        }

        let refused = world.deliver().await;

        assert!(
            matches!(refused, Err(DispatchError::Transient(_))),
            "{refused:?}"
        );
        assert_eq!(world.sign_in_required(), !signed_in_meanwhile);
        assert_eq!(world.outbox_state().await, "pending");
        let wakes = world.rig.daemon.read(|state| {
            let meta = state.internal.agents.get("a1").unwrap();
            meta.system_inbox.len()
        });
        assert_eq!(wakes, 0, "the pending message delivers itself");
    }
}

#[tokio::test]
async fn a_signal_carries_the_login_its_turn_was_dispatched_under() {
    let world = World::shared("outdated-signal").await;
    world.deliver().await.unwrap();
    let dispatched = current_login(&world.rig.daemon).await.credential_epoch;
    sign_in(&world.rig.daemon).await;
    let of = |intent: &str| {
        crate::outage::of_dispatched_login(&world.rig.ledger, intent, unauthorized())
            .credential_epoch
    };
    assert_eq!(of("intent-1"), Some(dispatched));
    assert_eq!(of("never-dispatched"), None);
}

fn stored_epoch(world: &World) -> Option<u64> {
    let intent = world.rig.daemon.read(|state| {
        let open = state.internal.agents["a1"].active_attempt.as_ref();
        open.expect("an open turn").intent_key.clone()
    });
    world
        .rig
        .ledger
        .dispatched_governance(&intent)
        .expect("an admitted turn")
        .credential_epoch
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_saved_between_the_login_check_and_the_gate_requeues_the_turn_for_a_new_process() {
    let world = World::shared("outdated-gate").await;
    let daemon = world.rig.daemon.clone();
    *world.host.sign_in_during_check.lock() = Some(daemon);

    let waits = world.deliver().await;

    assert!(
        matches!(&waits, Err(DispatchError::Transient(reason)) if reason.contains("older login")),
        "{waits:?}"
    );
    assert!(world.host.inner.delivered_turns().is_empty());
    assert_eq!(world.outbox_state().await, "pending");
    let clean = world.rig.daemon.read(|state| {
        let meta = &state.internal.agents["a1"];
        meta.active_attempt.is_none() && meta.attempt_governance.is_none()
    });
    assert!(clean, "no reservation is left");

    *world.host.runs_on.lock() = Some(current_login(&world.rig.daemon).await);
    store::write(&world.rig.daemon, |tx| {
        tx.sql.execute(
            "UPDATE outbox SET state = 'claimed', claim_generation = 1 WHERE intent_key = 'intent-1'",
            [],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    let sent = world.deliver().await;
    assert!(sent.is_ok(), "{sent:?}");
    assert_eq!((world.spawns(&world.rig.key), world.stops()), (2, 1));
    let current = current_login(&world.rig.daemon).await.credential_epoch;
    assert_eq!(stored_epoch(&world), Some(current));
}

#[tokio::test]
async fn a_late_401_rejects_only_the_login_its_process_was_started_under_also_after_a_restart() {
    for restarted in [false, true] {
        for signed_in_meanwhile in [false, true] {
            let case = format!("restarted {restarted}, signed in {signed_in_meanwhile}");
            let world = World::shared("outdated-late-401").await;
            if signed_in_meanwhile {
                let daemon = world.rig.daemon.clone();
                *world.host.sign_in_during_delivery.lock() = Some(daemon);
            }
            world.rig.enqueue_send("hello").await;
            assert_eq!(world.rig.drain().await.settled, 1, "{case}");
            let open = world.rig.daemon.read(|state| {
                let meta = &state.internal.agents["a1"];
                meta.active_attempt.clone().expect("an open turn")
            });
            let ledger = match restarted {
                false => world.rig.ledger.clone(),
                true => {
                    let ledger = Arc::new(TurnLedger::manual(world.rig.daemon.clone()));
                    let adapter = FakeAdapter::new("claude", RuntimeClass::Multiplexed);
                    adapter.script_resume_tracking(Ok(()));
                    let handle = ts::get(&world.rig.daemon, &world.rig.key).await;
                    let launch = store::launch_of(&handle, None);
                    ledger
                        .resume_tracking("a1", &open, &adapter, &launch)
                        .await
                        .expect("resumed");
                    ledger
                }
            };
            let turn = turn_of(&open);
            HealthBridge::new(ledger.clone())
                .on_provider_error("a1", &turn, unauthorized())
                .await;
            let ticket = ledger.ticket(&turn.intent_key).expect("tracked");
            ledger.settled("a1", &turn, TurnOutcome::Failed("HTTP 401".into()));
            ledger.tick().await;
            let settled = tokio::time::timeout(BOUND, ticket.wait()).await;
            assert_eq!(settled, Ok(Some(Settled::OutageClosed)), "{case}");
            assert_eq!(world.sign_in_required(), !signed_in_meanwhile, "{case}");
        }
    }
}

#[tokio::test]
async fn a_process_without_a_login_record_claims_no_login() {
    let world = World::new("outdated-unrecorded", RuntimeClass::Multiplexed, false).await;
    world.converse().await;
    world.deliver().await.unwrap();
    assert_eq!(stored_epoch(&world), None);
}

#[test]
fn only_a_daemon_that_reads_the_key_itself_may_take_the_login_of_the_gate() {
    let launch = SessionLaunch {
        pid: None,
        start_identity: None,
        external_session_id: "ext".into(),
        control_channel_uri: None,
        session_bind_token: "bind".into(),
        process_group_token: None,
    };
    let current = Some(accounts::CredentialState {
        generation: 1,
        epoch: 7,
        rejected_epoch: None,
    });
    for (class, epoch) in [
        (RuntimeClass::InProcess, Some(7)),
        (RuntimeClass::PerSessionSubprocess, None),
        (RuntimeClass::Multiplexed, None),
    ] {
        let login = ServingLogin::of(&FakeAdapter::new("claude", class), &launch);
        assert_eq!(
            login.admitted_epoch("acct", current),
            Ok(epoch),
            "{class:?}"
        );
    }
}

/// A claimed restart whose target was relaunched and not seeded yet.
async fn claimed_restart(
    world: &World,
    rotation: Option<RestartRotation>,
) -> (OutboxClaim, RestartEnvelopes) {
    store::write(&world.rig.daemon, move |tx| {
        let envelopes = RestartEnvelopes {
            rotation,
            origin: store::turn_fence(tx, "a1"),
            progress: Some(RestartProgress {
                phase: RestartPhase::Retired,
                seed_attempts: 1,
            }),
            retry: 0,
            seed: None,
        };
        tx.sql.execute(
            "INSERT INTO outbox (intent_key, kind, payload, state, claim_generation, created_cursor, target_kind, target_id)
             VALUES ('restart-1', ?1, ?2, 'claimed', 1, 0, 'agents', 'a1')",
            params![
                OUTBOX_KIND_RESTART_AGENT,
                serde_json::to_vec(&envelopes).unwrap()
            ],
        )?;
        let claim = OutboxClaim {
            intent_key: "restart-1".into(),
            claim_generation: 1,
        };
        Ok((claim, envelopes))
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn an_outdated_restart_target_is_relaunched_without_a_replay_or_a_spent_seed_attempt() {
    let world = World::shared("outdated-restart").await;
    let (claim, envelopes) = claimed_restart(&world, None).await;
    world.new_login().await;
    let lookup = |key: &SessionKey| world.rig.runner.adapter(key);
    let restarter = world.rig.runner.restarter(&lookup);
    let key = &world.rig.key;

    let target = seedable(&restarter, key, &claim, &envelopes, 1).await;

    assert_eq!(target, Ok(2));
    assert_eq!((world.spawns(key), world.stops()), (2, 1));
    let again = seedable(&restarter, key, &claim, &envelopes, 2).await;
    assert_eq!((again, world.stops()), (Ok(2), 1), "it is current now");
    let key = key.clone();
    let (progress, replay) = store::write(&world.rig.daemon, move |tx| {
        let row = store::restart_row(tx, "restart-1")?.expect("the restart row");
        let attempt = TurnAttempt {
            intent_key: "restart-1".into(),
            turn_id: "turn-a1-1".into(),
            turn_generation: 1,
        };
        let replay = store::pending_replay(tx, &key, &attempt)?;
        Ok((row.envelopes.progress, replay))
    })
    .await
    .unwrap();
    assert_eq!(progress, envelopes.progress);
    assert_eq!(replay, None, "the seed alone carries the context");
}

#[tokio::test]
async fn an_outdated_rotation_target_is_refused_and_left_running() {
    let world = World::shared("outdated-rotation-target").await;
    let rotation = RestartRotation {
        rotation_gen: 1,
        target_session_gen: 1,
        seed_ref: "seed".into(),
        retry: 0,
    };
    let (claim, envelopes) = claimed_restart(&world, Some(rotation)).await;
    world.new_login().await;
    let lookup = |key: &SessionKey| world.rig.runner.adapter(key);
    let restarter = world.rig.runner.restarter(&lookup);
    let refused = seedable(&restarter, &world.rig.key, &claim, &envelopes, 1).await;
    assert!(
        matches!(&refused, Err(DispatchError::NotExecuted(reason)) if reason.contains("rotation")),
        "{refused:?}"
    );
    assert_eq!(world.stops(), 0);
}

/// What a failover back to an account leaves: its idle session is warm, but was started for an earlier pin.
#[tokio::test]
async fn a_session_started_for_an_earlier_pin_is_relaunched_with_a_bearer_of_the_live_one() {
    use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};

    let mut world = World::new("outdated-bearer", RuntimeClass::Multiplexed, false).await;
    world.converse().await;
    let neighbour = world.neighbour().await;
    let authority = Arc::new(McpTokenAuthority::from_key([7; 32]));
    let registry = RuntimeTable::empty().with(world.host.clone());
    world.rig.hibernator = Arc::new(
        Hibernator::new(
            world.rig.daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            ts::clock(),
            Arc::new(crate::process::ProcfsHost),
        )
        .with_registry(&registry)
        .with_launch_specs(Arc::new(FixedSpec(Ok(world._cwd.0.clone()))))
        .with_token_authority(authority.clone()),
    );
    world.rig.runner = PoolRunner::new(
        world.rig.daemon.clone(),
        &registry,
        world.rig.hibernator.clone(),
        world.rig.ledger.clone(),
    );
    store::write(&world.rig.daemon, move |tx| {
        let mission = crate::state::MissionMeta {
            owner_epoch: 1,
            ..Default::default()
        };
        tx.internal().missions.insert("m1".into(), mission);
        let spec = MintTokenSpec {
            agent_id: "a1".into(),
            role_key: "implementer".into(),
            mission_id: "m1".into(),
            owner_epoch: 1,
            pin_generation: store::turn_fence(tx, "a1").pin_gen,
        };
        authority.mint_in_tx(tx, &spec).expect("the first bearer");
        Ok(())
    })
    .await
    .unwrap();
    pin_governed(&world.rig.daemon, &world.rig.key).await;
    let live = store::write(&world.rig.daemon, |tx| {
        let mut agent = tx.get::<v1::Agent>("a1").cloned().unwrap();
        agent.role_key = "implementer".into();
        tx.put(agent);
        Ok(store::turn_fence(tx, "a1").pin_gen)
    })
    .await
    .unwrap();

    let sent = world.deliver().await;

    assert!(sent.is_ok(), "{sent:?}");
    assert_eq!((world.spawns(&world.rig.key), world.stops()), (2, 1));
    assert_eq!(world.state_of(&neighbour).await, HandleState::Warm);
    let accepted: i64 = store::write(&world.rig.daemon, |tx| {
        let sql = "SELECT pin_generation FROM agent_tokens WHERE agent_id = 'a1' AND revoked = 0";
        Ok(tx.sql.query_row(sql, [], |row| row.get(0))?)
    })
    .await
    .unwrap();
    assert_eq!(u64::try_from(accepted).unwrap(), live);
    let turns = world.host.inner.delivered_turns();
    assert_eq!(turns.len(), 1);
    assert!(turns[0].replay.is_some(), "the conversation comes along");
}
