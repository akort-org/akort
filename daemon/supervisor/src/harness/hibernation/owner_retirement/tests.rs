use std::sync::atomic::Ordering;

use akort_proto::v1;

use super::super::{Authority, HeldPass, OwnerClaim, Reconciled, RuntimeLiveness};
use super::*;
use crate::daemon::AkortDaemon;
use crate::daemon::test_support::{self as ts, TempDir};
use crate::harness::memory::FakeSampler;
use crate::harness::pool::{FakeAdapter, ReattachRefused, RuntimeClass, SessionKey};
use crate::harness::session_store::{self as store, HandleState};
use crate::process::ProcfsHost;
use crate::provider_wiring::test_support::FakeProvider;

const HARNESS: &str = "quill";

/// A held shared-host session whose adapter answers `Mismatch`.
struct Rig {
    _dir: TempDir,
    daemon: Arc<AkortDaemon>,
    adapter: Arc<FakeAdapter>,
    hibernator: Hibernator,
    key: SessionKey,
}

async fn rig(label: &str, provider: Option<FakeProvider>) -> Rig {
    let dir = TempDir::new(label);
    let clock = ts::clock();
    let daemon = ts::open(&dir, clock.clone());
    let adapter = Arc::new(FakeAdapter::new(HARNESS, RuntimeClass::Multiplexed));
    let mut hibernator = Hibernator::new(
        daemon.clone(),
        Arc::new(FakeSampler::new(10.0)),
        clock,
        Arc::new(ProcfsHost),
    )
    .with_adapter(HARNESS, adapter.clone());
    if let Some(provider) = provider {
        hibernator = hibernator.with_providers(provider.registry());
    }
    let key = ts::key("a1", HARNESS, "acct");
    ts::seed_agent(&daemon, &key.agent_id, v1::AgentState::Waiting).await;
    let agent_id = key.agent_id.clone();
    store::write(&daemon, move |tx| {
        let mut row = tx.get::<v1::Agent>(&agent_id).cloned().expect("agent");
        row.thread_id = format!("thread-{agent_id}");
        tx.put(row);
        tx.internal().agents.entry(agent_id).or_default();
        Ok(())
    })
    .await
    .unwrap();
    let mut handle = ts::handle(&key, HandleState::Warm);
    handle.resume_attempt_id = Some("resume-1".into());
    handle.session_bind_token = Some("tok-1".into());
    handle.control_channel_uri = Some("fake://old-host".into());
    ts::seed(&daemon, handle).await;
    adapter.script_reattach(Err(ReattachRefused::Mismatch));
    let booted = hibernator.reconcile_on_boot().await.unwrap();
    assert!(
        booted.contains(&(key.clone(), Reconciled::RecoveryHold)),
        "{booted:?}"
    );
    adapter.script_reattach(Err(ReattachRefused::Mismatch));
    Rig {
        _dir: dir,
        daemon,
        adapter,
        hibernator,
        key,
    }
}

impl Rig {
    async fn owner_recover(&self) -> Reconciled {
        let probe = self.key.clone();
        let hold_id = store::write(&self.daemon, move |tx| {
            let hold_id = store::session_hold_id(tx, &probe).expect("hold id");
            let meta = tx.internal().agents.get_mut(&probe.agent_id).expect("meta");
            meta.owner_recovery
                .push(crate::state::OwnerRecovery { hold_id, claim: 0 });
            Ok(hold_id)
        })
        .await
        .unwrap();
        let handle = ts::get(&self.daemon, &self.key).await;
        self.hibernator
            .reconcile_held(handle, None, HeldPass::OwnerRequested { hold_id })
            .await
            .unwrap()
    }

    async fn state(&self) -> HandleState {
        ts::get(&self.daemon, &self.key).await.state
    }
}

fn retiring(outcome: Result<TerminateOutcome, PoolError>) -> FakeProvider {
    let mut provider = FakeProvider::new(HARNESS, HARNESS);
    provider.retirement = Some(outcome);
    provider
}

#[tokio::test]
async fn any_provider_with_the_hook_retires_a_mismatched_binding() {
    let provider = retiring(Ok(TerminateOutcome::Unbound));
    let retirements = provider.retirements();
    let rig = rig("retire-hook", Some(provider)).await;
    assert_eq!(retirements.load(Ordering::SeqCst), 0, "boot never retires");
    assert_eq!(rig.owner_recover().await, Reconciled::ReleasedCold);
    assert_eq!(rig.state().await, HandleState::Hibernated);
    assert_eq!(retirements.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn the_owner_claim_is_checked_before_the_hook_runs() {
    let provider = retiring(Ok(TerminateOutcome::Unbound));
    let retirements = provider.retirements();
    let rig = rig("retire-claim", Some(provider)).await;
    let handle = ts::get(&rig.daemon, &rig.key).await;
    let never_requested = OwnerClaim {
        hold_id: 1,
        epoch: 1,
        fence: handle.fence(),
        process_exit_proven: false,
        idle_boot_gone: false,
        gen_matches_attempt: true,
        binding_matches_attempt: true,
    };
    let liveness = rig
        .hibernator
        .runtime_liveness(
            rig.adapter.as_ref(),
            &handle,
            None,
            Authority::Owner(never_requested),
        )
        .await;
    assert_eq!(liveness, RuntimeLiveness::Unknown);
    assert_eq!(retirements.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_missing_registry_or_hook_refuses_with_a_reason_and_keeps_the_hold() {
    let hookless = FakeProvider::new(HARNESS, HARNESS);
    let stranger = FakeProvider::new("other", "other");
    for (label, provider, reason) in [
        ("retire-no-registry", None, "no provider registry"),
        ("retire-no-hook", Some(hookless), "is not wired"),
        ("retire-stranger", Some(stranger), "is not wired"),
    ] {
        let rig = rig(label, provider).await;
        let handle = ts::get(&rig.daemon, &rig.key).await;
        let refused = rig.hibernator.retire_mismatched(HARNESS, &handle).await;
        let refused = refused.expect_err(label).to_string();
        assert!(refused.contains(reason), "{label}: {refused}");
        assert_eq!(rig.owner_recover().await, Reconciled::RecoveryHold);
        assert_eq!(rig.state().await, HandleState::RecoveryHold, "{label}");
    }
}

#[tokio::test]
async fn a_hook_that_refuses_or_only_signals_keeps_the_hold() {
    for (label, outcome) in [
        ("retire-refused", Err(PoolError::Unsupported("fake"))),
        ("retire-signaled", Ok(TerminateOutcome::Signaled)),
    ] {
        let rig = rig(label, Some(retiring(outcome))).await;
        assert_eq!(rig.owner_recover().await, Reconciled::RecoveryHold);
        assert_eq!(rig.state().await, HandleState::RecoveryHold, "{label}");
    }
}

#[tokio::test]
async fn an_incomplete_binding_never_reaches_the_hook() {
    let provider = retiring(Ok(TerminateOutcome::Unbound));
    let retirements = provider.retirements();
    let rig = rig("retire-incomplete", Some(provider)).await;
    let mut handle = ts::get(&rig.daemon, &rig.key).await;
    handle.external_session_id = None;
    let refused = rig.hibernator.retire_mismatched(HARNESS, &handle).await;
    assert!(matches!(refused, Err(PoolError::Unverified(_))));
    assert_eq!(retirements.load(Ordering::SeqCst), 0);
}
