//! Journal tests for "Thread finished" across outcomes, holds, rollbacks, waves, and boot settlement.

use std::sync::Arc;

use akort_proto::v1;

use super::*;
use crate::daemon::{
    DaemonConfig,
    test_support::{self as ts, TempDir},
};
use crate::hibernation::{Hibernator, Reconciled};
use crate::mcp::advisories::CallUsage;
use crate::memory::FakeSampler;
use crate::pool::{FakeAdapter, RuntimeClass, SessionKey, SessionLaunch};
use crate::process::{Liveness, ProcessHost};
use crate::state::{
    ActiveAttempt, AgentMeta, AttemptKey, AttemptKind, AttemptPhase, HoldReason, MissionMeta,
};

const PROJECT: &str = "proj-fin";
const MISSION: &str = "mission-fin";
const ROOT: &str = "root-fin";
const PIN_GEN: u64 = 1;

struct FinishedRig {
    _dir: TempDir,
    daemon: Arc<AkortDaemon>,
    ledger: TurnLedger,
}

fn put_root_pin(tx: &mut Tx, harness: &str, model: &str) {
    tx.put(v1::Pin {
        r#ref: Some(tx.make_ref("pins", ROOT, 1)),
        agent_id: ROOT.into(),
        generation: PIN_GEN,
        route: Some(v1::RouteTarget {
            harness_key: harness.into(),
            model_key: model.into(),
            ..Default::default()
        }),
        account_key: "acct-1".into(),
        ..Default::default()
    });
}

fn root_cmd(tx: &Tx) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        target: Some(v1::Target {
            environment_id: tx.env.to_owned(),
            entity_id: Some(ROOT.into()),
            ..Default::default()
        }),
        ..Default::default()
    })
}

fn agent_meta(turn_id: &str, turn_generation: u64, turn_settled: bool) -> AgentMeta {
    AgentMeta {
        mission_id: MISSION.into(),
        turn_id: turn_id.into(),
        turn_generation,
        turn_settled,
        ..Default::default()
    }
}

