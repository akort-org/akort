//! An open turn taken over by a restarted daemon, at boot and by a cancel: both check it as the daemon that sent it would.

use std::time::Duration;

use crate::daemon::{DaemonConfig, test_support as ts};
use crate::memory::FakeSampler;
use crate::outage::HealthBridge;
use crate::pool::{
    FakeAdapter, LaunchSpec, Reattached, SessionBinding, TerminateOutcome, TurnObserver,
    TurnOutcome,
};
use crate::runner::tests::{Rig, no_spec, rig};
use crate::settle::Settled;
use crate::transcript::Output;

use super::*;

const BOUND: Duration = Duration::from_secs(20);
const PINNED_MODEL: &str = "claude-sonnet";
const EARLY: &str = "early output";

#[derive(Debug, Clone, Copy)]
enum Path {
    Boot,
    Cancel,
}

const PATHS: [Path; 2] = [Path::Boot, Path::Cancel];

/// Replays [`EARLY`] before `resume_tracking` returns, as a runtime does that held it over the restart.
struct Replaying {
    inner: FakeAdapter,
    ledger: Arc<TurnLedger>,
}

impl RuntimeAdapter for Replaying {
    fn adapter_key(&self) -> &'static str {
        self.inner.adapter_key()
    }

    fn runtime_class(&self) -> RuntimeClass {
        self.inner.runtime_class()
    }

    fn replays_turn_output(&self) -> bool {
        true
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

    fn resume_tracking<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: Option<&'a str>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let early = Output::Text(EARLY.into());
            self.ledger.push_output("a1", attempt, early).await;
            // A turn that is not held would be written by this.
            self.ledger.tick().await;
            self.inner
                .resume_tracking(launch, attempt, provider_turn_id)
                .await
        })
    }
}

/// A turn one daemon process delivered, and the ledger of the process that took it over.
struct Resumed {
    rig: Rig,
    ledger: Arc<TurnLedger>,
    attempt: TurnAttempt,
}

async fn set_role(daemon: &AkortDaemon, role: &'static str) {
    store::write(daemon, move |tx| {
        let mut agent = tx.get::<v1::Agent>("a1").cloned().unwrap();
        agent.role_key = role.into();
        tx.put(agent);
        Ok(())
    })
    .await
    .unwrap();
}

/// Delivers a turn as `role`, lets `meanwhile` change what is stored, closes the daemon, and resumes the turn in one opened on the same storage.
async fn resumed(
    path: Path,
    role: &'static str,
    meanwhile: impl FnOnce(&mut crate::state::AgentMeta) + Send + 'static,
) -> Resumed {
    let mut rig = rig("resumed-turn", no_spec()).await;
    let mut handle = ts::handle(&rig.key, HandleState::Warm);
    handle.launch_marker = store::LaunchMarker::Running;
    handle.session_bind_token = Some("bind-1".into());
    handle.control_channel_uri = Some("fake://claude/acct".into());
    handle.resume_attempt_id = Some("fresh:1".into());
    ts::seed(&rig.daemon, handle).await;
    set_role(&rig.daemon, role).await;
    rig.enqueue_send("hello").await;
    assert_eq!(rig.drain().await.settled, 1);
    // What the turn was admitted under decides, not what its agent is now.
    set_role(&rig.daemon, "test-worker").await;
    let open = store::write(&rig.daemon, move |tx| {
        let meta = tx.internal().agents.get_mut("a1").unwrap();
        meanwhile(meta);
        Ok(meta.active_attempt.clone())
    })
    .await
    .unwrap()
    .expect("the turn is open");

    let handle = ts::get(&rig.daemon, &rig.key).await;
    let launch = store::launch_of(&handle, None);
    let state = rig.daemon.state_dir().to_path_buf();
    rig.daemon.shutdown();
    rig.daemon = AkortDaemon::open(DaemonConfig::new(state).with_clock(ts::clock()))
        .expect("the storage opens again");
    let inner = FakeAdapter::new("claude", RuntimeClass::Multiplexed);
    inner.script_resume_tracking(Ok(()));
    inner.script_reattach(Ok(Reattached {
        launch: launch.clone(),
        session_gen: handle.session_gen,
    }));
    let ledger = Arc::new(TurnLedger::manual(rig.daemon.clone()));
    let adapter = Arc::new(Replaying {
        inner,
        ledger: ledger.clone(),
    });
    let hibernator = Arc::new(
        Hibernator::new(
            rig.daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            ts::clock(),
            Arc::new(crate::process::ProcfsHost),
        )
        .with_adapter("claude", adapter.clone())
        .with_ledger(ledger.clone()),
    );
    match path {
        Path::Boot => {
            let outcomes = tokio::time::timeout(BOUND, hibernator.reconcile_on_boot())
                .await
                .expect("boot ends")
                .expect("boot is not refused");
            let tracked = crate::hibernation::Reconciled::AttemptTracked;
            assert_eq!(outcomes, [(rig.key.clone(), tracked)]);
        }
        Path::Cancel => {
            let runner = PoolRunner::new(
                rig.daemon.clone(),
                &RuntimeTable::empty(),
                hibernator,
                ledger.clone(),
            );
            let binding = runner
                .tracked_binding(&rig.key, &open, adapter.as_ref(), launch)
                .await;
            assert!(matches!(binding, Binding::Live(_)));
        }
    }
    Resumed {
        attempt: turn_of(&open),
        rig,
        ledger,
    }
}

