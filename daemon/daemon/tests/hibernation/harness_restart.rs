//! LD3/H3b: the restart driver end to end through the outbox worker, the real hibernator and `PoolRunner`.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::common;
use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_harness::hibernation::{Hibernator, RetireOutcome, RetirePlan, WakeOutcome};
use akort_daemon_harness::memory::FakeSampler;
use akort_daemon_harness::restart::MAX_SEED_ATTEMPTS;
use akort_daemon_harness::runner::PoolRunner;
use akort_daemon_harness::settle::TurnLedger;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::outbox::{OUTBOX_KIND_RESTART_AGENT, OUTBOX_KIND_SEND};
use akort_daemon_kernel::session::{
    HandleState, PoolError, Prepared, RuntimeClass, SessionBinding, SessionHandle, SessionKey,
    SessionLaunch,
};
use akort_daemon_kernel::state::{
    ActiveAttempt, AgentMeta, AttemptKey, AttemptKind, AttemptPhase, DaemonState, RotationState,
};
use akort_daemon_mission::dispatch_gate::OpenGate;
use akort_daemon_mission::handoff;
use akort_daemon_mission::harness::session_store::{self as store, OutboxClaim};
use akort_daemon_mission::mission::rotation::{arm_rotation_in_tx, live_session, try_apply_in_tx};
use akort_daemon_mission::mission::{
    AgentDispatch, AgentOutboxPayload, AgentRunner, DispatchAck, DispatchError, OutboxRetry,
    ReconcileOutcome, RestartEnvelopes, RestartPhase, send_intent_key,
};
use akort_daemon_mission::restart_keys::retry_key;
use akort_daemon_runtime::bound;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_proto::v1;
use akort_providers::pool::{
    CancelOutcome, FakeAdapter, FakeCall, LaunchSpec, ReattachRefused, Reattached, RuntimeAdapter,
    TerminateOutcome, TurnAccepted, TurnAttempt, TurnOutcome, TurnReconcile, TurnRequest,
};
use akort_providers::registry::RuntimeTable;
use common::{TestDir, assert_accepted, entity, meta, owner};
use parking_lot::Mutex;

const AGENT: &str = "agent-rs";
const THREAD: &str = "thread-rs";
const MISSION: &str = "mission-rs";
const OVER_CAP: u64 = 500_000;

fn key() -> SessionKey {
    SessionKey {
        agent_id: AGENT.into(),
        harness_key: "claude".into(),
        provider_key: "claude".into(),
        account_key: "acct".into(),
    }
}

/// A `FakeAdapter` whose next deliveries fail with scripted errors; every delivery attempt is counted.
struct Scripted {
    fake: Arc<FakeAdapter>,
    failures: Mutex<VecDeque<PoolError>>,
    attempts: Mutex<Vec<TurnRequest>>,
    /// Takes a REVOKING lease on this daemon right after the next spawn: the fence lands after relaunch.
    revoke_after_spawn: Mutex<Option<Arc<AkortDaemon>>>,
    /// Signalled after each provider-turn cancel, once the fake answered it.
    cancelled: tokio::sync::Notify,
    /// Applied in the next `prepare`: after the relaunch reservation, before `mark_spawning`.
    fence_before_spawn: Mutex<Option<(Arc<AkortDaemon>, PreSpawnFence)>>,
}

#[derive(Clone, Copy)]
enum PreSpawnFence {
    Pause,
    Revoke,
}

impl Scripted {
    fn fail_next(&self, errors: impl IntoIterator<Item = PoolError>) {
        self.failures.lock().extend(errors);
    }

    fn attempts(&self) -> Vec<TurnRequest> {
        self.attempts.lock().clone()
    }
}

impl RuntimeAdapter for Scripted {
    fn adapter_key(&self) -> &'static str {
        self.fake.adapter_key()
    }

    fn runtime_class(&self) -> RuntimeClass {
        self.fake.runtime_class()
    }

    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        Box::pin(async move {
            let fence = self.fence_before_spawn.lock().take();
            match fence {
                Some((daemon, PreSpawnFence::Pause)) => {
                    set_pause(&daemon, v1::PausePhase::Paused).await
                }
                Some((daemon, PreSpawnFence::Revoke)) => set_lease(&daemon, true).await,
                None => {}
            }
            self.fake.prepare(key, spec).await
        })
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            let launched = self.fake.spawn(key, spec, binding).await;
            let revoke = self.revoke_after_spawn.lock().take();
            if let Some(daemon) = revoke {
                revoke_lease(&daemon).await;
            }
            launched
        })
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        self.fake.resume(key, spec, external_session_id, binding)
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        self.fake.reattach(key, binding)
    }

    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        self.fake.terminate(launch)
    }

    fn deliver_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        Box::pin(async move {
            self.attempts.lock().push(turn.clone());
            let failure = self.failures.lock().pop_front();
            match failure {
                Some(error) => Err(error),
                None => self.fake.deliver_turn(launch, turn).await,
            }
        })
    }

    fn reconcile_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        self.fake.reconcile_turn(launch, intent_key)
    }

    fn turn_identity<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Option<String>> {
        self.fake.turn_identity(launch, attempt)
    }

    fn cancel_provider_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: &'a str,
    ) -> Io<'a, CancelOutcome> {
        Box::pin(async move {
            let outcome = self
                .fake
                .cancel_provider_turn(launch, attempt, provider_turn_id)
                .await;
            self.cancelled.notify_one();
            outcome
        })
    }
}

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

struct Rig {
    dir: TestDir,
    daemon: Arc<AkortDaemon>,
    adapter: Arc<Scripted>,
    hibernator: Arc<Hibernator>,
    runner: PoolRunner,
}

fn open(dir: &TestDir) -> Arc<AkortDaemon> {
    common::open_plain(dir, ids::ENV_LOCAL, common::clock())
}

fn runtime(daemon: &Arc<AkortDaemon>) -> (Arc<Scripted>, Arc<Hibernator>, PoolRunner) {
    let adapter = Arc::new(Scripted {
        fake: Arc::new(FakeAdapter::new(
            "claude",
            RuntimeClass::PerSessionSubprocess,
        )),
        failures: Mutex::new(VecDeque::new()),
        attempts: Mutex::new(Vec::new()),
        revoke_after_spawn: Mutex::new(None),
        cancelled: tokio::sync::Notify::new(),
        fence_before_spawn: Mutex::new(None),
    });
    let registry = RuntimeTable::empty().with(adapter.clone());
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
    let ledger = Arc::new(TurnLedger::new(daemon.clone()));
    let runner = PoolRunner::new(daemon.clone(), &registry, hibernator.clone(), ledger);
    (adapter, hibernator, runner)
}

/// A Waiting lead in a live mission, on a claude/opus pin, with a warm session at gen 1 and some transcript.
async fn rig(label: &str) -> Rig {
    let dir = TestDir::new(label);
    let daemon = open(&dir);
    bound::harness::write(&daemon, |tx| {
        tx.put(v1::Mission {
            r#ref: Some(tx.make_ref("missions", MISSION, 1)),
            pause_phase: Some(v1::PausePhase::Live as i32),
            ..Default::default()
        });
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", AGENT, 1)),
            thread_id: THREAD.into(),
            role_key: "lead".into(),
            state: Some(v1::AgentState::Waiting as i32),
            ..Default::default()
        });
        tx.internal().agents.insert(
            AGENT.into(),
            AgentMeta {
                mission_id: MISSION.into(),
                turn_settled: true,
                ..Default::default()
            },
        );
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", AGENT, 1)),
            agent_id: AGENT.into(),
            route: Some(v1::RouteTarget {
                harness_key: "claude".into(),
                model_key: "opus".into(),
                pool_key: "pool".into(),
                ..Default::default()
            }),
            account_key: "acct".into(),
            generation: 1,
            ..Default::default()
        });
        tx.put(v1::Account {
            r#ref: Some(tx.make_ref("accounts", "acct", 1)),
            harness_key: "claude".into(),
            status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
            health: Some(v1::AccountHealth::Healthy as i32),
            ..Default::default()
        });
        akort_daemon_routing::routing::accounts::register_source(
            tx,
            "claude",
            "acct",
            "acct",
            0,
            akort_daemon_routing::routing::accounts::SourceBinding::OwnHome,
        )
        .expect("source");
        for (ordinal, (role, text)) in [
            (
                v1::TranscriptSpeakerRole::TranscriptSpeakerOwner,
                "build the parser",
            ),
            (
                v1::TranscriptSpeakerRole::TranscriptSpeakerAgent,
                "parser drafted",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("transcript-rs-{ordinal}");
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", &id, 1)),
                thread_id: THREAD.into(),
                turn_id: "turn-old".into(),
                ordinal: ordinal as u64 + 1,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    text: text.into(),
                    author_role: Some(role as i32),
                    ..Default::default()
                })),
                ..Default::default()
            });
        }
        Ok(())
    })
    .await
    .expect("seed agent");
    let (adapter, hibernator, runner) = runtime(&daemon);
    let turn = bound::harness::write(&daemon, |tx| Ok(store::turn_fence(tx, AGENT)))
        .await
        .unwrap();
    let launched = hibernator.launch_fresh(&key(), turn).await.expect("launch");
    assert!(
        matches!(launched, WakeOutcome::Resumed { session_gen: 1, .. }),
        "{launched:?}"
    );
    Rig {
        dir,
        daemon,
        adapter,
        hibernator,
        runner,
    }
}