impl FinishedRig {
    async fn new(label: &str) -> Self {
        let dir = TempDir::new(label);
        let daemon =
            AkortDaemon::open(DaemonConfig::new(dir.0.join("state")).with_clock(ts::clock()))
                .expect("open daemon");
        let rig = Self {
            _dir: dir,
            ledger: TurnLedger::manual(daemon.clone()),
            daemon,
        };
        rig.host_ok(|tx| {
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", PROJECT, 1)),
                name: "Atlas".into(),
                ..Default::default()
            });
            let env = tx.env.to_owned();
            tx.internal().missions.insert(
                MISSION.into(),
                MissionMeta {
                    owner_epoch: 1,
                    owner_environment_id: env,
                    ..Default::default()
                },
            );
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", MISSION, 1)),
                project_id: PROJECT.into(),
                root_id: ROOT.into(),
                title: "Root thread".into(),
                pause_phase: Some(v1::PausePhase::Live as i32),
                owner_epoch: 1,
                ..Default::default()
            });
            tx.internal()
                .agents
                .insert(ROOT.into(), agent_meta("turn-0", 0, true));
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", ROOT, 1)),
                thread_id: format!("thread-{ROOT}"),
                title: "Lead".into(),
                role_key: "coordinator".into(),
                state: Some(v1::AgentState::Waiting as i32),
                ..Default::default()
            });
            put_root_pin(tx, "codex", "gpt-5");
            Ok(())
        })
        .await;
        rig
    }

    async fn host_ok<F>(&self, f: F)
    where
        F: FnOnce(&mut Tx) -> Result<(), crate::error::Rejection> + Send + 'static,
    {
        self.daemon.host(f).await.expect("host").expect("tx");
    }

    async fn settle_outcome(&self, attempt: &TurnAttempt, outcome: TurnOutcome) -> Settled {
        self.ledger.settled(ROOT, attempt, outcome);
        let report = self.ledger.tick().await;
        assert_eq!(report.terminals.len(), 1);
        assert_eq!(report.terminals[0].0, attempt.intent_key);
        report.terminals[0].1
    }

    async fn settle_completed(&self, turn_id: &str, turn_generation: u64) -> Settled {
        let attempt = self.begin_turn(turn_id, turn_generation).await;
        self.settle_outcome(&attempt, TurnOutcome::Completed).await
    }

    async fn begin_turn(&self, turn_id: &str, turn_generation: u64) -> TurnAttempt {
        let tid = turn_id.to_owned();
        self.host_ok(move |tx| {
            *tx.internal().agents.get_mut(ROOT).expect("root") =
                agent_meta(&tid, turn_generation, false);
            crate::mission::set_agent_state(tx, ROOT, v1::AgentState::Running).map(|_| ())
        })
        .await;
        let attempt = TurnAttempt {
            intent_key: format!("intent-{turn_id}"),
            turn_id: turn_id.to_owned(),
            turn_generation,
        };
        self.ledger.expect(ROOT, &attempt, PIN_GEN);
        self.ledger.started(&attempt.intent_key).await;
        attempt
    }

    fn count_kind(&self, kind: v1::ActivityKind) -> usize {
        self.daemon.read(|s| {
            s.tables
                .activity
                .values()
                .filter(|r| r.kind == Some(kind as i32))
                .count()
        })
    }

    fn finished(&self) -> usize {
        self.count_kind(v1::ActivityKind::ThreadFinished)
    }

    fn assert_root_waiting_settled(&self) {
        assert_eq!(
            self.daemon.read(|s| s
                .get::<v1::Agent>(ROOT)
                .and_then(|a| a.state)
                .and_then(|raw| v1::AgentState::try_from(raw).ok())),
            Some(v1::AgentState::Waiting)
        );
        assert!(self.daemon.read(|s| {
            let m = &s.internal.agents[ROOT];
            m.turn_settled && m.hold.is_none() && m.active_attempt.is_none()
        }));
    }

    async fn set_settle_fault_trigger(&self, enable: bool) {
        let sql = if enable {
            "CREATE TRIGGER fail_agent_settle BEFORE UPDATE ON entities \
             WHEN NEW.kind = 'agents' BEGIN SELECT RAISE(ABORT, 'injected settle fault'); END;"
        } else {
            "DROP TRIGGER IF EXISTS fail_agent_settle;"
        };
        self.host_ok(move |tx| {
            tx.sql.execute_batch(sql).expect("trigger");
            Ok(())
        })
        .await;
    }

    async fn poison_into_settle_failed_hold(&self, turn_id: &str) {
        let attempt = self.begin_turn(turn_id, 1).await;
        self.ledger.settled(ROOT, &attempt, TurnOutcome::Completed);
        self.set_settle_fault_trigger(true).await;
        let first = self.ledger.tick().await;
        assert_eq!(first.faults, vec![attempt.intent_key.clone()]);
        assert!(first.terminals.is_empty() && self.finished() == 0);
        assert_eq!(
            self.ledger.tick().await.terminals,
            vec![(attempt.intent_key, Settled::Held)]
        );
        assert_eq!(self.finished(), 0);
        self.set_settle_fault_trigger(false).await;
    }
}

