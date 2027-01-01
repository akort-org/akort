//! H3b rotation arming (T1–T9): the settle tick arms from the settled attempt's own usage and applies in the same tx.

use std::sync::Arc;
use std::time::Duration;

use crate::common;
use akort_daemon_harness::settle::{Settled, SettlementBridge, TurnLedger};
use akort_daemon_kernel::state::{
    ActiveAttempt, AgentMeta, AttemptKey, AttemptKind, AttemptPhase, RotationIntent, RotationState,
    SystemWake,
};
use akort_daemon_kernel::usage::{SampleSession, UsageSample};
use akort_daemon_mission::mission::rotation::{
    ApplyOutcome, arm_on_settle_in_tx, observe_in_tx, seed_record_id, try_apply_in_tx,
};
use akort_daemon_plan_engine::plan_engine::verify::VerifyConfig;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::{at, ids};
use akort_proto::v1;
use akort_providers::pool::{TurnAttempt, TurnObserver, TurnOutcome};
use common::{TestDir, assert_accepted, clock, entity, meta, mission, open_seeded, owner};
use rusqlite::params;

const LEAD: &str = "agent-h3-lead";
const THREAD: &str = "thread-h3-lead";
const MISSION: &str = "mission-h3";
const ACCOUNT: &str = "acct";
const PIN: u64 = 3;
const LIVE: u64 = 2;
const OVER_CAP: u64 = 200_000;
const ADVISORY: &str = "Advisory: context pressure: 200k tokens used of this route's 190k working limit. Record your locked decisions and open criteria with scope_manage now, so the work can continue from that ledger.";

struct Rig {
    dir: TestDir,
    daemon: Arc<AkortDaemon>,
    ledger: Arc<TurnLedger>,
    bridge: SettlementBridge,
}

fn session(account: &str, session_gen: u64) -> SampleSession {
    SampleSession {
        harness_key: "claude".into(),
        provider_key: "anthropic".into(),
        account_key: account.into(),
        session_gen,
    }
}

fn usage(tokens: u64, session: Option<SampleSession>) -> UsageSample {
    UsageSample {
        context_tokens: tokens,
        cumulative_input_tokens: 0,
        elapsed: Duration::ZERO,
        session,
        call: None,
    }
}

fn open(dir: &TestDir) -> Arc<AkortDaemon> {
    AkortDaemon::open(DaemonConfig::new(dir.path()).with_clock(clock())).expect("open daemon")
}

fn with_daemon(dir: TestDir, daemon: Arc<AkortDaemon>) -> Rig {
    let ledger = Arc::new(TurnLedger::manual(daemon.clone()));
    Rig {
        dir,
        bridge: SettlementBridge::new(ledger.clone()),
        daemon,
        ledger,
    }
}

/// A Waiting lead on a claude/opus pin (190k cap) with a warm live session at `LIVE`.
async fn rig(name: &str) -> Rig {
    let dir = TestDir::new(name);
    let daemon = open(&dir);
    daemon
        .host(|tx| {
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", MISSION, 1)),
                pause_phase: Some(v1::PausePhase::Live as i32),
                ..Default::default()
            });
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", LEAD, 1)),
                thread_id: THREAD.into(),
                role_key: "lead".into(),
                state: Some(v1::AgentState::Waiting as i32),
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
            tx.put(v1::Pin {
                r#ref: Some(tx.make_ref("pins", LEAD, 1)),
                agent_id: LEAD.into(),
                route: Some(v1::RouteTarget {
                    harness_key: "claude".into(),
                    model_key: "opus".into(),
                    ..Default::default()
                }),
                account_key: ACCOUNT.into(),
                generation: PIN,
                ..Default::default()
            });
            tx.sql
                .execute(
                    "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state, session_gen)
                     VALUES (?1, 'claude', 'anthropic', ?2, 'warm', ?3)",
                    params![LEAD, ACCOUNT, LIVE as i64],
                )
                .unwrap();
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    with_daemon(dir, daemon)
}

