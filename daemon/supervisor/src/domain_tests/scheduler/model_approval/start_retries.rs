//! Every event that can end a reason to wait starts what waited, exactly once.

use akort_daemon_mission::mission::{fail_dispatched, settle_dispatched, waves};

use super::held_route::{choose_route, set_paused};
use super::parked_switch::park_gated_route_switch;
use super::queued_work::{claim, owner_meta, queue, target_of};
use super::second_blocker::{answer, close, open_browser_card, revoke};
use super::start_gate::{
    MEMBER, Reason, agent_target_of, assert_one_start, begin, host, idle_with_task, pin_account,
    set_held, started, turn_boundary,
};
use super::*;
use crate::daemon::Actor;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Event {
    Answered,
    BindingRevoked,
    Approved,
    Denied,
    AccountGreen,
    AccountActivated,
    RouteChosenAgain,
    OtherTurnEnded,
    MissionResumed,
    AgentResumed,
    MemberDone,
    MemberFailed,
    MemberStopped,
    TurnEnded,
    TurnSettled,
    SendDelivered,
    SendFailed,
    SendStale,
}

const TABLE: [(Reason, &[Event]); 8] = [
    (Reason::Question, &[Event::Answered, Event::BindingRevoked]),
    (Reason::ModelCard, &[Event::Approved, Event::Denied]),
    (
        Reason::HeldRoute,
        &[
            Event::AccountGreen,
            Event::AccountActivated,
            Event::RouteChosenAgain,
            Event::OtherTurnEnded,
        ],
    ),
    (Reason::Paused, &[Event::MissionResumed]),
    (Reason::Stopped, &[Event::AgentResumed]),
    (
        Reason::Barrier,
        &[Event::MemberDone, Event::MemberFailed, Event::MemberStopped],
    ),
    (Reason::OpenTurn, &[Event::TurnEnded, Event::TurnSettled]),
    (
        Reason::UnsettledSend,
        &[Event::SendDelivered, Event::SendFailed, Event::SendStale],
    ),
];

/// Repairs the account without telling anyone, so only the event under test can retry.
async fn repair(daemon: &AkortDaemon, account: &str, status: v1::AccountLifecycleStatus) {
    let account = account.to_owned();
    host(daemon, move |tx| {
        let mut row = tx.get::<v1::Account>(&account).cloned().expect("account");
        row.health = Some(v1::AccountHealth::Healthy as i32);
        row.status = Some(status as i32);
        tx.put(row);
        crate::storage::commit_check::expect_silent_change(tx);
        Ok(())
    })
    .await;
}

async fn member_ends(daemon: &AkortDaemon, state: AgentState) {
    host(daemon, move |tx| {
        akort_daemon_mission::mission::completion::finish(tx, MEMBER, state, None).map(drop)
    })
    .await;
}