impl Drop for FinishedRig {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

#[tokio::test]
async fn completed_turn_gives_one_and_failed_cancelled_not_run_refused_or_outage_give_none() {
    let rig = FinishedRig::new("fin-completed").await;
    let attempt = rig.begin_turn("turn-ok", 1).await;
    rig.ledger
        .push_output(ROOT, &attempt, Output::Text("done".into()))
        .await;
    assert_eq!(
        rig.settle_outcome(&attempt, TurnOutcome::Completed).await,
        Settled::Settled
    );
    assert_eq!(rig.count_kind(v1::ActivityKind::ThreadFinished), 1);

    for (label, outcome) in [
        ("fin-failed", TurnOutcome::Failed("provider error".into())),
        ("fin-cancelled", TurnOutcome::Cancelled),
        (
            "fin-not-run",
            TurnOutcome::NotRun(NotRun::SessionOver("codex")),
        ),
    ] {
        let rig = FinishedRig::new(label).await;
        let attempt = rig.begin_turn("turn-1", 1).await;
        assert_eq!(
            rig.settle_outcome(&attempt, outcome).await,
            Settled::Settled,
            "{label}"
        );
        assert_eq!(rig.finished(), 0, "{label}");
    }

    let rig = FinishedRig::new("fin-refused-model").await;
    let attempt = rig.begin_turn("turn-mismatch", 1).await;
    let route = v1::RouteTarget {
        harness_key: "codex".into(),
        model_key: "gpt-5".into(),
        ..Default::default()
    };
    let gov = DispatchedGovernance {
        policy: EffectivePolicy::default_for(&route.model_key),
        mission_id: MISSION.into(),
        agent_id: ROOT.into(),
        plan_node_id: None,
        role: "reviewer".into(),
        adapter_key: route.harness_key.clone(),
        route,
        account_id: "acct-1".into(),
        endpoint_fingerprint: None,
        chain_entry: ChainEntry::Standard,
    };
    rig.ledger
        .record_dispatched_governance(&attempt.intent_key, gov);
    let sample = UsageSample {
        call: Some(CallUsage {
            call_key: "call-1".into(),
            model_key: "substituted-model".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    rig.ledger.record_usage(ROOT, &attempt, sample);
    assert_eq!(
        rig.settle_outcome(&attempt, TurnOutcome::Completed).await,
        Settled::MismatchBlocked
    );
    assert_eq!(rig.finished(), 0);

    let rig = FinishedRig::new("fin-outage").await;
    rig.ledger.set_outage_terminal(Arc::new(|_, _| Ok(())));
    let attempt = rig.begin_turn("turn-outage", 1).await;
    let sig = ProviderSignal {
        network_failure: true,
        ..Default::default()
    };
    rig.ledger.record_provider_signal(ROOT, &attempt, sig);
    assert_eq!(
        rig.settle_outcome(&attempt, TurnOutcome::Completed).await,
        Settled::OutageClosed
    );
    assert_eq!(rig.finished(), 0);
}

#[tokio::test]
async fn held_agent_and_owner_release_give_none_and_next_completed_turn_gives_one() {
    let rig = FinishedRig::new("fin-held").await;
    rig.poison_into_settle_failed_hold("turn-held").await;
    assert!(rig.daemon.read(|s| matches!(
        s.internal.agents[ROOT].hold.as_ref().map(|h| &h.reason),
        Some(HoldReason::SettleFailed { .. })
    )));

    rig.host_ok(|tx| {
        let req = v1::ResumeAgentRequest {
            meta: root_cmd(tx),
            ..Default::default()
        };
        crate::mission::resume_agent(tx, &req).map(|_| ())
    })
    .await;
    rig.assert_root_waiting_settled();
    assert_eq!(rig.finished(), 0);
    assert_eq!(rig.settle_completed("turn-next", 2).await, Settled::Settled);
    assert_eq!(rig.finished(), 1);

    // Stop then resume while the SettleFailed hold is still present also gives 0 rows.
    let held_stop = FinishedRig::new("fin-held-stop-resume").await;
    held_stop
        .poison_into_settle_failed_hold("turn-held-stop")
        .await;
    held_stop
        .host_ok(|tx| {
            let meta = root_cmd(tx);
            let stop = v1::StopAgentRequest {
                meta: meta.clone(),
                ..Default::default()
            };
            let resume = v1::ResumeAgentRequest {
                meta,
                ..Default::default()
            };
            crate::mission::stop_agent(tx, &stop)?;
            crate::mission::resume_agent(tx, &resume)?;
            put_root_pin(tx, "codex", "gpt-5");
            Ok(())
        })
        .await;
    assert_eq!(held_stop.finished(), 0);
    assert_eq!(
        held_stop.settle_completed("turn-after-stop", 2).await,
        Settled::Settled
    );
    assert_eq!(held_stop.finished(), 1);
}

#[tokio::test]
async fn savepoint_rollback_then_success_gives_one_row_not_two() {
    let rig = FinishedRig::new("fin-savepoint-retry").await;
    let attempt = rig.begin_turn("turn-retry", 1).await;
    rig.ledger.settled(ROOT, &attempt, TurnOutcome::Completed);
    rig.set_settle_fault_trigger(true).await;
    let first = rig.ledger.tick().await;
    assert_eq!(first.faults, vec![attempt.intent_key.clone()]);
    assert!(first.terminals.is_empty() && rig.finished() == 0);
    rig.set_settle_fault_trigger(false).await;
    assert_eq!(
        rig.ledger.tick().await.terminals,
        vec![(attempt.intent_key, Settled::Settled)]
    );
    assert_eq!(rig.finished(), 1);
}

struct ExitedHost;
impl ProcessHost for ExitedHost {
    fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
        Liveness::Exited
    }
}

fn open_attempt_seed(session_gen: i64, bind_token: String) -> ActiveAttempt {
    ActiveAttempt {
        intent_key: "seed:root:boot".into(),
        turn_id: "turn-boot".into(),
        turn_generation: 1,
        kind: AttemptKind::Seed,
        key: AttemptKey {
            harness_key: "claude".into(),
            provider_key: "anthropic".into(),
            account_key: "acct-1".into(),
        },
        session_gen,
        session_bind_token: bind_token,
        pin_generation: PIN_GEN,
        phase: AttemptPhase::Accepted {
            provider_turn_id: Some("pt-seed".into()),
        },
    }
}

#[tokio::test]
async fn turn_cut_off_by_crash_and_settled_at_boot_gives_none() {
    let rig = FinishedRig::new("fin-boot-settle").await;
    let key = SessionKey {
        agent_id: ROOT.into(),
        harness_key: "claude".into(),
        provider_key: "anthropic".into(),
        account_key: "acct-1".into(),
    };
    let adapter = Arc::new(FakeAdapter::new(
        "claude",
        RuntimeClass::PerSessionSubprocess,
    ));
    let launch = SessionLaunch {
        external_session_id: "ext-boot-1".into(),
        pid: Some(42_000),
        start_identity: Some("boot-proc".into()),
        control_channel_uri: None,
        process_group_token: None,
        session_bind_token: "bind-boot-1".into(),
    };
    let k = key.clone();
    crate::session_store::write(&rig.daemon, move |tx| {
        put_root_pin(tx, "claude", "claude-sonnet");
        let handle = crate::session_store::create_warm(tx, &k, &launch, 0)?;
        crate::session_store::put_session_process(tx, &k, &launch, handle.session_gen);
        let meta = tx.internal().agents.get_mut(ROOT).expect("root meta");
        *meta = agent_meta("turn-boot", 1, false);
        meta.active_attempt = Some(open_attempt_seed(
            handle.session_gen,
            launch.session_bind_token,
        ));
        crate::mission::set_agent_state(tx, ROOT, v1::AgentState::Running)
            .map_err(|rej| crate::session_store::StoreError::Corrupt(format!("{rej:?}")))
    })
    .await
    .expect("seed boot turn");
    let hibernator = Hibernator::new(
        rig.daemon.clone(),
        Arc::new(FakeSampler::new(10.0)),
        ts::clock(),
        Arc::new(ExitedHost),
    )
    .with_adapter("claude", adapter);
    assert_eq!(
        hibernator.reconcile_on_boot().await.expect("reconcile"),
        vec![(key, Reconciled::SeedSettledInterrupted)]
    );
    rig.assert_root_waiting_settled();
    assert_eq!(rig.finished(), 0);
}

#[tokio::test]
async fn lead_settling_after_its_wave_gives_one_thread_finished() {
    let rig = FinishedRig::new("fin-lead-after-wave").await;
    let wid = uuid::Uuid::now_v7().to_string();
    rig.host_ok(move |tx| {
        let req = v1::OpenWaveRequest {
            wave_id: wid.clone(),
            parent_id: ROOT.into(),
            expected_count: Some(1),
            ..Default::default()
        };
        crate::mission::waves::open_wave(tx, &req)?;
        tx.internal()
            .agents
            .insert("child-wave".into(), agent_meta("turn-child", 1, false));
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", "child-wave", 1)),
            parent_id: Some(ROOT.into()),
            wave_id: Some(wid.clone()),
            thread_id: "thread-child-wave".into(),
            title: "Worker".into(),
            role_key: "worker".into(),
            state: Some(v1::AgentState::Running as i32),
            ..Default::default()
        });
        crate::mission::waves::on_member_spawned(tx, &wid, "child-wave")
    })
    .await;
    rig.host_ok(|tx| {
        crate::mission::set_agent_state(tx, "child-wave", v1::AgentState::Done).map(|_| ())
    })
    .await;
    assert_eq!(
        (
            rig.count_kind(v1::ActivityKind::WaveFinished),
            rig.finished()
        ),
        (1, 0)
    );
    rig.host_ok(|tx| {
        tx.internal()
            .agents
            .get_mut(ROOT)
            .expect("root")
            .system_inbox
            .clear();
        Ok(())
    })
    .await;
    assert_eq!(
        rig.settle_completed("turn-after-wave", 1).await,
        Settled::Settled
    );
    assert_eq!(rig.finished(), 1);
}