impl Rig {
    async fn owner_restart(&self, policy: v1::ContextPolicy) {
        let receipt = self
            .daemon
            .submit(
                &owner(),
                v1::RestartAgentRequest {
                    meta: meta(entity(AGENT), 0),
                    context_policy: Some(policy as i32),
                },
            )
            .await
            .expect("restart");
        assert_accepted(&receipt);
    }

    /// Arms an over-cap rotation on the live session and applies it: one RestartAgent(Compact) with its envelope.
    async fn rotate(&self) -> u64 {
        self.daemon
            .host(|tx| {
                let session = live_session(tx, AGENT);
                arm_rotation_in_tx(tx, AGENT, OVER_CAP, session.as_ref())?;
                let gen_ = tx.internal_ref().agents[AGENT]
                    .rotation
                    .as_ref()
                    .expect("armed")
                    .rotation_gen;
                assert_eq!(
                    try_apply_in_tx(tx, AGENT, gen_)?,
                    akort_daemon_mission::mission::rotation::ApplyOutcome::Applied
                );
                Ok(gen_)
            })
            .await
            .expect("host")
            .expect("rotate")
    }

    async fn chunk_text(&self, artifact_id: &str) -> Option<String> {
        let id = format!("{artifact_id}/0");
        bound::harness::write(&self.daemon, move |tx| {
            Ok(tx
                .get::<v1::Chunk>(&id)
                .map(|chunk| String::from_utf8(chunk.data.clone()).expect("utf8 chunk")))
        })
        .await
        .unwrap()
    }

    async fn handoff_packet_rows(&self) -> i64 {
        bound::harness::write(&self.daemon, |tx| {
            Ok(tx
                .sql
                .query_row("SELECT COUNT(*) FROM handoff_packets", [], |row| row.get(0))
                .unwrap())
        })
        .await
        .unwrap()
    }

    /// Appends one owner message after the newest transcript item of the agent's thread.
    async fn say(&self, text: &'static str) {
        bound::harness::write(&self.daemon, move |tx| {
            let next = tx.transcripts().max_ordinal(THREAD).expect("newest") + 1;
            let id = format!("transcript-say-{next}");
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", &id, 1)),
                thread_id: THREAD.into(),
                turn_id: format!("turn-say-{next}"),
                ordinal: next,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    text: text.into(),
                    author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
                    ..Default::default()
                })),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn drain(&self) -> akort_daemon_mission::mission::AgentOutboxReport {
        self.daemon
            .drain_agent_outbox(&self.runner)
            .await
            .expect("drain")
    }

    async fn session(&self) -> SessionHandle {
        bound::harness::write(&self.daemon, |tx| store::load(tx.sql, &key()))
            .await
            .unwrap()
            .expect("session")
    }

