//! An account runs out of quota during a turn: the provider's signal, and where the agents of that account go on.

use std::path::Path;
use std::sync::Arc;

use akort_daemon_harness::outage::HealthBridge;
use akort_daemon_harness::settle::{FanOut, Settled, SettlementBridge, TurnLedger};
use akort_daemon_kernel::session::{ProviderSignal, QuotaWindowKind, RuntimeClass};
use akort_daemon_kernel::state::{ActiveAttempt, AttemptPhase, CheckoutState};
use akort_proto::v1::{self, AccountLifecycleStatus, AgentState};
use akort_providers::pool::{TurnAttempt, TurnObserver, TurnOutcome};

use super::Member;
use super::rig::Rig;
use crate::common::{local, meta};

/// Part of what an agent is told when it goes on under another account.
pub const MOVED: &str = "has no quota left. You now run on account";
/// The account of [`add_first_choice_account`].
pub const FIRST_CHOICE: &str = "src-first-choice";

/// The account the agent is pinned to.
pub fn account(rig: &Rig, member: &Member) -> String {
    let pin = rig
        .daemon()
        .read(|state| state.get::<v1::Pin>(&member.agent).cloned());
    pin.expect("a pinned agent").account_key
}

/// The account whose session has the agent's open turn.
pub fn account_of_turn(rig: &Rig, member: &Member) -> String {
    let attempt = rig.meta_of(&member.agent).active_attempt;
    attempt.expect("an open turn").key.account_key
}

/// Adds a Claude account that every agent spawned from now on gets first; the seeded ones have priority 100 and 101.
pub async fn add_first_choice_account(rig: &Rig) {
    let homes = rig.repo.dir().join("state/accounts/claude");
    let home = homes.join(FIRST_CHOICE);
    rig.submit(v1::AddAccountSourceRequest {
        meta: meta(local(), 0),
        source: Some(v1::AccountSource {
            r#ref: Some(v1::Ref {
                kind: "account_sources".to_owned(),
                id: FIRST_CHOICE.to_owned(),
                ..Default::default()
            }),
            kind: Some(v1::AccountSourceKind::Local as i32),
            harness_key: "claude".to_owned(),
            label: "First choice".to_owned(),
            priority: 1,
            enabled: true,
            upstream_identity: "up-first-choice".to_owned(),
            refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
            home_path: Some(home.to_str().expect("utf8").to_owned()),
            generation: 1,
            ..Default::default()
        }),
        ..Default::default()
    })
    .await;
}

/// The agent's open turn, once the daemon has recorded that the provider took it.
pub async fn accepted_turn(rig: &Rig, member: &Member) -> ActiveAttempt {
    let agent = &member.agent;
    rig.until(&format!("an accepted turn of {agent}"), |daemon| {
        daemon.read(|state| {
            let active = state.internal.agents.get(agent)?.active_attempt.clone()?;
            matches!(active.phase, AttemptPhase::Accepted { .. }).then_some(active)
        })
    })
    .await
}

/// Ends the agent's accepted turn as an adapter does when the provider answers 429: the error, then the failed turn.
pub async fn run_out(rig: &Rig, member: &Member) {
    let agent = &member.agent;
    let active = accepted_turn(rig, member).await;
    let attempt = TurnAttempt {
        intent_key: active.intent_key,
        turn_id: active.turn_id,
        turn_generation: active.turn_generation,
    };
    // The rig keeps its ledger to itself, so akortd's settlement and health observers stand on a second one.
    let ledger = Arc::new(TurnLedger::manual(rig.daemon().clone()));
    let observer = FanOut(vec![
        Arc::new(SettlementBridge::new(ledger.clone())),
        Arc::new(HealthBridge::new(ledger.clone())),
    ]);
    ledger.expect(agent, &attempt, active.pin_generation);
    ledger.started(&attempt.intent_key).await;

    let signal = ProviderSignal {
        http_status: Some(429),
        quota_window: Some(QuotaWindowKind::FiveHour),
        resets_at: Some(rig.daemon().now() + chrono::Duration::hours(5)),
        reason_code: "quota".to_owned(),
        ..Default::default()
    };
    observer.on_provider_error(agent, &attempt, signal).await;
    let failed = TurnOutcome::Failed("HTTP 429".to_owned());
    observer.on_turn_settled(agent, &attempt, failed).await;

    let closed = ledger.tick().await.terminals;
    let expected = vec![(attempt.intent_key, Settled::OutageClosed)];
    assert_eq!(closed, expected, "the quota signal of {agent}");
}

