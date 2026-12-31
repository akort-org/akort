//! What the health bridge does with a rejected login and with a quota that ends mid-turn.

use super::*;
use crate::domain_tests::outage::{OutageRig, attempt_of, quota_signal};
use crate::pool::TurnOutcome;
use crate::settle::Settled;

fn account_of(rig: &OutageRig, agent: &str) -> String {
    rig.daemon
        .read(|state| state.tables.pins[agent].account_key.clone())
}

fn wakes(rig: &OutageRig, agent: &str) -> usize {
    rig.meta(agent)
        .system_inbox
        .iter()
        .filter(|wake| wake.key.starts_with("rollover-resumed:"))
        .count()
}

/// The provider reports `signal` in the middle of the agent's accepted turn, which then fails.
async fn fails_with(rig: &OutageRig, agent: &str, signal: ProviderSignal) {
    let ledger = Arc::new(TurnLedger::manual(rig.daemon.clone()));
    let bridge = HealthBridge::new(ledger.clone());
    let attempt = attempt_of(agent);
    let pin = rig.daemon.read(|state| state.tables.pins[agent].generation);
    ledger.expect(agent, &attempt, pin);
    ledger.started(&attempt.intent_key).await;
    bridge.on_provider_error(agent, &attempt, signal).await;
    ledger.settled(agent, &attempt, TurnOutcome::Failed("provider".into()));
    assert_eq!(
        ledger.tick().await.terminals,
        [(attempt.intent_key, Settled::OutageClosed)]
    );
}

#[tokio::test]
async fn t13_a_quota_that_ends_mid_turn_moves_the_agent_and_resumes_it_once() {
    let rig = OutageRig::new("bridge-quota", 1).await;
    let agent = rig.agents[0].clone();
    let reset = rig.daemon.now() + chrono::Duration::hours(1);
    fails_with(&rig, &agent, quota_signal(reset)).await;
    assert_ne!(account_of(&rig, &agent), rig.account);
    assert_eq!(wakes(&rig, &agent), 1);
    assert!(rig.meta(&agent).hold.is_none());
}

#[tokio::test]
async fn t14_a_401_marks_the_account_and_fails_over() {
    let rig = OutageRig::new("bridge-login", 1).await;
    let agent = rig.agents[0].clone();
    let rejected = ProviderSignal {
        http_status: Some(401),
        ..Default::default()
    };
    fails_with(&rig, &agent, rejected).await;
    assert!(rig.account_row().sign_in_required.is_some());
    assert_ne!(account_of(&rig, &agent), rig.account);
    assert_eq!(wakes(&rig, &agent), 1);
}