    async fn move_source_gen(&self) {
        bound::harness::write(&self.daemon, |tx| {
            tx.sql
                .execute(
                    "UPDATE session_handles SET session_gen = 7 WHERE agent_id = ?1",
                    [AGENT],
                )
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    }

    /// `(intent_key, state, envelopes)` of every restart row, oldest first.
    async fn restarts(&self) -> Vec<(String, String, RestartEnvelopes)> {
        bound::harness::write(&self.daemon, |tx| {
            let keys: Vec<String> = {
                let mut stmt = tx
                    .sql
                    .prepare(
                        "SELECT intent_key FROM outbox WHERE kind = ?1 ORDER BY created_cursor, intent_key",
                    )
                    .unwrap();
                stmt.query_map([OUTBOX_KIND_RESTART_AGENT], |row| row.get(0))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap()
            };
            let mut rows = Vec::new();
            for intent_key in keys {
                let row = store::restart_row(tx, &intent_key)?.expect("row");
                rows.push((intent_key, row.state, row.envelopes));
            }
            Ok(rows)
        })
        .await
        .unwrap()
    }

    fn agent(&self) -> (Option<v1::AgentState>, bool) {
        self.daemon.read(|state| {
            (
                state
                    .get::<v1::Agent>(AGENT)
                    .and_then(|agent| agent.state)
                    .and_then(|raw| v1::AgentState::try_from(raw).ok()),
                state.internal.agents[AGENT].turn_settled,
            )
        })
    }

    fn rotation_state(&self) -> Option<RotationState> {
        self.daemon.read(|state| {
            state.internal.agents[AGENT]
                .rotation
                .as_ref()
                .map(|intent| intent.state)
        })
    }

    fn active(&self) -> Option<ActiveAttempt> {
        self.daemon
            .read(|state| state.internal.agents[AGENT].active_attempt.clone())
    }

    /// Records `attempt` as the agent's open attempt and moves the agent's turn to `turn_generation`.
    async fn hold_attempt(&self, attempt: ActiveAttempt, turn_generation: u64) {
        bound::harness::write(&self.daemon, move |tx| {
            let meta = tx.internal().agents.get_mut(AGENT).unwrap();
            meta.active_attempt = Some(attempt);
            meta.turn_id = "turn-now".into();
            meta.turn_generation = turn_generation;
            Ok(())
        })
        .await
        .unwrap();
    }

    /// A pending Send, as `SendRequest` writes one, stamped with the agent's live turn fence.
    async fn enqueue_send(&self, command_id: &str) -> String {
        let payload = AgentOutboxPayload::Send {
            agent_id: AGENT.into(),
            thread_id: THREAD.into(),
            turn_id: format!("turn-{command_id}"),
            turn_generation: 1,
            payload_text: format!("send {command_id}"),
            attachments: Vec::new(),
            command_id: command_id.into(),
            actor: String::new(),
            device_id: String::new(),
            target_bytes: Vec::new(),
            result_ref_bytes: Vec::new(),
            revision: 0,
        };
        let mut value = serde_json::to_value(&payload).unwrap();
        let key = send_intent_key(AGENT, "", "", command_id);
        let intent_key = key.clone();
        bound::harness::write(&self.daemon, move |tx| {
            value["origin"] = serde_json::to_value(store::turn_fence(tx, AGENT)).unwrap();
            tx.enqueue(
                intent_key,
                OUTBOX_KIND_SEND,
                ("agents", AGENT),
                serde_json::to_vec(&value).unwrap(),
            );
            Ok(())
        })
        .await
        .unwrap();
        key
    }

    fn calls(&self, pick: impl Fn(&FakeCall) -> bool) -> usize {
        self.adapter
            .fake
            .calls()
            .iter()
            .filter(|call| pick(call))
            .count()
    }

    fn spawns(&self) -> usize {
        self.calls(|call| matches!(call, FakeCall::Spawn(_) | FakeCall::Resume { .. }))
    }

    fn terminates(&self) -> usize {
        self.calls(|call| matches!(call, FakeCall::Terminate(_)))
    }

    /// The one seed the runtime accepted, asserting it reached a fresh session at gen 2 and stamped `Seeded`.
    async fn seeded(&self) -> TurnRequest {
        let seeds = self.adapter.fake.delivered_turns();
        assert_eq!(seeds.len(), 1, "exactly one seed delivered: {seeds:?}");
        let session = self.session().await;
        assert_eq!((session.state, session.session_gen), (HandleState::Warm, 2));
        let rows = self.restarts().await;
        let (_, state, envelopes) = rows.last().expect("restart row");
        assert_eq!(state, "done");
        assert!(
            matches!(
                envelopes.progress.as_ref().map(|p| &p.phase),
                Some(RestartPhase::Seeded(_))
            ),
            "{envelopes:?}"
        );
        seeds[0].clone()
    }
}

#[tokio::test]
async fn owner_keep_replays_transcript() {
    let rig = rig("restart-keep").await;
    rig.owner_restart(v1::ContextPolicy::Keep).await;

    assert_eq!(rig.drain().await.settled, 1);

    let seed = rig.seeded().await;
    let replay = seed.replay.expect("keep replays the transcript");
    let texts: Vec<&str> = replay.messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["build the parser", "parser drafted"]);
    assert!(replay.summary.is_none());
    assert!(seed.text.contains("replayed above"), "{}", seed.text);
    assert_eq!(rig.terminates(), 1, "the old session was retired");
}

#[tokio::test]
async fn owner_compact_seeds_packet() {
    let rig = rig("restart-compact").await;
    rig.owner_restart(v1::ContextPolicy::Compact).await;

    assert_eq!(rig.drain().await.settled, 1);

    let seed = rig.seeded().await;
    let replay = seed.replay.expect("compact seeds a packet");
    assert!(replay.messages.is_empty(), "no transcript replay");
    let artifact = handoff::owner_artifact_id(AGENT, 1, &rig.restarts().await[0].0);
    assert_eq!(replay.packet_id, artifact);
    let chunk = rig.chunk_text(&artifact).await.expect("owner packet chunk");
    assert_eq!(replay.summary.as_deref(), Some(chunk.as_str()));
    assert!(chunk.contains("[#1 owner] build the parser"), "{chunk}");
    assert!(!chunk.contains("scope_manage"), "{chunk}");
    assert_eq!(rig.handoff_packet_rows().await, 0, "no route replay row");
    assert!(seed.text.contains("from the seed above"), "{}", seed.text);
}

#[tokio::test]
async fn second_owner_compact_same_pin_gen_covers_new_turns() {
    let rig = rig("restart-compact-twice").await;
    let ledger = Arc::new(TurnLedger::manual(rig.daemon.clone()));
    let registry = RuntimeTable::empty().with(rig.adapter.clone());
    let runner = PoolRunner::new(
        rig.daemon.clone(),
        &registry,
        rig.hibernator.clone(),
        ledger.clone(),
    );
    rig.owner_restart(v1::ContextPolicy::Compact).await;
    let report = rig.daemon.drain_agent_outbox(&runner).await.expect("drain");
    assert_eq!(report.settled, 1);
    let first_seed = rig.active().expect("the first seed's turn is open");
    terminal(&ledger, &first_seed).await;
    rig.say("now write the lexer").await;
    rig.owner_restart(v1::ContextPolicy::Compact).await;
    let report = rig.daemon.drain_agent_outbox(&runner).await.expect("drain");
    assert_eq!(report.settled, 1);

    let seeds = rig.adapter.fake.delivered_turns();
    assert_eq!(seeds.len(), 2, "{seeds:?}");
    let rows = rig.restarts().await;
    let (first, second) = (
        handoff::owner_artifact_id(AGENT, 1, &rows[0].0),
        handoff::owner_artifact_id(AGENT, 1, &rows[1].0),
    );
    assert_ne!(first, second);
    let summary = |turn: &TurnRequest| turn.replay.as_ref().and_then(|r| r.summary.clone());
    let first_chunk = rig.chunk_text(&first).await.expect("first packet");
    let second_chunk = rig.chunk_text(&second).await.expect("second packet");
    assert_eq!(summary(&seeds[0]), Some(first_chunk.clone()));
    assert_eq!(summary(&seeds[1]), Some(second_chunk.clone()));
    assert!(
        !first_chunk.contains("now write the lexer"),
        "{first_chunk}"
    );
    assert!(
        second_chunk.contains("now write the lexer"),
        "{second_chunk}"
    );
}

#[tokio::test]
async fn route_switch_compact_restart_seeds_handoff_chunk() {
    let rig = rig("restart-route-switch").await;
    rig.daemon
        .host(|tx| {
            let from = tx.get::<v1::Pin>(AGENT).cloned().expect("pin");
            let to = v1::Pin {
                r#ref: Some(tx.make_ref("pins", AGENT, 2)),
                route: Some(v1::RouteTarget {
                    harness_key: "claude".into(),
                    model_key: "sonnet".into(),
                    pool_key: "pool".into(),
                    ..Default::default()
                }),
                generation: 2,
                ..from.clone()
            };
            tx.put(to.clone());
            handoff::commit(tx, Some(&from), &to, v1::ContextPolicy::Compact)?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("route switch commit");

    assert_eq!(rig.drain().await.settled, 1);

    let seed = rig.seeded().await;
    let replay = seed.replay.expect("compact seeds the route packet");
    let artifact = handoff::artifact_id(AGENT, 2);
    assert_eq!(replay.packet_id, artifact);
    let chunk = rig.chunk_text(&artifact).await.expect("route packet chunk");
    assert_eq!(replay.summary.as_deref(), Some(chunk.as_str()));
    assert!(
        chunk.contains("Handoff to claude/sonnet at pin generation 2"),
        "{chunk}"
    );
    assert!(chunk.contains("[#1 owner] build the parser"), "{chunk}");
    let rows = rig.restarts().await;
    assert!(
        rig.chunk_text(&handoff::owner_artifact_id(AGENT, 2, &rows[0].0))
            .await
            .is_none(),
        "the route packet was read, none synthesized"
    );
}

#[tokio::test]
async fn owner_fresh_header_only() {
    let rig = rig("restart-fresh").await;
    rig.owner_restart(v1::ContextPolicy::Fresh).await;

    assert_eq!(rig.drain().await.settled, 1);

    let seed = rig.seeded().await;
    assert!(seed.replay.is_none(), "fresh carries no packet");
    assert!(seed.text.contains("restarted fresh"), "{}", seed.text);
    assert!(!seed.text.contains("build the parser"));
}

#[tokio::test]
async fn rotation_restart_seeds_target_session_from_the_rotation_seed() {
    let rig = rig("restart-rotation").await;
    let gen_ = rig.rotate().await;

    assert_eq!(rig.drain().await.settled, 1);

    let seed = rig.seeded().await;
    let replay = seed.replay.expect("seed packet");
    assert_eq!(replay.packet_id, format!("rotation-seed:{AGENT}:{gen_}"));
    assert!(replay.summary.is_some_and(|s| s.contains("Rotation seed")));
    assert_eq!(rig.rotation_state(), Some(RotationState::Applied));
}

#[tokio::test]
async fn source_mismatch_not_executed_no_spawn() {
    let rig = rig("restart-source-mismatch").await;
    rig.rotate().await;
    rig.move_source_gen().await;
    let (spawns, terminates) = (rig.spawns(), rig.terminates());

    rig.drain().await;

    assert_eq!(
        (rig.spawns(), rig.terminates()),
        (spawns, terminates),
        "a stale source is neither retired nor relaunched"
    );
    assert!(rig.adapter.attempts().is_empty());
    assert_eq!(rig.session().await.session_gen, 7);
}

#[tokio::test]
async fn native_resume_to_gen_plus_1_never_counts_as_target() {
    let rig = rig("restart-native-resume").await;
    rig.rotate().await;
    let idle = |running: bool| {
        bound::harness::write(&rig.daemon, move |tx| {
            let state = match running {
                true => v1::AgentState::Running,
                false => v1::AgentState::Waiting,
            };
            let mut agent = tx.get::<v1::Agent>(AGENT).cloned().unwrap();
            agent.state = Some(state as i32);
            tx.put(agent);
            tx.internal().agents.get_mut(AGENT).unwrap().turn_settled = !running;
            Ok(())
        })
    };
    // The session idles out and natively resumes to the target gen before the restart is planned.
    idle(false).await.unwrap();
    rig.hibernator.hibernate(&key()).await.expect("hibernate");
    let woke = rig.hibernator.wake(&key()).await.expect("wake");
    idle(true).await.unwrap();
    assert!(
        matches!(woke, WakeOutcome::Resumed { session_gen: 2, .. }),
        "native resume lands on the target gen: {woke:?}"
    );

    rig.drain().await;
    rig.drain().await;

    assert!(
        rig.adapter.attempts().is_empty(),
        "a natively resumed gen+1 is not a fresh descendant and is never seeded"
    );
    assert_eq!(rig.rotation_state(), Some(RotationState::Abandoned));
    assert_eq!(rig.agent(), (Some(v1::AgentState::Waiting), true));
}

#[tokio::test]
async fn t10_confirmed_non_execution_retries_once_then_caps() {
    let rig = rig("restart-t10").await;
    rig.rotate().await;
    rig.move_source_gen().await;

    rig.drain().await;
    let rows = rig.restarts().await;
    assert_eq!(
        rows.len(),
        2,
        "one tx: the first is done and `:r1` enqueued"
    );
    assert_eq!(rows[0].1, "done");
    assert_eq!(rows[1].0, retry_key(&rows[0].0));
    assert_eq!(rows[1].1, "pending");
    assert_eq!(rows[1].2.rotation.as_ref().map(|r| r.retry), Some(1));
    assert_eq!(rig.rotation_state(), Some(RotationState::Applied));

    rig.drain().await;
    rig.drain().await;

    let rows = rig.restarts().await;
    assert_eq!(rows.len(), 2, "the cap holds: no `:r1:r1`");
    assert!(rows.iter().all(|(_, state, _)| state == "done"));
    assert_eq!(rig.rotation_state(), Some(RotationState::Abandoned));
    assert_eq!(
        rig.agent(),
        (Some(v1::AgentState::Waiting), true),
        "OD2: the restart turn is settled once nothing of it runs"
    );
}

async fn revoke_lease(daemon: &Arc<AkortDaemon>) {
    set_lease(daemon, true).await;
}

async fn set_lease(daemon: &Arc<AkortDaemon>, revoking: bool) {
    daemon
        .host(move |tx| {
            tx.put(v1::Lease {
                r#ref: Some(tx.make_ref("leases", "lease-rs", 1)),
                holder_id: AGENT.into(),
                state: revoking.then_some(v1::LeaseState::Revoking as i32),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
}

async fn set_pause(daemon: &Arc<AkortDaemon>, phase: v1::PausePhase) {
    daemon
        .host(move |tx| {
            let mut mission = tx.get::<v1::Mission>(MISSION).cloned().expect("mission");
            mission.pause_phase = Some(phase as i32);
            tx.put(mission);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
}

/// A fence lands between the relaunch reservation and its spawn, then clears: the unstarted target relaunches at the same gen, never held.
async fn fenced_relaunch_then_cleared_completes(label: &str, fence: PreSpawnFence, rotation: bool) {
    let rig = rig(label).await;
    match rotation {
        true => drop(rig.rotate().await),
        false => rig.owner_restart(v1::ContextPolicy::Fresh).await,
    }
    *rig.adapter.fence_before_spawn.lock() = Some((rig.daemon.clone(), fence));

    let report = rig.drain().await;

    assert_eq!((report.settled, report.failed), (0, 0), "{report:?}");
    assert_eq!(rig.spawns(), 1, "only the rig's own launch spawned");
    let cancelled = rig.session().await;
    assert_eq!(
        (cancelled.state, cancelled.session_gen),
        (HandleState::Hibernated, 1),
        "the unstarted reservation consumed no generation"
    );
    let (intent_key, restored) = bound::harness::write(&rig.daemon, move |tx| {
        let (intent_key,): (String,) = tx.sql.query_row(
            "SELECT intent_key FROM outbox WHERE kind = ?1",
            [OUTBOX_KIND_RESTART_AGENT],
            |row| Ok((row.get(0)?,)),
        )?;
        let row = store::restart_row(tx, &intent_key)?.expect("restart row");
        let restored = row.retired_source.expect("retired source").is(&cancelled)
            && cancelled.session_bind_token.is_none()
            && cancelled.resume_attempt_id.is_none()
            && store::session_process(tx, &key()).is_none();
        Ok((intent_key, restored))
    })
    .await
    .unwrap();
    assert!(
        restored,
        "exactly the retired source, no binding or process"
    );
    assert_eq!(rig.active(), None, "nothing was reserved for delivery");
    assert!(rig.adapter.fake.delivered_turns().is_empty());
    let rows = rig.restarts().await;
    assert_eq!((rows.len(), rows[0].1.as_str()), (1, "pending"), "{rows:?}");
    assert_eq!(rows[0].0, intent_key);

    match fence {
        PreSpawnFence::Pause => set_pause(&rig.daemon, v1::PausePhase::Live).await,
        PreSpawnFence::Revoke => set_lease(&rig.daemon, false).await,
    }
    let report = rig.drain().await;

    assert_eq!(report.settled, 1, "{report:?}");
    let seeds = rig.adapter.fake.delivered_turns();
    assert_eq!(seeds.len(), 1, "exactly one seed delivered: {seeds:?}");
    let session = rig.session().await;
    assert_eq!(
        (session.state, session.session_gen),
        (HandleState::Warm, 2),
        "relaunched at the target gen, never recovery_hold"
    );
    assert_eq!(rig.spawns(), 2, "one relaunch spawn");
    let rows = rig.restarts().await;
    assert_eq!(rows.len(), 1, "T10 `:r1` unspent: {rows:?}");
    assert_eq!(rows[0].1, "done");
    assert!(
        matches!(
            rows[0].2.progress.as_ref().map(|p| &p.phase),
            Some(RestartPhase::Seeded(_))
        ),
        "{rows:?}"
    );
    if rotation {
        assert_eq!(rig.rotation_state(), Some(RotationState::Applied));
    }
}

#[tokio::test]
async fn pause_during_relaunch_then_resume_completes_restart() {
    fenced_relaunch_then_cleared_completes("restart-pause-relaunch", PreSpawnFence::Pause, false)
        .await;
}

#[tokio::test]
async fn lease_revoked_during_relaunch_then_regrant_completes_restart() {
    fenced_relaunch_then_cleared_completes("restart-revoke-relaunch", PreSpawnFence::Revoke, false)
        .await;
}

#[tokio::test]
async fn rotation_relaunch_cancelled_by_pause_completes_at_its_target_gen() {
    fenced_relaunch_then_cleared_completes("restart-rotate-pause", PreSpawnFence::Pause, true)
        .await;
}

/// The lease is revoked after the relaunch, so only the seed's own reservation gate can refuse it.
#[tokio::test]
async fn lease_revoked_between_plan_and_seed_stamp() {
    let rig = rig("restart-revoking").await;
    rig.owner_restart(v1::ContextPolicy::Compact).await;
    *rig.adapter.revoke_after_spawn.lock() = Some(rig.daemon.clone());

    let report = rig.drain().await;

    assert_eq!((report.settled, report.failed, report.retried), (0, 0, 0));
    assert!(
        rig.adapter.attempts().is_empty(),
        "no seed reached the provider"
    );
    let session = rig.session().await;
    // D6/H6: commit_resumed refuses warm once the lease is REVOKING, so the launch is abandoned into a hold.
    assert_eq!(
        (session.state, session.session_gen),
        (HandleState::RecoveryHold, 2),
        "the relaunch reached the fence before warm"
    );
    let rows = rig.restarts().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].1, "pending",
        "requeued for the gate, not failed or retried"
    );
    assert_eq!(
        rows[0].2.progress.as_ref().map(|p| &p.phase),
        Some(&RestartPhase::Retired)
    );
    assert_eq!(rig.active(), None, "the refused seed reserved nothing");
}

#[tokio::test]
async fn repeated_429_exactly_three_then_waiting() {
    let rig = rig("restart-429").await;
    rig.adapter.fail_next(
        (0..=MAX_SEED_ATTEMPTS).map(|_| PoolError::Launch("HTTP 429 Too Many Requests".into())),
    );
    rig.owner_restart(v1::ContextPolicy::Compact).await;

    for _ in 0..MAX_SEED_ATTEMPTS + 2 {
        rig.drain().await;
    }

    assert_eq!(
        rig.adapter.attempts().len(),
        MAX_SEED_ATTEMPTS as usize,
        "exactly MAX_SEED_ATTEMPTS seed requests"
    );
    let rows = rig.restarts().await;
    assert_eq!(rows.len(), 1, "seed retries are counted, not re-enqueued");
    assert_eq!(rows[0].1, "done");
    assert_eq!(rig.agent(), (Some(v1::AgentState::Waiting), true));
}

#[tokio::test]
async fn permanent_400_failed_settled_waiting() {
    let rig = rig("restart-400").await;
    rig.adapter
        .fail_next([PoolError::TurnRejected("HTTP 400 Bad Request".into())]);
    rig.owner_restart(v1::ContextPolicy::Compact).await;

    assert_eq!(rig.drain().await.failed, 1);

    assert_eq!(rig.adapter.attempts().len(), 1);
    assert_eq!(rig.restarts().await[0].1, "done");
    assert_eq!(rig.agent(), (Some(v1::AgentState::Waiting), true));
    let active = rig
        .daemon
        .read(|state| state.internal.agents[AGENT].active_attempt.clone());
    assert_eq!(active, None, "the rejected seed's reservation is released");
}

fn refused(error: PoolError, status: u16) -> PoolError {
    PoolError::Refused {
        error: Box::new(error),
        signal: Box::new(akort_daemon_kernel::session::ProviderSignal {
            http_status: Some(status),
            ..Default::default()
        }),
    }
}

#[tokio::test]
async fn typed_permanent_seed_refusal_fails_once_and_waits() {
    let rig = rig("restart-refused-400").await;
    rig.adapter.fail_next([refused(
        PoolError::TurnRejected("HTTP 400 Bad Request".into()),
        400,
    )]);
    rig.owner_restart(v1::ContextPolicy::Compact).await;

    assert_eq!(rig.drain().await.failed, 1);
    rig.drain().await;

    assert_eq!(rig.adapter.attempts().len(), 1, "never retried");
    assert_eq!(rig.restarts().await[0].1, "done");
    assert_eq!(rig.agent(), (Some(v1::AgentState::Waiting), true));
}

#[tokio::test]
async fn typed_transient_seed_refusal_retries_once() {
    let rig = rig("restart-refused-503").await;
    rig.adapter.fail_next([refused(
        PoolError::Launch("HTTP 503 Service Unavailable".into()),
        503,
    )]);
    rig.owner_restart(v1::ContextPolicy::Compact).await;

    for _ in 0..MAX_SEED_ATTEMPTS + 2 {
        rig.drain().await;
    }

    assert_eq!(rig.adapter.attempts().len(), 2, "one retry, then accepted");
    let rows = rig.restarts().await;
    assert_eq!(rows.len(), 1, "the retry is counted, not re-enqueued");
    assert_eq!(rows[0].1, "done");
}

/// Takes the real claim, then never returns, as a daemon that crashes mid-dispatch.
struct Hang(Arc<tokio::sync::Notify>);

impl AgentRunner for Hang {
    fn dispatch(&self, _intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
        Box::pin(async move {
            self.0.notify_one();
            std::future::pending().await
        })
    }
}

#[tokio::test]
async fn crash_claimed_before_retire_reopen_executes_once() {
    let rig = rig("restart-crash").await;
    rig.owner_restart(v1::ContextPolicy::Compact).await;
    let claimed = Arc::new(tokio::sync::Notify::new());
    let daemon = rig.daemon.clone();
    let hang = Hang(claimed.clone());
    let worker = tokio::spawn(async move { daemon.drain_agent_outbox(&hang).await });
    claimed.notified().await;
    worker.abort();
    let _ = worker.await;
    let Rig {
        dir,
        daemon,
        adapter,
        hibernator,
        runner,
    } = rig;
    drop((adapter, hibernator, runner));
    common::shutdown(daemon);

    let daemon = open(&dir);
    let (adapter, hibernator, runner) = runtime(&daemon);
    let reopened = Rig {
        dir,
        daemon,
        adapter,
        hibernator,
        runner,
    };
    assert_eq!(
        reopened.restarts().await[0].1,
        "claimed",
        "the claim survived the crash"
    );
    reopened
        .hibernator
        .reconcile_on_boot()
        .await
        .expect("boot reconcile");

    for _ in 0..3 {
        reopened.drain().await;
    }

    assert_eq!(
        reopened.adapter.attempts().len(),
        1,
        "the restart executed exactly once"
    );
    assert_eq!(
        reopened.calls(|call| matches!(call, FakeCall::Resume { .. })),
        0,
        "W0-F1: the old context is never natively woken before the restart plan retires it"
    );
    let rows = reopened.restarts().await;
    assert!(rows.iter().all(|(_, state, _)| state == "done"), "{rows:?}");
    assert!(matches!(
        rows.last()
            .and_then(|(_, _, e)| e.progress.as_ref())
            .map(|p| &p.phase),
        Some(RestartPhase::Seeded(_))
    ));
}

/// Retires and relaunches the claimed restart through the real hibernator, then hangs before its seed: the crash point.
struct RelaunchThenHang<'a> {
    daemon: &'a Arc<AkortDaemon>,
    hibernator: &'a Hibernator,
    relaunched: Arc<tokio::sync::Notify>,
}

impl AgentRunner for RelaunchThenHang<'_> {
    fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
        Box::pin(async move {
            let claim = OutboxClaim {
                intent_key: intent.intent_key.clone(),
                claim_generation: intent.claim_generation,
            };
            let source = bound::harness::write(self.daemon, |tx| store::load(tx.sql, &key()))
                .await
                .unwrap()
                .expect("source");
            let origin = bound::harness::write(self.daemon, |tx| Ok(store::turn_fence(tx, AGENT)))
                .await
                .unwrap();
            let plan = RetirePlan {
                claim: claim.clone(),
                origin,
                source: source.fence(),
            };
            let retired = self.hibernator.retire(&key(), plan).await;
            assert!(
                matches!(retired, Ok(RetireOutcome::Retired(_))),
                "{retired:?}"
            );
            let woke = self
                .hibernator
                .relaunch_retired(&key(), &claim, origin)
                .await;
            assert!(
                matches!(woke, Ok(WakeOutcome::Resumed { session_gen: 2, .. })),
                "{woke:?}"
            );
            self.relaunched.notify_one();
            std::future::pending().await
        })
    }
}

/// Counts the dispatches `PoolRunner` is handed.
struct Counting<'a> {
    inner: &'a PoolRunner,
    dispatches: std::sync::atomic::AtomicUsize,
}

impl AgentRunner for Counting<'_> {
    fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
        self.dispatches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.dispatch(intent)
    }

    fn dispatched<'a>(&'a self, intent_key: &'a str) -> Io<'a, ()> {
        self.inner.dispatched(intent_key)
    }

    fn reconcile(&self, intent_key: &str) -> Io<'_, Result<ReconcileOutcome, DispatchError>> {
        self.inner.reconcile(intent_key)
    }
}