fn assert_exhausted(rig: &Rig, account: &str) {
    let row = rig
        .daemon()
        .read(|state| state.get::<v1::Account>(account).cloned());
    let status = row.expect("account row").status;
    let cooldown = AccountLifecycleStatus::AccountStatusCooldown as i32;
    assert_eq!(status, Some(cooldown), "{account}");
}

#[tokio::test]
async fn e1_an_agent_goes_on_under_another_account_in_the_same_worktree() {
    let rig = Rig::new(RuntimeClass::PerSessionSubprocess).await;
    let root = rig.isolated_mission("QUOTA-GOAL").await;
    rig.end_turn(&root.agent, "planned").await;
    add_first_choice_account(&rig).await;
    let child = rig.spawn(&root, "implementer", "QUOTA-TASK").await;
    rig.turn(&child, "QUOTA-TASK").await;
    assert_eq!(account_of_turn(&rig, &child), FIRST_CHOICE);
    let before = rig.assert_checkout(&child, CheckoutState::Ready);
    rig.write(&child, "draft.txt", "not committed yet\n");

    run_out(&rig, &child).await;
    let next = rig.turn(&child, MOVED).await;

    assert_exhausted(&rig, FIRST_CHOICE);
    assert_ne!(account(&rig, &child), FIRST_CHOICE);
    assert!(!next.text.contains("QUOTA-TASK"), "{}", next.text);
    assert_eq!(rig.checkout(&child), before);
    let launches = rig.launches(&child);
    assert_eq!(launches.len(), 2, "one session for each account");
    for launch in &launches {
        assert_eq!(launch.cwd, Path::new(&before.cwd));
    }
    let draft = std::fs::read_to_string(launches[1].cwd.join("draft.txt")).expect("read");
    assert_eq!(draft, "not committed yet\n");

    rig.end_turn(&child.agent, "QUOTA-RESULT").await;
    rig.state(&child, AgentState::Done).await;
    rig.turn(&root, "QUOTA-RESULT").await;
    rig.work_off(&root.mission).await;
    assert_eq!(rig.times_told(&child, "QUOTA-TASK"), 1);
    assert_eq!(rig.times_told(&child, MOVED), 1);
    assert_eq!(rig.times_told(&root, "QUOTA-RESULT"), 1);
    rig.assert_project_untouched();
}

#[tokio::test]
#[ignore = "production gap: idle agents pinned to an exhausted account do not move to a free one"]
async fn idle_agents_of_an_exhausted_account_go_on_under_a_free_one() {
    let rig = Rig::new(RuntimeClass::PerSessionSubprocess).await;
    let root = rig.isolated_mission("SHARED-GOAL").await;
    rig.end_turn(&root.agent, "planned").await;
    let idle = rig.spawn(&root, "implementer", "SHARED-FIRST").await;
    rig.end_turn(&idle.agent, "SHARED-FIRST-RESULT").await;
    rig.state(&idle, AgentState::Done).await;
    rig.turn(&root, "SHARED-FIRST-RESULT").await;
    rig.end_turn(&root.agent, "noted").await;
    let busy = rig.spawn(&root, "implementer", "SHARED-SECOND").await;
    rig.turn(&busy, "SHARED-SECOND").await;
    let shared = account(&rig, &busy);
    for member in [&root, &idle] {
        assert_eq!(account(&rig, member), shared, "all on one account");
    }

    run_out(&rig, &busy).await;
    rig.turn(&busy, MOVED).await;
    assert_exhausted(&rig, &shared);

    // A person's message to an idle child.
    rig.send(&idle, "SHARED-MESSAGE").await;
    rig.turn(&idle, "SHARED-MESSAGE").await;
    assert_ne!(account_of_turn(&rig, &idle), shared);
    rig.end_turn(&idle.agent, "SHARED-MESSAGE-RESULT").await;
    rig.state(&idle, AgentState::Done).await;

    // The daemon's own notice to the idle root.
    rig.turn(&root, "SHARED-MESSAGE-RESULT").await;
    assert_ne!(account_of_turn(&rig, &root), shared);
    rig.work_off(&root.mission).await;
    assert_eq!(rig.times_told(&idle, "SHARED-MESSAGE"), 1);
    assert_eq!(rig.times_told(&root, "SHARED-MESSAGE-RESULT"), 1);
    rig.assert_project_untouched();
}