impl Rig {
    /// Starts the next turn and reserves its attempt on `session_gen` as the runner does: Running, the active
    /// attempt at the current pin, and the ledger expectation.
    async fn deliver(&self, intent: &str, session_gen: u64) -> TurnAttempt {
        let intent_key = intent.to_owned();
        let attempt = self
            .daemon
            .host(move |tx| {
                let pin_generation = tx.get::<v1::Pin>(LEAD).unwrap().generation;
                let meta = tx.internal().agents.get_mut(LEAD).unwrap();
                meta.turn_generation += 1;
                meta.turn_id = format!("turn-h3-{}", meta.turn_generation);
                meta.turn_settled = false;
                let attempt = TurnAttempt {
                    intent_key: intent_key.clone(),
                    turn_id: meta.turn_id.clone(),
                    turn_generation: meta.turn_generation,
                };
                meta.active_attempt = Some(ActiveAttempt {
                    intent_key,
                    turn_id: attempt.turn_id.clone(),
                    turn_generation: attempt.turn_generation,
                    kind: AttemptKind::Send,
                    key: AttemptKey {
                        harness_key: "claude".into(),
                        provider_key: "anthropic".into(),
                        account_key: ACCOUNT.into(),
                    },
                    session_gen: session_gen as i64,
                    session_bind_token: "bind".into(),
                    pin_generation,
                    phase: AttemptPhase::Accepted {
                        provider_turn_id: None,
                    },
                });
                let mut agent = tx.get::<v1::Agent>(LEAD).cloned().unwrap();
                agent.state = Some(v1::AgentState::Running as i32);
                tx.put(agent);
                Ok(attempt)
            })
            .await
            .unwrap()
            .unwrap();
        self.ledger.expect(LEAD, &attempt, self.pin());
        self.ledger.started(intent).await;
        attempt
    }

    /// Reports `sample` for the attempt and its terminal event, then runs the one tick that settles it.
    async fn settle(&self, attempt: &TurnAttempt, sample: Option<UsageSample>) -> Settled {
        if let Some(sample) = sample {
            self.bridge.on_attempt_usage(LEAD, attempt, sample).await;
        }
        self.bridge
            .on_turn_settled(LEAD, attempt, TurnOutcome::Completed)
            .await;
        let ticket = self.ledger.ticket(&attempt.intent_key).expect("in ledger");
        self.ledger.tick().await;
        ticket.wait().await.expect("settled in this tick")
    }

    async fn turn(&self, intent: &str, tokens: u64) -> Settled {
        let attempt = self.deliver(intent, LIVE).await;
        self.settle(&attempt, Some(usage(tokens, Some(session(ACCOUNT, LIVE)))))
            .await
    }