#[tokio::test]
async fn relaunch_of_a_natively_hibernated_target_holds_across_drains_and_reopen() {
    let rig = rig("restart-relaunch-held").await;
    rig.owner_restart(v1::ContextPolicy::Fresh).await;
    let relaunched = Arc::new(tokio::sync::Notify::new());
    let crash = RelaunchThenHang {
        daemon: &rig.daemon,
        hibernator: &rig.hibernator,
        relaunched: relaunched.clone(),
    };
    tokio::select! {
        _ = rig.daemon.drain_agent_outbox(&crash) => panic!("the drain hangs before its seed"),
        _ = relaunched.notified() => {}
    }
    drop(crash);
    let Rig { dir, daemon, .. } = rig;
    common::shutdown(daemon);

    let mut dir = Some(dir);
    let mut held = None;
    for _ in 0..2 {
        let daemon = open(dir.as_ref().expect("dir"));
        let (adapter, hibernator, runner) = runtime(&daemon);
        let rig = Rig {
            dir: dir.take().expect("dir"),
            daemon,
            adapter,
            hibernator,
            runner,
        };
        rig.hibernator
            .reconcile_on_boot()
            .await
            .expect("boot reconcile");
        let counting = Counting {
            inner: &rig.runner,
            dispatches: Default::default(),
        };
        for _ in 0..3 {
            let report = rig
                .daemon
                .drain_agent_outbox(&counting)
                .await
                .expect("drain");
            assert_eq!((report.settled, report.failed), (0, 0), "{report:?}");
        }
        let dispatches = counting.dispatches.into_inner();
        assert_eq!(
            dispatches,
            usize::from(held.is_none()),
            "one refused relaunch takes the hold; no later drain reaches the restart plan"
        );
        let session = rig.session().await;
        assert_eq!(
            (session.state, session.session_gen),
            (HandleState::RecoveryHold, 2),
            "the unproven target is durably held, never relaunched"
        );
        assert_eq!(*held.get_or_insert_with(|| session.clone()), session);
        assert_eq!(rig.spawns(), 0, "nothing spawns or wakes natively");
        assert!(
            rig.adapter.attempts().is_empty(),
            "no seed reaches a provider"
        );
        let rows = rig.restarts().await;
        assert_eq!(
            rows.last().map(|(_, state, _)| state.as_str()),
            Some("pending"),
            "the restart stays open, gated by the hold: {rows:?}"
        );
        let Rig {
            dir: kept, daemon, ..
        } = rig;
        dir = Some(kept);
        common::shutdown(daemon);
    }
}