async fn happen(daemon: &AkortDaemon, agent: &str, event: Event) {
    use v1::AccountLifecycleStatus::{AccountStatusActive, AccountStatusDraining};
    let owner = Actor::owner();
    let id = agent.to_owned();
    match event {
        Event::Answered => answer(daemon).await,
        Event::BindingRevoked => {
            let revoked = revoke(daemon).await;
            assert_eq!(rejected_with(&revoked), None, "{revoked:?}");
        }
        Event::Approved | Event::Denied => {
            let decided = decide(daemon, agent, event == Event::Approved).await;
            assert_eq!(rejected_with(&decided), None, "{decided:?}");
        }
        Event::AccountGreen => {
            let account = pin_account(daemon, agent);
            daemon.report_green(&account).await.expect("recovery");
        }
        Event::AccountActivated => {
            let account = pin_account(daemon, agent);
            repair(daemon, &account, AccountStatusDraining).await;
            let harness_id = daemon.read(|s| {
                let row = s.get::<v1::Account>(&account).expect("account");
                row.harness_key.clone()
            });
            let activate = v1::SetAccountStatusRequest {
                idempotency_key: uuid::Uuid::now_v7().to_string(),
                harness_id,
                account_id: account,
                status: Some(AccountStatusActive as i32),
                drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
            };
            let active = daemon.submit(&owner, activate).await.expect("activate");
            assert_eq!(rejected_with(&active), None, "{active:?}");
        }
        Event::RouteChosenAgain => {
            let pin = daemon.read(|s| s.get::<v1::Pin>(agent).cloned().expect("pin"));
            repair(daemon, &pin.account_key, AccountStatusActive).await;
            let choose = v1::SetAgentRouteRequest {
                meta: owner_meta(target_of(daemon, agent), 0),
                agent_id: id,
                target_route: pin.route,
                context_policy: Some(ContextPolicy::Keep as i32),
                apply_timing: Some(RouteApplyTiming::Immediate as i32),
                expected_generation: pin.generation,
                target_account_key: Some(pin.account_key),
            };
            let chosen = daemon.submit(&owner, choose).await.expect("choose");
            assert_eq!(rejected_with(&chosen), None, "{chosen:?}");
        }
        Event::OtherTurnEnded => {
            let account = pin_account(daemon, agent);
            repair(daemon, &account, AccountStatusActive).await;
            host(daemon, move |tx| {
                let mut other = tx.get::<v1::Pin>(&id).cloned().expect("pin");
                other.agent_id = ids::AGENT_QUALITY.into();
                other.r#ref = Some(tx.make_ref("pins", ids::AGENT_QUALITY, other.generation));
                tx.put(other);
                waves::on_turn_settled(tx, ids::AGENT_QUALITY)
            })
            .await;
        }
        Event::MissionResumed => set_paused(daemon, false).await,
        Event::AgentResumed => {
            let resume = v1::ResumeAgentRequest {
                meta: owner_meta(agent_target_of(agent), 0),
                ..Default::default()
            };
            let resumed = daemon.submit(&owner, resume).await.expect("resume");
            assert_eq!(rejected_with(&resumed), None, "{resumed:?}");
        }
        Event::MemberDone => member_ends(daemon, AgentState::Done).await,
        Event::MemberFailed => member_ends(daemon, AgentState::Failed).await,
        Event::MemberStopped => member_ends(daemon, AgentState::Stopped).await,
        Event::TurnEnded => turn_boundary(daemon, agent).await.expect("turn ends"),
        Event::TurnSettled => {
            let (turn, pin) = daemon.active_turn(agent).expect("turn");
            let generation = daemon.active_turn_generation(agent).expect("generation");
            daemon
                .settle_turn(agent, &turn, generation, pin)
                .await
                .expect("settle");
        }
        Event::SendDelivered => {
            let (_, item, _) = claim(daemon, agent).await;
            let settlement = item.settlement();
            host(daemon, move |tx| settle_dispatched(tx, settlement, None)).await;
            assert_eq!(started(daemon, agent), 0, "its turn is open now");
            turn_boundary(daemon, agent).await.expect("turn ends");
        }
        Event::SendFailed => {
            let (_, item, _) = claim(daemon, agent).await;
            let settlement = item.settlement();
            host(daemon, move |tx| {
                fail_dispatched(tx, settlement, "refused".into(), None)
            })
            .await;
        }
        Event::SendStale => {
            let (_, item, _) = claim(daemon, agent).await;
            let settlement = item.settlement();
            host(daemon, move |tx| {
                let meta = tx.internal().agents.get_mut(&id).expect("meta");
                meta.turn_generation += 1;
                settle_dispatched(tx, settlement, None)
            })
            .await;
        }
    }
}

/// Puts `reason` in the way of an idle agent's queued task.
async fn wait_for(daemon: &AkortDaemon, agent: &str, reason: Reason, event: Event) {
    if reason == Reason::UnsettledSend {
        // A real message ahead of the task, not a bare outbox row.
        set_held_and_wake(daemon, agent).await;
        super::held_route::queue_message(daemon, agent).await;
        assert_eq!(started(daemon, agent), 1);
        return;
    }
    match event {
        Event::BindingRevoked => open_browser_card(daemon, agent).await,
        _ => begin(daemon, agent, reason).await,
    }
    set_held(daemon, agent, false).await;
    assert_eq!(started(daemon, agent), 0, "{reason:?}");
}