impl Resumed {
    fn published(&self) -> String {
        let rows = ts::agent_rows(&self.rig.daemon).into_iter();
        rows.filter(|row| row.turn_id == self.attempt.turn_id)
            .filter_map(|row| match row.body {
                Some(v1::transcript_item::Body::Text(text)) => Some(text.text),
                _ => None,
            })
            .collect()
    }

    /// Ends the turn with `model` reported.
    async fn ends(&self, model: &str) -> Settled {
        let sample = crate::mcp::advisories::UsageSample {
            call: Some(crate::mcp::advisories::CallUsage {
                call_key: "call-1".into(),
                model_key: model.into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        self.ledger.record_usage("a1", &self.attempt, sample);
        self.ledger
            .settled("a1", &self.attempt, TurnOutcome::Completed);
        let report = self.ledger.tick().await;
        assert_eq!(report.terminals.len(), 1, "{report:?}");
        report.terminals[0].1
    }

    /// Everything the thread says, markers included.
    fn thread(&self) -> String {
        format!("{:?}", ts::agent_rows(&self.rig.daemon))
    }

    fn agent_failed(&self) -> bool {
        self.rig.daemon.read(|state| {
            state
                .get::<v1::Agent>("a1")
                .and_then(crate::state::agent_state)
                == Some(v1::AgentState::Failed)
        })
    }

    fn stored_governance_is_gone(&self) -> bool {
        self.rig.daemon.read(|state| {
            let meta = &state.internal.agents["a1"];
            meta.attempt_governance.is_none() && meta.active_attempt.is_none()
        })
    }
}

#[tokio::test]
async fn a_resumed_strict_turn_holds_its_output_until_its_model_is_verified() {
    for path in PATHS {
        for (model, settled, published) in [
            (PINNED_MODEL, Settled::Settled, EARLY),
            ("some-other-model", Settled::MismatchBlocked, ""),
        ] {
            let turn = resumed(path, "reviewer", |_| ()).await;
            assert_eq!(turn.ledger.tick().await.transactions, 0, "{path:?}: held");
            assert!(!turn.ledger.flush_agent_durably("a1").await, "{path:?}");
            assert_eq!(turn.published(), "", "{path:?}");

            assert_eq!(turn.ends(model).await, settled, "{path:?} {model}");
            assert_eq!(turn.published(), published, "{path:?} {model}");
            assert!(turn.ledger.flush_agent_durably("a1").await, "{path:?}");
            assert!(turn.stored_governance_is_gone(), "{path:?} {model}");
        }
    }
}

#[tokio::test]
async fn a_resumed_ordinary_turn_writes_its_output_as_it_arrives() {
    for path in PATHS {
        let turn = resumed(path, "test-worker", |_| ()).await;
        assert!(turn.ledger.flush_agent_durably("a1").await, "{path:?}");
        assert_eq!(turn.published(), EARLY, "{path:?}");
        assert_eq!(turn.ends("some-other-model").await, Settled::Settled);
    }
}

/// OpenCode and Codex do not repeat what was written, so only the transcript tells that the agent had answered.
#[tokio::test]
async fn a_resumed_turn_that_fails_without_another_word_is_cut_off_and_not_unanswered() {
    let mut rig = rig("resumed-cut-off", no_spec()).await;
    rig.warm().await;
    rig.enqueue_send("hello").await;
    assert_eq!(rig.drain().await.settled, 1);
    let active = |daemon: &AkortDaemon| {
        daemon.read(|state| state.internal.agents["a1"].active_attempt.clone())
    };
    let open = active(&rig.daemon).expect("the turn is open");
    let turn = turn_of(&open);
    let half = Output::Text("half an answer".into());
    rig.ledger.push_output("a1", &turn, half).await;
    assert!(rig.ledger.flush_agent_durably("a1").await);

    let launch = store::launch_of(&ts::get(&rig.daemon, &rig.key).await, None);
    let state = rig.daemon.state_dir().to_path_buf();
    rig.daemon.shutdown();
    rig.daemon = AkortDaemon::open(DaemonConfig::new(state).with_clock(ts::clock()))
        .expect("the storage opens again");
    let ledger = TurnLedger::manual(rig.daemon.clone());
    let adapter = FakeAdapter::new("claude", RuntimeClass::Multiplexed);
    assert!(!adapter.replays_turn_output());
    adapter.script_resume_tracking(Ok(()));
    let resumed = ledger.resume_tracking("a1", &open, &adapter, &launch).await;
    resumed.expect("resumed");
    ledger.settled("a1", &turn, TurnOutcome::Failed("sk-secret".into()));
    assert_eq!(ledger.tick().await.terminals[0].1, Settled::Settled);

    let rows = ts::agent_rows(&rig.daemon).into_iter();
    let said: Vec<String> = rows
        .filter(|row| row.turn_id == turn.turn_id)
        .filter_map(|row| match row.body? {
            v1::transcript_item::Body::Text(text) => Some(text.text),
            v1::transcript_item::Body::Marker(marker) => Some(marker.label),
            _ => None,
        })
        .collect();
    let cut_off = "The agent's turn failed before it finished.";
    assert_eq!(said.last().map(String::as_str), Some(cut_off), "{said:?}");
    assert_eq!(said[said.len() - 2], "half an answer", "{said:?}");
    assert!(
        !said.iter().any(|row| row.contains("Not answered")),
        "{said:?}"
    );
    let end = rig
        .daemon
        .read(|state| state.internal.agents["a1"].last_turn_end.clone());
    let reason = end.and_then(|end| end.reason).expect("what a lead reads");
    assert!(
        reason.contains("stopped before its turn finished"),
        "{reason}"
    );
}

type Loss = fn(&mut crate::state::AgentMeta);

/// What leaves a resumed turn unverifiable, the role it ran as, and a part of the reason its agent fails with.
const LOSSES: [(&str, &str, Loss, &str); 4] = [
    (
        "missing",
        "test-worker",
        |meta| meta.attempt_governance = None,
        "lost the record",
    ),
    (
        "unreadable",
        "test-worker",
        |meta| meta.attempt_governance.as_mut().unwrap().admitted = "{".into(),
        "lost the record",
    ),
    (
        "of another turn",
        "test-worker",
        |meta| meta.attempt_governance.as_mut().unwrap().turn_generation += 1,
        "lost the record",
    ),
    (
        "given up",
        "reviewer",
        |meta| meta.attempt_governance.as_mut().unwrap().output_released = true,
        "too long to be checked again",
    ),
];

#[tokio::test]
async fn a_resumed_turn_that_cannot_be_verified_is_never_published() {
    for path in PATHS {
        for (loss, role, lose, reason) in LOSSES {
            let turn = resumed(path, role, lose).await;
            assert_eq!(turn.ledger.tick().await.transactions, 0, "{path:?} {loss}");
            // The model it reports now is the right one; one it reported before the restart is unknown.
            let settled = turn.ends(PINNED_MODEL).await;
            assert_eq!(settled, Settled::MismatchBlocked, "{path:?} {loss}");
            assert_eq!(turn.published(), "", "{path:?} {loss}");
            assert!(turn.agent_failed(), "{path:?} {loss}");
            assert!(turn.thread().contains(reason), "{}", turn.thread());
        }
    }
}

#[tokio::test]
async fn a_401_of_a_turn_that_cannot_be_verified_never_rejects_a_login() {
    for path in PATHS {
        for (loss, role, lose, reason) in LOSSES {
            let turn = resumed(path, role, lose).await;
            let signal = crate::ProviderSignal {
                http_status: Some(401),
                credential_rejected: true,
                ..Default::default()
            };
            HealthBridge::new(turn.ledger.clone())
                .on_provider_error("a1", &turn.attempt, signal)
                .await;
            let settled = turn.ends(PINNED_MODEL).await;
            assert_eq!(settled, Settled::MismatchBlocked, "{path:?} {loss}");
            assert_eq!(turn.published(), "", "{path:?} {loss}");
            let (marked, held) = turn.rig.daemon.read(|state| {
                let account = state.get::<v1::Account>("acct").unwrap();
                let held = state.internal.agents["a1"].hold.is_some();
                (account.sign_in_required.is_some(), held)
            });
            assert!(!marked && !held, "{path:?} {loss}");
            let rejected = store::write(&turn.rig.daemon, |tx| {
                let login = accounts::credential_state(tx.sql, "acct")
                    .map_err(|error| StoreError::Corrupt(error.to_string()))?;
                Ok(login.expect("a source").is_rejected())
            })
            .await
            .unwrap();
            assert!(!rejected, "{path:?} {loss}");
            let thread = turn.thread();
            assert!(
                thread.contains(reason) && thread.contains("HTTP 401"),
                "{thread}"
            );
        }
    }
}