fn stale_attempt(intent_key: &str) -> ActiveAttempt {
    ActiveAttempt {
        intent_key: intent_key.into(),
        turn_id: "turn-old".into(),
        turn_generation: 1,
        kind: AttemptKind::Send,
        key: AttemptKey {
            harness_key: "claude".into(),
            provider_key: "claude".into(),
            account_key: "acct".into(),
        },
        session_gen: 1,
        session_bind_token: "bind-old".into(),
        pin_generation: 1,
        phase: AttemptPhase::Accepted {
            provider_turn_id: None,
        },
    }
}

/// The runtime's terminal for `attempt`, delivered and started like a real dispatch.
async fn terminal(ledger: &TurnLedger, attempt: &ActiveAttempt) {
    ledger.expect(AGENT, &turn_of(attempt), 1);
    ledger.started(&attempt.intent_key).await;
    ledger.settled(AGENT, &turn_of(attempt), TurnOutcome::Completed);
    ledger.tick().await;
}

fn turn_of(attempt: &ActiveAttempt) -> TurnAttempt {
    TurnAttempt {
        intent_key: attempt.intent_key.clone(),
        turn_id: attempt.turn_id.clone(),
        turn_generation: attempt.turn_generation,
    }
}

/// Checks, before the worker sees the ack, that the seed's acceptance is already durable beside `Seeded`.
struct AcceptedWithSeeded<'a> {
    daemon: &'a Arc<AkortDaemon>,
    inner: &'a PoolRunner,
}

impl AgentRunner for AcceptedWithSeeded<'_> {
    fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
        Box::pin(async move {
            let ack = self.inner.dispatch(intent).await.expect("seed accepted");
            let active = self
                .daemon
                .read(|state| state.internal.agents[AGENT].active_attempt.clone());
            assert_eq!(active, ack.active, "the ack's attempt is the durable one");
            assert!(
                matches!(
                    active.as_ref().map(|a| (&a.kind, &a.phase)),
                    Some((AttemptKind::Seed, AttemptPhase::Accepted { provider_turn_id: Some(id) })) if id == "pt-seed"
                ),
                "{active:?}"
            );
            Ok(ack)
        })
    }
}

#[tokio::test]
async fn seed_acceptance_commits_with_seeded() {
    let rig = rig("restart-seed-accepted").await;
    rig.adapter
        .fake
        .script_turn_identity(Some("pt-seed".into()));
    rig.owner_restart(v1::ContextPolicy::Fresh).await;

    let report = rig
        .daemon
        .drain_agent_outbox(&AcceptedWithSeeded {
            daemon: &rig.daemon,
            inner: &rig.runner,
        })
        .await
        .expect("drain");

    assert_eq!(report.settled, 1);
    rig.seeded().await;
}

/// Delegates to `PoolRunner`, then moves the agent's turn before the worker settles the ack.
struct AcceptThenMoveTurn<'a> {
    daemon: &'a Arc<AkortDaemon>,
    inner: &'a PoolRunner,
}

impl AgentRunner for AcceptThenMoveTurn<'_> {
    fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
        Box::pin(async move {
            let ack = self.inner.dispatch(intent).await;
            bound::harness::write(self.daemon, |tx| {
                tx.internal().agents.get_mut(AGENT).unwrap().turn_generation += 5;
                Ok(())
            })
            .await
            .unwrap();
            ack
        })
    }
}

