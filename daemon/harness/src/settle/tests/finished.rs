//! Journal tests for "Thread finished" across turn outcomes, holds, savepoint rollbacks, and boot settlement.

use std::sync::Arc;

use akort_proto::v1;

use super::*;
use crate::daemon::DaemonConfig;
use crate::daemon::test_support::{self as ts, TempDir};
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

impl FinishedRig {
    async fn new(label: &str) -> Self {
        let dir = TempDir::new(label);
        let daemon =
            AkortDaemon::open(DaemonConfig::new(dir.0.join("state")).with_clock(ts::clock()))
                .expect("open daemon");
        daemon
            .host(|tx| {
                tx.put(v1::Project {
                    r#ref: Some(tx.make_ref("projects", PROJECT, 1)),
                    name: "Atlas".to_owned(),
                    ..Default::default()
                });
                let env = tx.env.to_owned();
                tx.internal().missions.insert(
                    MISSION.to_owned(),
                    MissionMeta {
                        owner_epoch: 1,
                        owner_environment_id: env,
                        ..Default::default()
                    },
                );
                tx.put(v1::Mission {
                    r#ref: Some(tx.make_ref("missions", MISSION, 1)),
                    project_id: PROJECT.to_owned(),
                    root_id: ROOT.to_owned(),
                    title: "Root thread".to_owned(),
                    pause_phase: Some(v1::PausePhase::Live as i32),
                    owner_epoch: 1,
                    ..Default::default()
                });
                tx.internal().agents.insert(
                    ROOT.to_owned(),
                    AgentMeta {
                        mission_id: MISSION.to_owned(),
                        turn_id: "turn-0".to_owned(),
                        turn_generation: 0,
                        turn_settled: true,
                        ..Default::default()
                    },
                );
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", ROOT, 1)),
                    parent_id: None,
                    thread_id: format!("thread-{ROOT}"),
                    title: "Lead".to_owned(),
                    role_key: "coordinator".to_owned(),
                    state: Some(v1::AgentState::Waiting as i32),
                    ..Default::default()
                });
                tx.put(v1::Pin {
                    r#ref: Some(tx.make_ref("pins", ROOT, 1)),
                    generation: PIN_GEN,
                    route: Some(v1::RouteTarget {
                        harness_key: "codex".to_owned(),
                        model_key: "gpt-5".to_owned(),
                        ..Default::default()
                    }),
                    account_key: "acct-1".to_owned(),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed");
        let ledger = TurnLedger::manual(daemon.clone());
        Self {
            _dir: dir,
            daemon,
            ledger,
        }
    }

    async fn begin_turn(&self, turn_id: &str, turn_generation: u64) -> TurnAttempt {
        let tid = turn_id.to_owned();
        self.daemon
            .host(move |tx| {
                let meta = tx.internal().agents.get_mut(ROOT).expect("root meta");
                meta.turn_id = tid;
                meta.turn_generation = turn_generation;
                meta.turn_settled = false;
                crate::mission::set_agent_state(tx, ROOT, v1::AgentState::Running)?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("begin turn");
        let attempt = TurnAttempt {
            intent_key: format!("intent-{turn_id}"),
            turn_id: turn_id.to_owned(),
            turn_generation,
        };
        self.ledger.expect(ROOT, &attempt, PIN_GEN);
        self.ledger.started(&attempt.intent_key).await;
        attempt
    }

    fn thread_finished_count(&self) -> usize {
        self.daemon.read(|state| {
            state
                .tables
                .activity
                .values()
                .filter(|row| row.kind == Some(v1::ActivityKind::ThreadFinished as i32))
                .count()
        })
    }

    async fn install_settle_fault_trigger(&self) {
        self.daemon
            .host(|tx| {
                tx.sql
                    .execute_batch(
                        "CREATE TRIGGER fail_agent_settle \
                         BEFORE UPDATE ON entities \
                         WHEN NEW.kind = 'agents' \
                         BEGIN \
                             SELECT RAISE(ABORT, 'injected settle fault'); \
                         END;",
                    )
                    .expect("create trigger");
                Ok(())
            })
            .await
            .expect("host")
            .expect("trigger");
    }

    async fn drop_settle_fault_trigger(&self) {
        self.daemon
            .host(|tx| {
                tx.sql
                    .execute_batch("DROP TRIGGER IF EXISTS fail_agent_settle;")
                    .expect("drop trigger");
                Ok(())
            })
            .await
            .expect("host")
            .expect("drop trigger");
    }
}

impl Drop for FinishedRig {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

fn agent_meta_cmd(tx: &Tx, agent_id: &str) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        target: Some(v1::Target {
            environment_id: tx.env.to_owned(),
            entity_id: Some(agent_id.to_owned()),
            ..Default::default()
        }),
        ..Default::default()
    })
}

#[tokio::test]
async fn completed_turn_gives_one_and_failed_cancelled_not_run_refused_or_outage_give_none() {
    let rig = FinishedRig::new("fin-completed").await;
    let attempt = rig.begin_turn("turn-ok", 1).await;
    rig.ledger
        .push_output(ROOT, &attempt, Output::Text("done".into()))
        .await;
    rig.ledger.settled(ROOT, &attempt, TurnOutcome::Completed);
    let report = rig.ledger.tick().await;
    assert_eq!(
        report.terminals,
        vec![(attempt.intent_key, Settled::Settled)]
    );
    assert_eq!(rig.thread_finished_count(), 1);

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
        rig.ledger.settled(ROOT, &attempt, outcome);
        let report = rig.ledger.tick().await;
        assert_eq!(
            report.terminals,
            vec![(attempt.intent_key, Settled::Settled)],
            "{label}"
        );
        assert_eq!(rig.thread_finished_count(), 0, "{label}");
    }

    // Refused model (strict governance mismatch).
    let rig = FinishedRig::new("fin-refused-model").await;
    let attempt = rig.begin_turn("turn-mismatch", 1).await;
    let route = v1::RouteTarget {
        harness_key: "codex".to_owned(),
        model_key: "gpt-5".to_owned(),
        ..Default::default()
    };
    rig.ledger.record_dispatched_governance(
        &attempt.intent_key,
        DispatchedGovernance {
            policy: EffectivePolicy::default_for(&route.model_key),
            mission_id: MISSION.to_owned(),
            agent_id: ROOT.to_owned(),
            plan_node_id: None,
            role: "reviewer".to_owned(),
            adapter_key: route.harness_key.clone(),
            route,
            account_id: "acct-1".to_owned(),
            endpoint_fingerprint: None,
            chain_entry: ChainEntry::Standard,
        },
    );
    rig.ledger.record_usage(
        ROOT,
        &attempt,
        UsageSample {
            call: Some(CallUsage {
                call_key: "call-1".to_owned(),
                model_key: "substituted-model".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    rig.ledger.settled(ROOT, &attempt, TurnOutcome::Completed);
    let report = rig.ledger.tick().await;
    assert_eq!(
        report.terminals,
        vec![(attempt.intent_key, Settled::MismatchBlocked)]
    );
    assert_eq!(rig.thread_finished_count(), 0);

    // Outage close.
    let rig = FinishedRig::new("fin-outage").await;
    rig.ledger.set_outage_terminal(Arc::new(|_, _| Ok(())));
    let attempt = rig.begin_turn("turn-outage", 1).await;
    rig.ledger.record_provider_signal(
        ROOT,
        &attempt,
        ProviderSignal {
            network_failure: true,
            ..Default::default()
        },
    );
    rig.ledger.settled(ROOT, &attempt, TurnOutcome::Completed);
    let report = rig.ledger.tick().await;
    assert_eq!(
        report.terminals,
        vec![(attempt.intent_key, Settled::OutageClosed)]
    );
    assert_eq!(rig.thread_finished_count(), 0);
}

#[tokio::test]
async fn held_agent_and_owner_release_give_none_and_next_completed_turn_gives_one() {
    let rig = FinishedRig::new("fin-held").await;
    let attempt = rig.begin_turn("turn-held", 1).await;
    rig.ledger.settled(ROOT, &attempt, TurnOutcome::Completed);

    rig.install_settle_fault_trigger().await;
    let first = rig.ledger.tick().await;
    assert_eq!(first.faults, vec![attempt.intent_key.clone()]);
    assert!(first.terminals.is_empty());
    assert_eq!(rig.thread_finished_count(), 0);

    let second = rig.ledger.tick().await;
    assert_eq!(
        second.terminals,
        vec![(attempt.intent_key.clone(), Settled::Held)]
    );
    assert_eq!(rig.thread_finished_count(), 0);
    assert!(rig.daemon.read(|s| matches!(
        s.internal.agents.get(ROOT).and_then(|m| m.hold.as_ref()).map(|h| &h.reason),
        Some(HoldReason::SettleFailed { .. })
    )));

    rig.drop_settle_fault_trigger().await;

    // Owner resumes the held agent: Running -> Waiting with turn_settled and no hold, still 0 rows.
    rig.daemon
        .host(|tx| {
            let req = v1::ResumeAgentRequest {
                meta: agent_meta_cmd(tx, ROOT),
                ..Default::default()
            };
            crate::mission::resume_agent(tx, &req)?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("resume held agent");
    assert_eq!(
        rig.daemon.read(|s| s
            .get::<v1::Agent>(ROOT)
            .and_then(|a| a.state)
            .and_then(|raw| v1::AgentState::try_from(raw).ok())),
        Some(v1::AgentState::Waiting)
    );
    assert!(rig.daemon.read(|s| {
        let meta = s.internal.agents.get(ROOT).expect("root meta");
        meta.turn_settled && meta.hold.is_none()
    }));
    assert_eq!(rig.thread_finished_count(), 0);

    // Stop then resume also gives 0 rows.
    rig.daemon
        .host(|tx| {
            let stop = v1::StopAgentRequest {
                meta: agent_meta_cmd(tx, ROOT),
                ..Default::default()
            };
            crate::mission::stop_agent(tx, &stop)?;
            let resume = v1::ResumeAgentRequest {
                meta: agent_meta_cmd(tx, ROOT),
                ..Default::default()
            };
            crate::mission::resume_agent(tx, &resume)?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("stop and resume");
    assert_eq!(rig.thread_finished_count(), 0);

    // Next completed turn gives exactly 1.
    let next = rig.begin_turn("turn-next", 2).await;
    rig.ledger.settled(ROOT, &next, TurnOutcome::Completed);
    let report = rig.ledger.tick().await;
    assert_eq!(report.terminals, vec![(next.intent_key, Settled::Settled)]);
    assert_eq!(rig.thread_finished_count(), 1);
}

#[tokio::test]
async fn savepoint_rollback_then_success_gives_one_row_not_two() {
    let rig = FinishedRig::new("fin-savepoint-retry").await;
    let attempt = rig.begin_turn("turn-retry", 1).await;
    rig.ledger.settled(ROOT, &attempt, TurnOutcome::Completed);

    rig.install_settle_fault_trigger().await;
    let first = rig.ledger.tick().await;
    assert_eq!(first.faults, vec![attempt.intent_key.clone()]);
    assert!(first.terminals.is_empty());
    assert_eq!(rig.thread_finished_count(), 0);

    rig.drop_settle_fault_trigger().await;
    let second = rig.ledger.tick().await;
    assert_eq!(
        second.terminals,
        vec![(attempt.intent_key, Settled::Settled)]
    );
    assert_eq!(rig.thread_finished_count(), 1);
}

struct ExitedHost;

impl ProcessHost for ExitedHost {
    fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
        Liveness::Exited
    }
}

#[tokio::test]
async fn turn_cut_off_by_crash_and_settled_at_boot_gives_none() {
    let rig = FinishedRig::new("fin-boot-settle").await;
    let key = SessionKey {
        agent_id: ROOT.to_owned(),
        harness_key: "claude".to_owned(),
        provider_key: "claude".to_owned(),
        account_key: "acct-1".to_owned(),
    };
    let adapter = Arc::new(FakeAdapter::new(
        "claude",
        RuntimeClass::PerSessionSubprocess,
    ));
    let launch = SessionLaunch {
        external_session_id: "ext-boot-1".to_owned(),
        pid: Some(42_000),
        start_identity: Some("boot-proc".to_owned()),
        control_channel_uri: None,
        process_group_token: None,
        session_bind_token: "bind-boot-1".to_owned(),
    };
    let k = key.clone();
    crate::session_store::write(&rig.daemon, move |tx| {
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", ROOT, 1)),
            generation: PIN_GEN,
            route: Some(v1::RouteTarget {
                harness_key: "claude".to_owned(),
                model_key: "claude-sonnet".to_owned(),
                ..Default::default()
            }),
            account_key: "acct-1".to_owned(),
            ..Default::default()
        });
        let handle = crate::session_store::create_warm(tx, &k, &launch, 0)?;
        let meta = tx.internal().agents.get_mut(ROOT).expect("root meta");
        meta.turn_id = "turn-boot".to_owned();
        meta.turn_generation = 1;
        meta.turn_settled = false;
        meta.active_attempt = Some(ActiveAttempt {
            intent_key: "send:root:boot".to_owned(),
            turn_id: "turn-boot".to_owned(),
            turn_generation: 1,
            kind: AttemptKind::Send,
            key: AttemptKey::default(),
            session_gen: handle.session_gen,
            session_bind_token: launch.session_bind_token.clone(),
            pin_generation: PIN_GEN,
            phase: AttemptPhase::Accepted {
                provider_turn_id: Some("pt-boot".to_owned()),
            },
        });
        crate::mission::set_agent_state(tx, ROOT, v1::AgentState::Running)
            .map_err(|rej| crate::session_store::StoreError::Corrupt(format!("{rej:?}")))?;
        Ok(())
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

    let outcomes = hibernator.reconcile_on_boot().await.expect("reconcile");
    assert_eq!(outcomes, vec![(key, Reconciled::WarmReleased)]);
    assert_eq!(
        rig.daemon.read(|s| s
            .get::<v1::Agent>(ROOT)
            .and_then(|a| a.state)
            .and_then(|raw| v1::AgentState::try_from(raw).ok())),
        Some(v1::AgentState::Waiting)
    );
    assert!(rig.daemon.read(|s| {
        let meta = s.internal.agents.get(ROOT).expect("root meta");
        meta.turn_settled && meta.active_attempt.is_none()
    }));
    assert_eq!(rig.thread_finished_count(), 0);
}