async fn set_held_and_wake(daemon: &AkortDaemon, agent: &str) {
    let id = queue(daemon, agent)[0].0.id.clone();
    let agent = agent.to_owned();
    host(daemon, move |tx| {
        let mut item = tx.get::<v1::QueueItem>(&id).cloned().expect("item");
        item.held = false;
        tx.put(item);
        waves::wake_if_idle(tx, &agent)
    })
    .await;
}

#[tokio::test]
async fn every_event_that_ends_a_reason_starts_the_waiting_task_once() {
    for (reason, events) in TABLE {
        for &event in events {
            let what = format!("{reason:?} ended by {event:?}");
            let (daemon, dir) = seeded_daemon("start-retry");
            let agent = idle_with_task(&daemon).await;
            wait_for(&daemon, &agent, reason, event).await;
            happen(&daemon, &agent, event).await;
            assert_one_start(&daemon, &agent, &what).await;
            close(daemon, &dir);
        }
    }
}

/// An idle agent whose approved switch is held by its account, with a message waiting for it.
async fn held_switch(daemon: &AkortDaemon) -> (String, v1::Pin) {
    let (agent, pin, _) = park_gated_route_switch(daemon).await;
    super::held_route::queue_message(daemon, &agent).await;
    let account = pin.account_key.clone();
    host(daemon, move |tx| {
        let mut row = tx.get::<v1::Account>(&account).cloned().expect("account");
        row.health = Some(v1::AccountHealth::Unhealthy as i32);
        tx.put(row);
        Ok(())
    })
    .await;
    decide(daemon, &agent, true).await;
    assert_eq!(started(daemon, &agent), 0);
    let active = v1::AccountLifecycleStatus::AccountStatusActive;
    repair(daemon, &pin.account_key, active).await;
    (agent, pin)
}

#[tokio::test]
async fn staying_on_the_current_pin_drops_a_held_switch_and_starts_the_queue() {
    let (daemon, dir) = seeded_daemon("stay-on-pin");
    let (agent, pin) = held_switch(&daemon).await;
    let stay = v1::SetAgentRouteRequest {
        meta: owner_meta(target_of(&daemon, &agent), 0),
        agent_id: agent.clone(),
        target_route: pin.route.clone(),
        context_policy: Some(ContextPolicy::Keep as i32),
        apply_timing: Some(RouteApplyTiming::Immediate as i32),
        expected_generation: pin.generation,
        target_account_key: Some(pin.account_key.clone()),
    };
    let stayed = daemon.submit(&Actor::owner(), stay).await.expect("stay");
    assert_eq!(rejected_with(&stayed), None, "{stayed:?}");
    assert_eq!(
        daemon.read(|s| s.get::<v1::Pin>(&agent).cloned()),
        Some(pin)
    );
    assert_one_start(&daemon, &agent, "stayed on the pin").await;
    close(daemon, &dir);
}

#[tokio::test]
async fn a_denied_spawn_without_a_route_starts_once_the_owner_picks_one() {
    let (daemon, dir) = seeded_daemon("no-route-chosen");
    put_implementer_primary(&daemon, SCARCE_MODEL).await;
    let agent = spawn_implementer(&daemon, Some("denied task")).await;
    decide(&daemon, &agent, false).await;
    assert_eq!(started(&daemon, &agent), 0);
    daemon
        .report_green(ids::ACCOUNT_CLAUDE_MAX)
        .await
        .expect("green");
    assert_eq!(started(&daemon, &agent), 0, "never routed behind the owner");
    let again = choose_route(&daemon, &agent).await;
    assert_eq!(rejected_with(&again), None, "{again:?}");
    let decided = decide(&daemon, &agent, true).await;
    assert_eq!(rejected_with(&decided), None, "{decided:?}");
    assert_one_start(&daemon, &agent, "the owner's own route").await;
    close(daemon, &dir);
}