async fn send_records_accepted_attempt(label: &str, stale: bool) {
    let rig = rig(label).await;
    rig.adapter
        .fake
        .script_turn_identity(Some("pt-send".into()));
    let intent_key = rig.enqueue_send("cmd-send").await;

    let report = match stale {
        true => rig
            .daemon
            .drain_agent_outbox(&AcceptThenMoveTurn {
                daemon: &rig.daemon,
                inner: &rig.runner,
            })
            .await
            .expect("drain"),
        false => rig.drain().await,
    };

    assert_eq!(report.claimed, 1, "{report:?}");
    assert_eq!(
        rig.adapter.attempts().len(),
        1,
        "the Send reached the provider"
    );
    let active = rig
        .active()
        .expect("the accepted Send stays the open attempt");
    assert_eq!(active.intent_key, intent_key);
    assert_eq!(
        active.phase,
        AttemptPhase::Accepted {
            provider_turn_id: Some("pt-send".into())
        },
        "retire and cancel need the provider turn id"
    );
}

#[tokio::test]
async fn accepted_send_persists_its_provider_turn() {
    send_records_accepted_attempt("restart-send-accepted", false).await;
}

#[tokio::test]
async fn stale_accepted_send_still_persists_its_provider_turn() {
    send_records_accepted_attempt("restart-send-stale", true).await;
}

/// Delegates to `PoolRunner`; after the first Send's handoff, the Owner restarts the agent before the ack settles.
struct RestartBeforeAck<'a> {
    rig: &'a Rig,
    inner: PoolRunner,
    restarted: Mutex<bool>,
}

impl AgentRunner for RestartBeforeAck<'_> {
    fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
        Box::pin(async move {
            let send = intent.intent_key.starts_with("send");
            let ack = self.inner.dispatch(intent).await;
            if send && !std::mem::replace(&mut *self.restarted.lock(), true) {
                self.rig.owner_restart(v1::ContextPolicy::Fresh).await;
            }
            ack
        })
    }

    fn dispatched<'a>(&'a self, intent_key: &'a str) -> Io<'a, ()> {
        self.inner.dispatched(intent_key)
    }

    fn reconcile(&self, intent_key: &str) -> Io<'_, Result<ReconcileOutcome, DispatchError>> {
        self.inner.reconcile(intent_key)
    }
}

#[tokio::test]
async fn owner_restart_between_handoff_and_ack_keeps_the_send_accepted() {
    let rig = rig("restart-late-send-ack").await;
    rig.adapter
        .fake
        .script_turn_identity(Some("pt-send".into()));
    rig.adapter
        .fake
        .script_cancel_provider_turn(CancelOutcome::Cancelled);
    let ledger = Arc::new(TurnLedger::manual(rig.daemon.clone()));
    let registry = RuntimeTable::empty().with(rig.adapter.clone());
    let runner = RestartBeforeAck {
        rig: &rig,
        inner: PoolRunner::new(
            rig.daemon.clone(),
            &registry,
            rig.hibernator.clone(),
            ledger.clone(),
        ),
        restarted: Mutex::new(false),
    };
    let intent_key = rig.enqueue_send("cmd-late").await;

    rig.daemon
        .drain_agent_outbox(&runner)
        .await
        .expect("send drain");

    let send = rig.active().expect("the late-acked Send stays open");
    assert_eq!(send.intent_key, intent_key);
    assert_eq!(
        send.phase,
        AttemptPhase::Accepted {
            provider_turn_id: Some("pt-send".into())
        },
        "the restart closed the receipt, but the ack still lands on the reservation"
    );

    let restart = rig.daemon.drain_agent_outbox(&runner);
    let terminal = async {
        rig.adapter.cancelled.notified().await;
        ledger.settled(AGENT, &turn_of(&send), TurnOutcome::Cancelled);
        ledger.tick().await;
    };
    let (report, ()) = tokio::join!(restart, terminal);
    report.expect("restart drain");

    assert_eq!(
        rig.calls(|call| matches!(
            call,
            FakeCall::CancelProviderTurn { provider_turn_id, .. } if provider_turn_id == "pt-send"
        )),
        1,
        "retire cancelled the Send by its provider turn id"
    );
    assert_ne!(
        rig.active().map(|active| active.intent_key),
        Some(intent_key),
        "the tracked terminal cleared the Send's attempt"
    );
    let delivered = rig.adapter.fake.delivered_turns();
    assert_eq!(delivered.len(), 2, "the Send, then exactly one seed");
    assert!(delivered[1].attempt.intent_key.starts_with("restart"));
    let session = rig.session().await;
    assert_eq!((session.state, session.session_gen), (HandleState::Warm, 2));
}

#[tokio::test]
async fn superseded_terminal_clears_only_its_own_attempt() {
    let rig = rig("restart-superseded-terminal").await;
    let ledger = TurnLedger::manual(rig.daemon.clone());
    let newer = ActiveAttempt {
        intent_key: "send-new".into(),
        turn_id: "turn-now".into(),
        turn_generation: 2,
        ..stale_attempt("send-new")
    };
    rig.hold_attempt(newer.clone(), 2).await;
    terminal(&ledger, &stale_attempt("send-old-a")).await;
    assert_eq!(
        rig.active(),
        Some(newer),
        "a newer attempt is never cleared"
    );

    let old = stale_attempt("send-old-b");
    rig.hold_attempt(old.clone(), 2).await;
    terminal(&ledger, &old).await;
    assert_eq!(
        rig.active(),
        None,
        "the superseded attempt's terminal proof clears exactly it"
    );
}

/// `PoolRunner` that signals the first dispatch it could not run yet.
struct SignalBlocked {
    inner: PoolRunner,
    blocked: Arc<tokio::sync::Notify>,
}

impl AgentRunner for SignalBlocked {
    fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
        Box::pin(async move {
            let result = self.inner.dispatch(intent).await;
            if result.is_err() {
                self.blocked.notify_one();
            }
            result
        })
    }

    fn reconcile(&self, intent_key: &str) -> Io<'_, Result<ReconcileOutcome, DispatchError>> {
        self.inner.reconcile(intent_key)
    }
}

#[tokio::test]
async fn cleared_attempt_wakes_queued_send_before_backoff() {
    let rig = rig("restart-wake-send").await;
    let ledger = Arc::new(TurnLedger::manual(rig.daemon.clone()));
    let registry = RuntimeTable::empty().with(rig.adapter.clone());
    let blocked = Arc::new(tokio::sync::Notify::new());
    let runner = SignalBlocked {
        inner: PoolRunner::new(
            rig.daemon.clone(),
            &registry,
            rig.hibernator.clone(),
            ledger.clone(),
        ),
        blocked: blocked.clone(),
    };
    let old = stale_attempt("send-old");
    rig.hold_attempt(old.clone(), 2).await;
    let hour = std::time::Duration::from_secs(3600);
    let (stop, worker) = rig
        .daemon
        .spawn_stoppable_gated_outbox_worker(
            Arc::new(runner),
            Arc::new(OpenGate),
            OutboxRetry {
                initial: hour,
                max: hour,
            },
        )
        .expect("worker");
    rig.daemon.outbox_worker_parked().await;
    rig.enqueue_send("cmd-queued").await;
    blocked.notified().await;
    // Blocked in its hour-long backoff with no wake pending: only the terminal's settle notify can run the Send.
    rig.daemon.outbox_worker_parked().await;
    assert!(
        rig.adapter.attempts().is_empty(),
        "the open attempt gates the Send"
    );

    terminal(&ledger, &old).await;
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while rig.adapter.attempts().is_empty() {
            rig.daemon.outbox_worker_parked().await;
        }
    })
    .await
    .expect("the queued Send ran without waiting out the hour-long backoff");

    stop.send(true).unwrap();
    worker.await.unwrap();
}

/// Passes `RestartAgent` dispatches through `PoolRunner` but proves the first one not executed.
struct NotExecutedOnce<'a> {
    inner: &'a PoolRunner,
    refused: Mutex<bool>,
}

impl AgentRunner for NotExecutedOnce<'_> {
    fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
        Box::pin(async move {
            let first = !std::mem::replace(&mut *self.refused.lock(), true);
            match first {
                true => Err(DispatchError::NotExecuted("proven not executed".into())),
                false => self.inner.dispatch(intent).await,
            }
        })
    }
}

#[tokio::test]
async fn owner_request_id_ending_in_r1_still_gets_its_retry() {
    let rig = rig("restart-r1-provenance").await;
    rig.owner_restart(v1::ContextPolicy::Fresh).await;
    // A first enqueue whose key happens to end in `:r1`; only its envelope says whether it is a retry.
    bound::harness::write(&rig.daemon, |tx| {
        tx.sql
            .execute(
                "UPDATE outbox SET intent_key = intent_key || ':r1' WHERE kind = ?1",
                [OUTBOX_KIND_RESTART_AGENT],
            )
            .unwrap();
        Ok(())
    })
    .await
    .unwrap();
    let runner = NotExecutedOnce {
        inner: &rig.runner,
        refused: Mutex::new(false),
    };

    let first = rig.daemon.drain_agent_outbox(&runner).await.expect("drain");
    assert_eq!((first.retried, first.failed), (1, 0), "{first:?}");
    let second = rig.daemon.drain_agent_outbox(&runner).await.expect("drain");

    assert_eq!(second.settled, 1, "{second:?}");
    let rows = rig.restarts().await;
    assert_eq!(rows.len(), 2);
    assert!(rows[0].0.ends_with(":r1"));
    assert_eq!(rows[1].0, retry_key(&rows[0].0));
    assert_eq!((rows[0].2.retry, rows[1].2.retry), (0, 1));
    rig.seeded().await;
}