    async fn edit(
        &self,
        edit: impl FnOnce(&mut akort_daemon_kernel::storage::Tx) + Send + 'static,
    ) {
        self.daemon
            .host(move |tx| {
                edit(tx);
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
    }

    async fn pause_mission(&self, phase: v1::PausePhase) {
        self.edit(move |tx| {
            let mut mission = tx.get::<v1::Mission>(MISSION).cloned().unwrap();
            mission.pause_phase = Some(phase as i32);
            tx.put(mission);
        })
        .await;
    }

    async fn set_live(&self, session_gen: u64) {
        self.edit(move |tx| {
            tx.sql
                .execute(
                    "UPDATE session_handles SET session_gen = ?2 WHERE agent_id = ?1",
                    params![LEAD, session_gen as i64],
                )
                .unwrap();
        })
        .await;
    }

    fn pin(&self) -> u64 {
        self.daemon
            .read(|s| s.get::<v1::Pin>(LEAD).unwrap().generation)
    }

    fn meta(&self) -> AgentMeta {
        self.daemon.read(|s| s.internal.agents[LEAD].clone())
    }

    fn intent(&self) -> Option<RotationIntent> {
        self.meta().rotation
    }

    fn state(&self) -> Option<v1::AgentState> {
        self.daemon.read(|s| {
            s.get::<v1::Agent>(LEAD)
                .and_then(|a| a.state)
                .and_then(|raw| v1::AgentState::try_from(raw).ok())
        })
    }

    fn advisories(&self) -> Vec<String> {
        let rows = self.daemon.transcript_rows(THREAD).expect("rows");
        rows.into_iter()
            .filter_map(|i| match i.body {
                Some(v1::transcript_item::Body::Marker(m)) if m.label.starts_with("Advisory:") => {
                    Some(m.label)
                }
                _ => None,
            })
            .collect()
    }

    fn seed_revision(&self, rotation_gen: u64) -> Option<u64> {
        let id = seed_record_id(LEAD, rotation_gen);
        self.daemon.read(|s| {
            s.get::<v1::Artifact>(&id)
                .and_then(|a| a.r#ref.as_ref())
                .map(|r| r.revision)
        })
    }

    /// The `rotation` envelope of every RestartAgent row for the lead.
    async fn restarts(&self) -> Vec<serde_json::Value> {
        self.daemon
            .host(|tx| {
                let mut stmt = tx
                    .sql
                    .prepare(
                        "SELECT payload FROM outbox WHERE kind = 'restart_agent' AND target_id = ?1",
                    )
                    .unwrap();
                let rows = stmt
                    .query_map(params![LEAD], |row| row.get::<_, Vec<u8>>(0))
                    .unwrap()
                    .map(|payload| {
                        let value: serde_json::Value =
                            serde_json::from_slice(&payload.unwrap()).unwrap();
                        value["rotation"].clone()
                    })
                    .collect::<Vec<_>>();
                Ok(rows)
            })
            .await
            .unwrap()
            .unwrap()
    }

    async fn maintain(&self) {
        akort_daemon_supervisor::maintenance::run_maintenance(
            &self.daemon,
            &VerifyConfig::default(),
            at(11, 0),
        )
        .await
        .expect("maintenance tick");
    }
}

#[tokio::test]
async fn t1_over_cap_settle_arms_fenced_intent() {
    let rig = rig("h3-t1").await;
    let attempt = rig.deliver("send:t1", LIVE).await;
    let settled = rig
        .settle(
            &attempt,
            Some(usage(OVER_CAP, Some(session(ACCOUNT, LIVE)))),
        )
        .await;
    assert_eq!(settled, Settled::Settled);
    let intent = rig.intent().expect("armed in the settle tick");
    assert_eq!(
        (
            intent.rotation_gen,
            intent.target_session_gen,
            intent.turn_generation,
            intent.pin_generation,
            intent.observed_tokens,
        ),
        (1, LIVE + 1, attempt.turn_generation, PIN, OVER_CAP),
        "fenced on the settled attempt and its own sample"
    );
    assert_eq!(intent.seed_ref, Some(seed_record_id(LEAD, 1)));
    assert_eq!(rig.seed_revision(1), Some(1), "seed record present");
    assert_eq!(rig.advisories(), [ADVISORY]);
    assert!(rig.meta().active_attempt.is_none());
    rig.daemon.shutdown();
}

#[tokio::test]
async fn t2_refresh_in_place_one_advisory() {
    let rig = rig("h3-t2").await;
    rig.pause_mission(v1::PausePhase::Paused).await;
    assert_eq!(rig.turn("send:a", OVER_CAP).await, Settled::Settled);
    let first = rig.intent().expect("armed, apply deferred");
    assert_eq!(first.state, RotationState::Pending);

    let b = rig.deliver("send:b", LIVE).await;
    rig.settle(&b, Some(usage(210_000, Some(session(ACCOUNT, LIVE)))))
        .await;
    let refreshed = rig.intent().unwrap();
    assert_eq!(
        (refreshed.rotation_gen, &refreshed.seed_ref),
        (first.rotation_gen, &first.seed_ref),
        "same generation and seed id"
    );
    assert_eq!(
        (refreshed.turn_generation, refreshed.observed_tokens),
        (b.turn_generation, 210_000),
        "re-fenced on the newer settled turn"
    );
    assert_eq!(rig.seed_revision(1), Some(2), "seed re-rendered in place");
    assert_eq!(rig.advisories().len(), 1, "advisories are one-shot per gen");

    let replay = rig.meta();
    let attempt = ActiveAttempt {
        intent_key: b.intent_key.clone(),
        turn_id: b.turn_id.clone(),
        turn_generation: b.turn_generation,
        kind: AttemptKind::Send,
        key: AttemptKey {
            harness_key: "claude".into(),
            provider_key: "anthropic".into(),
            account_key: ACCOUNT.into(),
        },
        session_gen: LIVE as i64,
        session_bind_token: "bind".into(),
        pin_generation: PIN,
        phase: AttemptPhase::Accepted {
            provider_turn_id: None,
        },
    };
    // Unpaused, so only the replay rule keeps the identical settle from applying.
    rig.pause_mission(v1::PausePhase::Live).await;
    let again = rig
        .daemon
        .host(move |tx| {
            let sample = usage(210_000, Some(session(ACCOUNT, LIVE)));
            arm_on_settle_in_tx(tx, LEAD, &attempt, Some(&sample))
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again, None, "replaying the same turn arms nothing");
    assert_eq!(rig.meta().rotation, replay.rotation, "intent untouched");
    assert_eq!(rig.seed_revision(1), Some(2), "seed untouched");
    assert!(rig.restarts().await.is_empty(), "replay applies nothing");
    assert_eq!(rig.advisories().len(), 1);
    rig.pause_mission(v1::PausePhase::Paused).await;

    rig.set_live(LIVE + 1).await;
    let c = rig.deliver("send:c", LIVE + 1).await;
    rig.settle(&c, Some(usage(OVER_CAP, Some(session(ACCOUNT, LIVE + 1)))))
        .await;
    let next = rig.intent().unwrap();
    assert_eq!(
        (next.rotation_gen, next.target_session_gen),
        (2, LIVE + 2),
        "a different live session supersedes with gen + 1"
    );
    assert_eq!(rig.advisories().len(), 2);
    rig.daemon.shutdown();
}

#[tokio::test]
async fn t3_settle_a_start_b_arms_nothing() {
    let rig = rig("h3-t3").await;
    let a = rig.deliver("send:a", LIVE).await;
    rig.bridge
        .on_attempt_usage(LEAD, &a, usage(OVER_CAP, Some(session(ACCOUNT, LIVE))))
        .await;
    rig.bridge
        .on_turn_settled(LEAD, &a, TurnOutcome::Completed)
        .await;
    let a_ticket = rig.ledger.ticket(&a.intent_key).unwrap();
    // B starts before the tick that would settle A.
    let b = rig.deliver("send:b", LIVE).await;
    rig.ledger.tick().await;
    assert_eq!(a_ticket.wait().await, Some(Settled::Dropped));
    assert_eq!(rig.intent(), None, "A's sample never arms under B's turn");

    let settled = rig
        .settle(&b, Some(usage(120_000, Some(session(ACCOUNT, LIVE)))))
        .await;
    assert_eq!(settled, Settled::Settled);
    assert_eq!(rig.intent(), None, "B's under-cap settle arms nothing");
    assert!(rig.advisories().is_empty());
    rig.daemon.shutdown();
}

#[tokio::test]
async fn t4_ledger_never_carries_a_into_b() {
    let rig = rig("h3-t4").await;
    let a = rig.deliver("send:a", LIVE).await;
    rig.bridge
        .on_attempt_usage(LEAD, &a, usage(OVER_CAP, Some(session(ACCOUNT, LIVE))))
        .await;
    let b = rig.deliver("send:b", LIVE).await;
    let forged = TurnAttempt {
        intent_key: b.intent_key.clone(),
        turn_generation: a.turn_generation,
        ..b.clone()
    };
    rig.bridge
        .on_attempt_usage(LEAD, &forged, usage(OVER_CAP, Some(session(ACCOUNT, LIVE))))
        .await;
    assert_eq!(rig.settle(&a, None).await, Settled::Dropped, "A is stale");
    assert_eq!(rig.settle(&b, None).await, Settled::Settled);
    assert_eq!(rig.intent(), None, "B reported no usage of its own");
    assert_eq!(rig.meta().last_context_tokens, 0);
    rig.daemon.shutdown();
}

#[tokio::test]
async fn t5_mid_turn_drain_never_arms() {
    let rig = rig("h3-t5").await;
    let attempt = rig.deliver("send:t5", LIVE).await;
    let outcome = rig
        .daemon
        .host(|tx| observe_in_tx(tx, LEAD, 230_000, Some(&session(ACCOUNT, LIVE))))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((outcome.advised_gen, outcome.recorded), (Some(1), None));
    assert_eq!(rig.meta().last_context_tokens, 230_000);
    assert_eq!(rig.intent(), None, "the drain only advises");
    assert_eq!(rig.settle(&attempt, None).await, Settled::Settled);
    assert_eq!(
        rig.intent(),
        None,
        "the drained sample is never credited at settlement"
    );
    rig.daemon.shutdown();
}

#[tokio::test]
async fn t6_pin_change_arms_nothing() {
    let rig = rig("h3-t6").await;
    let attempt = rig.deliver("send:t6", LIVE).await;
    let reserved = rig.meta().active_attempt.unwrap();
    rig.edit(|tx| {
        let mut pin = tx.get::<v1::Pin>(LEAD).cloned().unwrap();
        pin.generation += 1;
        tx.put(pin);
    })
    .await;
    let settled = rig
        .settle(
            &attempt,
            Some(usage(OVER_CAP, Some(session(ACCOUNT, LIVE)))),
        )
        .await;
    assert_eq!(settled, Settled::Dropped, "the pin moved before settlement");
    assert_eq!(rig.intent(), None);
    assert_eq!(
        rig.meta().active_attempt,
        None,
        "its terminal proof clears the superseded attempt"
    );

    // A NEXT_TURN route commit inside the settle tx moves the pin between settle_turn and the arm.
    let armed = rig
        .daemon
        .host(move |tx| {
            let meta = tx.internal().agents.get_mut(LEAD).unwrap();
            meta.turn_settled = true;
            let mut pin = tx.get::<v1::Pin>(LEAD).cloned().unwrap();
            pin.generation += 1;
            tx.put(pin);
            let sample = usage(OVER_CAP, Some(session(ACCOUNT, LIVE)));
            arm_on_settle_in_tx(tx, LEAD, &reserved, Some(&sample))
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(armed, None);
    assert_eq!(rig.intent(), None, "the new pin is never authorized");
    rig.daemon.shutdown();
}

#[tokio::test]
async fn t7_stale_session_never_arms() {
    let rig = rig("h3-t7").await;
    let attempt = rig.deliver("send:t7", LIVE).await;
    rig.set_live(LIVE + 1).await;
    rig.settle(
        &attempt,
        Some(usage(OVER_CAP, Some(session(ACCOUNT, LIVE)))),
    )
    .await;
    assert_eq!(
        rig.intent(),
        None,
        "the attempt's session is no longer live"
    );
    assert!(rig.advisories().is_empty());

    let other = rig.deliver("send:other", LIVE).await;
    rig.settle(
        &other,
        Some(usage(OVER_CAP, Some(session(ACCOUNT, LIVE + 1)))),
    )
    .await;
    assert_eq!(
        rig.intent(),
        None,
        "a live-session sample that is not the attempt's own session"
    );
    rig.daemon.shutdown();
}

#[tokio::test]
async fn t8_apply_moves_to_next_gen_once() {
    let rig = rig("h3-t8").await;
    let attempt = rig.deliver("send:t8", LIVE).await;
    rig.settle(
        &attempt,
        Some(usage(OVER_CAP, Some(session(ACCOUNT, LIVE)))),
    )
    .await;
    let intent = rig.intent().unwrap();
    assert_eq!(
        intent.state,
        RotationState::Applied,
        "applied in the settle tick"
    );
    let restarts = rig.restarts().await;
    assert_eq!(restarts.len(), 1);
    assert_eq!(
        restarts[0],
        serde_json::json!({
            "rotation_gen": 1,
            "target_session_gen": LIVE + 1,
            "seed_ref": seed_record_id(LEAD, 1),
            "retry": 0,
        })
    );
    let meta = rig.meta();
    assert_eq!(meta.turn_generation, attempt.turn_generation + 1);
    assert!(!meta.turn_settled);
    assert_eq!(
        rig.state(),
        Some(v1::AgentState::Running),
        "the restart turn"
    );

    let again = rig
        .daemon
        .host(|tx| try_apply_in_tx(tx, LEAD, 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again, ApplyOutcome::AlreadyClosed);
    rig.maintain().await;
    assert_eq!(rig.restarts().await.len(), 1, "exactly once");
    rig.daemon.shutdown();
}

#[tokio::test]
async fn t8b_blocked_apply_keeps_settle_and_pending() {
    let rig = rig("h3-t8b").await;
    rig.pause_mission(v1::PausePhase::Paused).await;
    assert_eq!(rig.turn("send:t8b", OVER_CAP).await, Settled::Settled);
    let meta = rig.meta();
    assert!(meta.turn_settled, "the settle committed");
    assert!(meta.active_attempt.is_none());
    assert_eq!(rig.state(), Some(v1::AgentState::Waiting));
    assert_eq!(meta.rotation.unwrap().state, RotationState::Pending);
    assert!(rig.restarts().await.is_empty());

    rig.pause_mission(v1::PausePhase::Live).await;
    rig.edit(|tx| {
        tx.sql
            .execute(
                "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                 VALUES ('send:queued', 'send_agent', 'agents', ?1, CAST(json_object('origin', json_object('turn_gen', 1, 'pin_gen', 1)) AS BLOB), 'pending', 0)",
                params![LEAD],
            )
            .unwrap();
    })
    .await;
    let deferred = rig
        .daemon
        .host(|tx| try_apply_in_tx(tx, LEAD, 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        deferred,
        ApplyOutcome::Deferred,
        "a queued Send is never cancelled"
    );
    assert_eq!(rig.intent().unwrap().state, RotationState::Pending);
    assert!(rig.restarts().await.is_empty());
    rig.daemon.shutdown();
}

#[tokio::test]
async fn t9_pending_intent_recovered_once_after_reopen() {
    let rig = rig("h3-t9").await;
    rig.pause_mission(v1::PausePhase::Paused).await;
    rig.turn("send:t9", OVER_CAP).await;
    assert_eq!(rig.intent().unwrap().state, RotationState::Pending);
    rig.pause_mission(v1::PausePhase::Live).await;
    let Rig { dir, daemon, .. } = rig;
    daemon.shutdown();
    drop(daemon);

    let daemon = open(&dir);
    let rig = with_daemon(dir, daemon);
    rig.maintain().await;
    assert_eq!(rig.intent().unwrap().state, RotationState::Applied);
    assert_eq!(rig.restarts().await.len(), 1);
    rig.maintain().await;
    assert_eq!(rig.restarts().await.len(), 1, "recovered once");
    rig.daemon.shutdown();
}

/// F83: the settle's own hook stages a wake Send in this savepoint; the apply must see it and defer.
#[tokio::test]
async fn t8c_wake_staged_by_the_same_settle_defers_apply() {
    let rig = rig("h3-t8c").await;
    let attempt = rig.deliver("send:t8c", LIVE).await;
    rig.edit(|tx| {
        tx.internal()
            .agents
            .get_mut(LEAD)
            .unwrap()
            .system_inbox
            .push(SystemWake {
                key: "child-done".into(),
                text: "child finished".into(),
                transcript_id: "transcript-wake".into(),
                claimed_by: None,
            });
    })
    .await;
    let settled = rig
        .settle(
            &attempt,
            Some(usage(OVER_CAP, Some(session(ACCOUNT, LIVE)))),
        )
        .await;
    assert_eq!(settled, Settled::Settled);
    let meta = rig.meta();
    assert_eq!(
        meta.rotation.unwrap().state,
        RotationState::Pending,
        "Deferred"
    );
    assert_eq!(
        meta.turn_generation, attempt.turn_generation,
        "no restart turn"
    );
    let wake = meta.wake_send.expect("the settle staged a wake");
    let state = rig
        .daemon
        .host(move |tx| {
            Ok(tx
                .sql
                .query_row(
                    "SELECT state FROM outbox WHERE intent_key = ?1",
                    [&wake],
                    |row| row.get::<_, String>(0),
                )
                .unwrap())
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state, "pending", "the wake is intact and still fenced");
    assert!(rig.restarts().await.is_empty());
    rig.daemon.shutdown();
}

/// F84: a live session in `recovery_hold` keeps the intent Pending; maintenance defers too.
#[tokio::test]
async fn t8d_recovery_hold_session_defers_apply() {
    let rig = rig("h3-t8d").await;
    let attempt = rig.deliver("send:t8d", LIVE).await;
    rig.edit(|tx| {
        tx.sql
            .execute(
                "UPDATE session_handles SET state = 'recovery_hold' WHERE agent_id = ?1",
                params![LEAD],
            )
            .unwrap();
    })
    .await;
    rig.settle(
        &attempt,
        Some(usage(OVER_CAP, Some(session(ACCOUNT, LIVE)))),
    )
    .await;
    assert_eq!(rig.intent().unwrap().state, RotationState::Pending);
    rig.maintain().await;
    assert_eq!(rig.intent().unwrap().state, RotationState::Pending);
    assert!(rig.restarts().await.is_empty());
    assert_eq!(rig.meta().turn_generation, attempt.turn_generation);
    rig.daemon.shutdown();
}

/// F84: a REVOKING lease (the shared `resume_fence`) keeps the intent Pending; maintenance defers too.
#[tokio::test]
async fn t8e_revoking_lease_defers_apply() {
    let rig = rig("h3-t8e").await;
    let attempt = rig.deliver("send:t8e", LIVE).await;
    rig.edit(|tx| {
        tx.put(v1::Lease {
            r#ref: Some(tx.make_ref("leases", "lease-h3", 1)),
            holder_id: LEAD.into(),
            state: Some(v1::LeaseState::Revoking as i32),
            ..Default::default()
        });
    })
    .await;
    rig.settle(
        &attempt,
        Some(usage(OVER_CAP, Some(session(ACCOUNT, LIVE)))),
    )
    .await;
    assert_eq!(rig.intent().unwrap().state, RotationState::Pending);
    rig.maintain().await;
    assert_eq!(rig.intent().unwrap().state, RotationState::Pending);
    assert!(rig.restarts().await.is_empty());
    rig.daemon.shutdown();
}

/// F88: a failing restart enqueue rolls the whole tick back; the replayed tick applies exactly once.
#[tokio::test]
async fn t8f_failed_restart_enqueue_rolls_back_the_tick_then_applies_once() {
    let rig = rig("h3-t8f").await;
    let attempt = rig.deliver("send:t8f", LIVE).await;
    rig.edit(|tx| {
        tx.sql
            .execute_batch(
                "CREATE TRIGGER h3_fail_restart BEFORE INSERT ON outbox WHEN NEW.kind = 'restart_agent'
                 BEGIN SELECT RAISE(ABORT, 'injected restart enqueue failure'); END;",
            )
            .unwrap();
    })
    .await;
    rig.bridge
        .on_attempt_usage(
            LEAD,
            &attempt,
            usage(OVER_CAP, Some(session(ACCOUNT, LIVE))),
        )
        .await;
    rig.bridge
        .on_turn_settled(LEAD, &attempt, TurnOutcome::Completed)
        .await;
    let ticket = rig.ledger.ticket(&attempt.intent_key).unwrap();
    rig.ledger.tick().await;
    let meta = rig.meta();
    assert!(!meta.turn_settled, "settlement rolled back");
    assert!(meta.active_attempt.is_some());
    assert_eq!(meta.rotation, None, "intent rolled back");
    assert!(rig.advisories().is_empty(), "advisory rolled back");
    assert_eq!(rig.seed_revision(1), None, "seed rolled back");
    assert!(rig.restarts().await.is_empty());

    rig.edit(|tx| {
        tx.sql
            .execute_batch("DROP TRIGGER h3_fail_restart")
            .unwrap();
    })
    .await;
    rig.ledger.tick().await;
    assert_eq!(ticket.wait().await, Some(Settled::Settled));
    assert_eq!(rig.intent().unwrap().state, RotationState::Applied);
    assert_eq!(rig.restarts().await.len(), 1, "applied exactly once");
    assert_eq!(rig.advisories().len(), 1);
    assert_eq!(rig.seed_revision(1), Some(1));
    rig.daemon.shutdown();
}

/// F87: a real NEXT_TURN route commit inside the settle moves the pin on the same session key; nothing arms.
#[tokio::test]
async fn t6b_next_turn_route_commit_in_settle_arms_nothing() {
    let dir = TestDir::new("h3-t6b");
    let daemon = open_seeded(&dir, clock());
    common::install_probe_policy(&daemon).await;
    let receipt = daemon
        .submit(
            &owner(),
            v1::SpawnRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                parent_id: ids::AGENT_COORDINATOR.into(),
                role_key: ids::ROLE_PROBE.into(),
                stages_ref: Some(v1::Ref {
                    kind: "stages".into(),
                    id: "guided".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect("spawn");
    assert_accepted(&receipt);
    let agent = receipt.result.expect("agent").id;
    common::open_turn(&daemon, &agent).await;
    let pin = daemon.read(|s| s.get::<v1::Pin>(&agent).cloned().unwrap());
    let route = pin.route.clone().unwrap();
    let account = pin.account_key.clone();
    // An identical target is a Completed no-op; an effort change installs a new pin on the same session key.
    let target = v1::RouteTarget {
        effort_key: Some("high".into()),
        ..route.clone()
    };
    let queued = daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(&agent), 0),
                agent_id: agent.clone(),
                target_route: Some(target),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: pin.generation,
                target_account_key: Some(account.clone()),
            },
        )
        .await
        .expect("next-turn switch");
    assert_accepted(&queued);
    let live = SampleSession {
        harness_key: route.harness_key.clone(),
        provider_key: "anthropic".into(),
        account_key: account.clone(),
        session_gen: LIVE,
    };
    let (id, row) = (agent.clone(), live.clone());
    let attempt = daemon
        .host(move |tx| {
            let mut row_agent = tx.get::<v1::Agent>(&id).cloned().unwrap();
            row_agent.role_key = "lead".into();
            row_agent.state = Some(v1::AgentState::Running as i32);
            tx.put(row_agent);
            tx.sql
                .execute(
                    "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state, session_gen)
                     VALUES (?1, ?2, ?3, ?4, 'warm', ?5)",
                    params![id, row.harness_key, row.provider_key, row.account_key, LIVE as i64],
                )
                .unwrap();
            let pin_generation = tx.get::<v1::Pin>(&id).unwrap().generation;
            let meta = tx.internal().agents.get_mut(&id).unwrap();
            assert!(meta.pending_route.is_some(), "NEXT_TURN switch is pending");
            meta.turn_generation += 1;
            meta.turn_id = format!("turn-h3-{}", meta.turn_generation);
            meta.turn_settled = false;
            let attempt = TurnAttempt {
                intent_key: "send:t6b".into(),
                turn_id: meta.turn_id.clone(),
                turn_generation: meta.turn_generation,
            };
            meta.active_attempt = Some(ActiveAttempt {
                intent_key: attempt.intent_key.clone(),
                turn_id: attempt.turn_id.clone(),
                turn_generation: attempt.turn_generation,
                kind: AttemptKind::Send,
                key: AttemptKey {
                    harness_key: row.harness_key.clone(),
                    provider_key: row.provider_key.clone(),
                    account_key: row.account_key.clone(),
                },
                session_gen: LIVE as i64,
                session_bind_token: "bind".into(),
                pin_generation,
                phase: AttemptPhase::Accepted {
                    provider_turn_id: None,
                },
            });
            Ok((attempt, pin_generation))
        })
        .await
        .unwrap()
        .unwrap();
    let (attempt, reserved_pin) = attempt;
    let ledger = Arc::new(TurnLedger::manual(daemon.clone()));
    let bridge = SettlementBridge::new(ledger.clone());
    ledger.expect(&agent, &attempt, reserved_pin);
    ledger.started(&attempt.intent_key).await;
    bridge
        .on_attempt_usage(&agent, &attempt, usage(OVER_CAP, Some(live)))
        .await;
    bridge
        .on_turn_settled(&agent, &attempt, TurnOutcome::Completed)
        .await;
    let ticket = ledger.ticket(&attempt.intent_key).unwrap();
    ledger.tick().await;
    assert_eq!(ticket.wait().await, Some(Settled::Settled));
    let (pin_after, rotation) = daemon.read(|s| {
        (
            s.get::<v1::Pin>(&agent).unwrap().generation,
            s.internal.agents[&agent].rotation.clone(),
        )
    });
    assert!(
        pin_after > reserved_pin,
        "the settle committed the NEXT_TURN route"
    );
    assert_eq!(rotation, None, "the new pin is never authorized");
    daemon.shutdown();
}

/// F94: a write failing inside A's own settle savepoint strikes only A; healthy B settles in the same tick.
#[tokio::test]
async fn t8g_failed_seed_write_strikes_only_its_attempt() {
    const PEER: &str = "agent-h3-peer";
    let rig = rig("h3-t8g").await;
    rig.edit(|tx| {
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", PEER, 1)),
            thread_id: "thread-h3-peer".into(),
            role_key: "implementer".into(),
            state: Some(v1::AgentState::Running as i32),
            ..Default::default()
        });
        tx.internal().agents.insert(
            PEER.into(),
            AgentMeta {
                mission_id: MISSION.into(),
                turn_id: "turn-peer-1".into(),
                turn_generation: 1,
                ..Default::default()
            },
        );
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", PEER, 1)),
            agent_id: PEER.into(),
            generation: 1,
            ..Default::default()
        });
        tx.sql
            .execute_batch(&format!(
                "CREATE TRIGGER h3_fail_seed BEFORE INSERT ON entities WHEN NEW.id = '{}'
                 BEGIN SELECT RAISE(ABORT, 'injected seed write failure'); END;",
                seed_record_id(LEAD, 1)
            ))
            .unwrap();
    })
    .await;
    let a = rig.deliver("send:a", LIVE).await;
    let b = TurnAttempt {
        intent_key: "send:peer".into(),
        turn_id: "turn-peer-1".into(),
        turn_generation: 1,
    };
    rig.ledger.expect(PEER, &b, 1);
    rig.ledger.started(&b.intent_key).await;
    rig.bridge
        .on_attempt_usage(LEAD, &a, usage(OVER_CAP, Some(session(ACCOUNT, LIVE))))
        .await;
    rig.bridge
        .on_turn_settled(LEAD, &a, TurnOutcome::Completed)
        .await;
    rig.bridge
        .on_turn_settled(PEER, &b, TurnOutcome::Completed)
        .await;
    let a_ticket = rig.ledger.ticket(&a.intent_key).unwrap();
    let b_ticket = rig.ledger.ticket(&b.intent_key).unwrap();

    let report = rig.ledger.tick().await;
    assert!(!report.failed, "no tick aborts");
    assert_eq!(report.faults, [a.intent_key.as_str()], "A gets the strike");
    assert_eq!(b_ticket.wait().await, Some(Settled::Settled), "B settles");
    let meta = rig.meta();
    assert!(!meta.turn_settled, "A's settle rolled back alone");
    assert_eq!(meta.rotation, None);
    assert!(rig.restarts().await.is_empty());

    rig.edit(|tx| tx.sql.execute_batch("DROP TRIGGER h3_fail_seed").unwrap())
        .await;
    let report = rig.ledger.tick().await;
    assert!(!report.failed && report.faults.is_empty());
    assert_eq!(a_ticket.wait().await, Some(Settled::Settled));
    assert_eq!(rig.intent().unwrap().state, RotationState::Applied);
    assert_eq!(rig.restarts().await.len(), 1, "applied exactly once");
    rig.daemon.shutdown();
}