/// Hands the dispatch to `PoolRunner`; once it answers `Permanent`, never returns, as a daemon that crashes there.
struct CrashOnPermanent<'a> {
    inner: &'a PoolRunner,
    crashed: Arc<tokio::sync::Notify>,
}

impl AgentRunner for CrashOnPermanent<'_> {
    fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
        Box::pin(async move {
            let result = self.inner.dispatch(intent).await;
            if matches!(result, Err(DispatchError::Permanent(_))) {
                self.crashed.notify_one();
                std::future::pending::<()>().await;
            }
            result
        })
    }

    fn reconcile(&self, intent_key: &str) -> Io<'_, Result<ReconcileOutcome, DispatchError>> {
        self.inner.reconcile(intent_key)
    }
}

/// #6: the terminal decision is durable before the worker settles it, so a crash there never redispatches.
async fn terminal_seed_decision_survives_crash(label: &str, failures: Vec<PoolError>) {
    let rig = rig(label).await;
    let seeds = failures.len();
    rig.adapter.fail_next(failures);
    rig.owner_restart(v1::ContextPolicy::Compact).await;
    let crashed = Arc::new(tokio::sync::Notify::new());
    loop {
        let runner = CrashOnPermanent {
            inner: &rig.runner,
            crashed: crashed.clone(),
        };
        tokio::select! {
            drained = rig.daemon.drain_agent_outbox(&runner) => { drained.expect("drain"); }
            _ = crashed.notified() => break,
        }
    }
    assert_eq!(rig.adapter.attempts().len(), seeds);
    let Rig {
        dir,
        daemon,
        adapter,
        hibernator,
        runner,
    } = rig;
    drop((adapter, hibernator, runner));
    common::shutdown(daemon);

    let daemon = open(&dir);
    let (adapter, hibernator, runner) = runtime(&daemon);
    let reopened = Rig {
        dir,
        daemon,
        adapter,
        hibernator,
        runner,
    };
    reopened
        .hibernator
        .reconcile_on_boot()
        .await
        .expect("boot reconcile");
    for _ in 0..3 {
        reopened.drain().await;
    }

    assert!(
        reopened.adapter.attempts().is_empty(),
        "a failed restart is never seeded again"
    );
    let rows = reopened.restarts().await;
    assert_eq!(
        rows.len(),
        1,
        "no T10 retry of a terminal failure: {rows:?}"
    );
    assert_eq!(rows[0].1, "done");
    assert!(matches!(
        rows[0].2.progress.as_ref().map(|p| &p.phase),
        Some(RestartPhase::Failed(_))
    ));
    assert_eq!(reopened.agent(), (Some(v1::AgentState::Waiting), true));
}

#[tokio::test]
async fn crash_after_permanent_seed_rejection_never_redispatches() {
    terminal_seed_decision_survives_crash(
        "restart-crash-400",
        vec![PoolError::TurnRejected("HTTP 400 Bad Request".into())],
    )
    .await;
}

#[tokio::test]
async fn crash_after_third_failed_seed_never_redispatches() {
    terminal_seed_decision_survives_crash(
        "restart-crash-cap",
        (0..MAX_SEED_ATTEMPTS)
            .map(|_| PoolError::Launch("HTTP 429 Too Many Requests".into()))
            .collect(),
    )
    .await;
}

#[tokio::test]
async fn same_gen_handle_of_another_account_is_not_the_rotation_source() {
    let rig = rig("restart-source-account").await;
    rig.rotate().await;
    bound::harness::write(&rig.daemon, |tx| {
        tx.sql
            .execute(
                "UPDATE session_handles SET account_key = 'acct-new' WHERE agent_id = ?1",
                [AGENT],
            )
            .unwrap();
        let mut pin = tx.get::<v1::Pin>(AGENT).cloned().unwrap();
        pin.account_key = "acct-new".into();
        tx.put(pin);
        Ok(())
    })
    .await
    .unwrap();
    let terminates = rig.terminates();

    rig.drain().await;

    assert_eq!(
        rig.terminates(),
        terminates,
        "another account's session is never retired"
    );
    assert!(rig.adapter.attempts().is_empty());
}

/// Retires and reserves the relaunch (optionally committing `spawning`), then hangs: a crash before any launch record.
struct ReserveThenHang<'a> {
    daemon: &'a Arc<AkortDaemon>,
    hibernator: &'a Hibernator,
    reserved: Arc<tokio::sync::Notify>,
    authorize_spawn: bool,
}

impl AgentRunner for ReserveThenHang<'_> {
    fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
        Box::pin(async move {
            let claim = OutboxClaim {
                intent_key: intent.intent_key.clone(),
                claim_generation: intent.claim_generation,
            };
            let source = bound::harness::write(self.daemon, |tx| store::load(tx.sql, &key()))
                .await
                .unwrap()
                .expect("source");
            let origin = bound::harness::write(self.daemon, |tx| Ok(store::turn_fence(tx, AGENT)))
                .await
                .unwrap();
            let plan = RetirePlan {
                claim: claim.clone(),
                origin,
                source: source.fence(),
            };
            let retired = self.hibernator.retire(&key(), plan).await;
            assert!(
                matches!(retired, Ok(RetireOutcome::Retired(_))),
                "{retired:?}"
            );
            let authorize_spawn = self.authorize_spawn;
            bound::harness::write(self.daemon, move |tx| {
                let source = store::load(tx.sql, &key())?.expect("retired");
                let target = store::reserve_relaunch(tx, &key(), source.fence(), origin, &claim)?;
                assert_eq!(
                    (target.launch_marker, target.session_gen),
                    (store::LaunchMarker::PreSpawn, 2)
                );
                if authorize_spawn {
                    let spawn = store::mark_spawning(tx, &key(), target.fence(), origin, None)?;
                    assert!(matches!(spawn, store::Spawn::Authorized(_)));
                }
                Ok(())
            })
            .await
            .unwrap();
            self.reserved.notify_one();
            std::future::pending().await
        })
    }
}

/// Crashes after a rotation's relaunch reservation, optionally supersedes it with an Owner restart, reopens and runs boot reconcile.
async fn crash_after_relaunch_reservation(
    label: &str,
    authorize_spawn: bool,
    supersede: bool,
) -> Rig {
    let rig = rig(label).await;
    rig.rotate().await;
    let reserved = Arc::new(tokio::sync::Notify::new());
    let crash = ReserveThenHang {
        daemon: &rig.daemon,
        hibernator: &rig.hibernator,
        reserved: reserved.clone(),
        authorize_spawn,
    };
    tokio::select! {
        _ = rig.daemon.drain_agent_outbox(&crash) => panic!("the drain hangs at the crash point"),
        _ = reserved.notified() => {}
    }
    drop(crash);
    if supersede {
        rig.owner_restart(v1::ContextPolicy::Fresh).await;
    }
    let Rig {
        dir,
        daemon,
        adapter,
        hibernator,
        runner,
    } = rig;
    drop((adapter, hibernator, runner));
    common::shutdown(daemon);

    let daemon = open(&dir);
    let (adapter, hibernator, runner) = runtime(&daemon);
    let rig = Rig {
        dir,
        daemon,
        adapter,
        hibernator,
        runner,
    };
    rig.hibernator
        .reconcile_on_boot()
        .await
        .expect("boot reconcile");
    rig
}

#[tokio::test]
async fn boot_leaves_a_superseded_relaunch_reservation_to_restart_planning() {
    let rig = crash_after_relaunch_reservation("restart-boot-superseded", false, true).await;

    assert_eq!(rig.spawns(), 0, "boot never wakes a restart's reservation");
    let session = rig.session().await;
    assert_eq!(
        (
            session.state,
            session.session_gen,
            session.session_bind_token
        ),
        (HandleState::Hibernated, 1, None),
        "the unstarted reservation is the retired source again"
    );
}

#[tokio::test]
async fn boot_returns_an_unstarted_relaunch_reservation_to_its_restart() {
    let rig = crash_after_relaunch_reservation("restart-boot-prespawn", false, false).await;

    assert_eq!(rig.spawns(), 0, "boot never wakes a restart's reservation");
    assert_eq!(rig.session().await.session_gen, 1);
    for _ in 0..2 {
        rig.drain().await;
    }

    rig.seeded().await;
    assert_eq!(rig.spawns(), 1, "restart planning relaunched it once");
    let rows = rig.restarts().await;
    assert!(
        rows.iter().all(|(_, state, envelopes)| state == "done"
            && envelopes.rotation.as_ref().map(|r| r.target_session_gen) == Some(2)),
        "{rows:?}"
    );
}

#[tokio::test]
async fn boot_holds_a_relaunch_that_committed_spawning() {
    let rig = crash_after_relaunch_reservation("restart-boot-spawning", true, false).await;

    assert_eq!(rig.spawns(), 0);
    let session = rig.session().await;
    assert_eq!(
        (session.state, session.session_gen),
        (HandleState::RecoveryHold, 2)
    );
}

async fn switch_model_to_sonnet(rig: &Rig) {
    rig.daemon
        .host(|tx| {
            let from = tx.get::<v1::Pin>(AGENT).cloned().expect("pin");
            let mut route = from.route.clone().expect("route");
            route.model_key = "sonnet".into();
            let to = v1::Pin {
                r#ref: Some(tx.make_ref("pins", AGENT, 2)),
                route: Some(route),
                generation: 2,
                ..from.clone()
            };
            tx.put(to.clone());
            handoff::commit(tx, Some(&from), &to, v1::ContextPolicy::Compact)?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("route switch commit");
}

async fn record_delivered_through(rig: &Rig, ordinal: i64) {
    bound::harness::write(&rig.daemon, move |tx| {
        store::commit_turn_accepted(tx, &key(), 1, ordinal).map(drop)
    })
    .await
    .expect("record provider acceptance");
}

#[tokio::test]
async fn model_switch_restart_seeds_complete_history_not_a_delta() {
    let rig = rig("restart-model-switch-complete").await;
    record_delivered_through(&rig, 2).await;
    rig.say("now write the lexer").await;
    switch_model_to_sonnet(&rig).await;
    assert_eq!(rig.drain().await.settled, 1);
    let replay = rig.seeded().await.replay.expect("compact replay");
    assert_eq!(replay.packet_id, handoff::artifact_id(AGENT, 2));
    let summary = replay.summary.expect("compact seed");
    assert!(summary.contains("build the parser"), "{summary}");
    assert!(summary.contains("now write the lexer"), "{summary}");
    assert!(!summary.contains("delta"), "{summary}");
}

#[tokio::test]
async fn model_switch_with_nothing_new_seeds_the_route_packet_never_an_owner_one() {
    let rig = rig("restart-model-switch-no-new").await;
    record_delivered_through(&rig, 2).await;
    switch_model_to_sonnet(&rig).await;
    let rows = rig.restarts().await;
    assert!(
        matches!(
            rows[0].2.seed,
            Some(handoff::RestartSeed::RouteSwitch {
                pin_generation: 2,
                ..
            })
        ),
        "{:?}",
        rows[0].2.seed
    );
    assert_eq!(rig.drain().await.settled, 1);
    let replay = rig.seeded().await.replay.expect("route seed");
    assert_eq!(replay.packet_id, handoff::artifact_id(AGENT, 2));
    assert!(
        rig.chunk_text(&handoff::owner_artifact_id(AGENT, 2, &rows[0].0))
            .await
            .is_none(),
        "no owner seed is synthesized for a route restart"
    );
}

#[tokio::test]
async fn route_restart_with_missing_seed_chunk_holds_without_delivery() {
    let rig = rig("restart-route-chunk-missing").await;
    switch_model_to_sonnet(&rig).await;
    bound::harness::write(&rig.daemon, |tx| {
        tx.remove::<v1::Chunk>(&format!("{}/0", handoff::artifact_id(AGENT, 2)));
        Ok(())
    })
    .await
    .expect("drop the route chunk");
    let first = rig.drain().await;
    let second = rig.drain().await;
    assert!(rig.adapter.fake.delivered_turns().is_empty());
    assert_eq!(
        rig.session().await.state,
        HandleState::RecoveryHold,
        "{first:?}/{second:?}"
    );
    let rows = rig.restarts().await;
    assert_eq!(rows.len(), 1, "held, never retried: {rows:?}");
}

#[tokio::test]
async fn owner_compact_without_history_holds_the_session() {
    let rig = rig("restart-owner-compact-empty").await;
    bound::harness::write(&rig.daemon, |tx| {
        for ordinal in 0..2 {
            tx.remove::<v1::TranscriptItem>(&format!("transcript-rs-{ordinal}"));
        }
        Ok(())
    })
    .await
    .expect("empty thread history");
    rig.owner_restart(v1::ContextPolicy::Compact).await;
    let first = rig.drain().await;
    let second = rig.drain().await;
    assert!(rig.adapter.fake.delivered_turns().is_empty());
    assert_eq!(
        rig.session().await.state,
        HandleState::RecoveryHold,
        "{first:?}/{second:?}"
    );
    assert_eq!(rig.agent().0, Some(v1::AgentState::Running));
}

#[tokio::test]
async fn owner_compact_seed_identity_is_fixed_at_enqueue() {
    let rig = rig("restart-owner-seed-identity").await;
    rig.owner_restart(v1::ContextPolicy::Compact).await;
    let rows = rig.restarts().await;
    assert_eq!(
        rows[0].2.seed,
        Some(handoff::RestartSeed::Owner {
            pin_generation: 1,
            artifact_id: handoff::owner_artifact_id(AGENT, 1, &rows[0].0),
        })
    );
}

async fn insert_text_restart_row(
    daemon: &AkortDaemon,
    intent_key: &str,
    state: &str,
    claim_generation: i64,
) {
    let (key, state) = (intent_key.to_owned(), state.to_owned());
    bound::harness::write(daemon, move |tx| {
        tx.sql.execute(
            "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, claim_generation, created_cursor)
             VALUES (?1, ?2, 'agents', ?3, 'unreadable-restart', ?4, ?5, 0)",
            rusqlite::params![key, OUTBOX_KIND_RESTART_AGENT, AGENT, state, claim_generation],
        )?;
        Ok(())
    })
    .await
    .expect("insert TEXT restart row");
}

async fn restart_row_state(daemon: &AkortDaemon, intent_key: &str) -> String {
    let key = intent_key.to_owned();
    bound::harness::write(daemon, move |tx| {
        Ok(tx.sql.query_row(
            "SELECT state FROM outbox WHERE intent_key = ?1",
            [&key],
            |row| row.get(0),
        )?)
    })
    .await
    .expect("read restart state")
}

async fn restart_open_for_agent(daemon: &AkortDaemon) -> bool {
    daemon
        .host(|tx| handoff::restart_open(tx, AGENT))
        .await
        .expect("host")
        .expect("restart_open")
}

#[tokio::test]
async fn owner_resume_closes_unstarted_text_restart_and_unfences_route_switch() {
    let rig = rig("restart-h4-unstarted-text").await;
    let intent = "restart:h4:unstarted";
    insert_text_restart_row(&rig.daemon, intent, "pending", 0).await;
    let _ = rig.drain().await;
    assert!(
        rig.daemon.uncertain_outbox_intents().contains_key(intent),
        "drain holds the unreadable pending restart"
    );
    assert!(
        restart_open_for_agent(&rig.daemon).await,
        "unstarted TEXT restart fences route changes before Owner resume"
    );

    let agent_actor =
        akort_daemon_kernel::identity::Actor::agent("t-h4", AGENT, "implementer", MISSION, 0, 1);
    let denied = rig
        .daemon
        .submit(
            &agent_actor,
            v1::ResumeAgentRequest {
                meta: meta(entity(AGENT), 0),
                ..Default::default()
            },
        )
        .await;
    assert!(
        denied.is_err()
            || denied
                .as_ref()
                .is_ok_and(|r| r.phase == Some(v1::ReceiptPhase::Rejected as i32)),
        "delegated agent cannot close an unreadable restart: {denied:?}"
    );
    assert_eq!(restart_row_state(&rig.daemon, intent).await, "pending");

    let resumed = rig
        .daemon
        .submit(
            &owner(),
            v1::ResumeAgentRequest {
                meta: meta(entity(AGENT), 0),
                ..Default::default()
            },
        )
        .await
        .expect("owner resume submit");
    assert_accepted(&resumed);
    assert_eq!(
        restart_row_state(&rig.daemon, intent).await,
        "done",
        "Owner Resume closes provably unstarted TEXT restart by key"
    );
    assert!(
        !rig.daemon.uncertain_outbox_intents().contains_key(intent),
        "uncertain hold cleared when row closes"
    );
    assert!(
        !restart_open_for_agent(&rig.daemon).await,
        "route changes are unfenced once the unstarted TEXT restart closes"
    );
}

#[tokio::test]
async fn owner_resume_never_closes_claimed_or_started_text_restart_without_exit_proof() {
    for (name, state, claim_gen) in [
        ("restart-h4-claimed-text", "claimed", 1),
        ("restart-h4-requeued-text", "pending", 1),
    ] {
        let rig = rig(name).await;
        let intent = format!("restart:{name}");
        insert_text_restart_row(&rig.daemon, &intent, state, claim_gen).await;
        let _ = rig.drain().await;
        assert!(
            rig.daemon.uncertain_outbox_intents().contains_key(&intent),
            "drain holds {name}"
        );
        // Stop the agent so ResumeAgent itself is admitted, proving the guard is on the restart row itself.
        let stopped = rig
            .daemon
            .submit(
                &owner(),
                v1::StopAgentRequest {
                    meta: meta(entity(AGENT), 0),
                    ..Default::default()
                },
            )
            .await
            .expect("stop");
        assert_accepted(&stopped);

        let resumed = rig
            .daemon
            .submit(
                &owner(),
                v1::ResumeAgentRequest {
                    meta: meta(entity(AGENT), 0),
                    ..Default::default()
                },
            )
            .await
            .expect("owner resume");
        assert_accepted(&resumed);
        assert_eq!(
            restart_row_state(&rig.daemon, &intent).await,
            state,
            "{name} (state={state}, claim_gen={claim_gen}) must stay open until exit proof"
        );
        assert!(
            restart_open_for_agent(&rig.daemon).await,
            "{name} keeps route fence until exit proof"
        );
    }
}
