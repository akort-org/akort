//! A message whose outcome is unknown is held, and an account that gets room again goes to whoever waits for it.

use akort_daemon_mission::mission::{ClaimSettlement, fail_dispatched, settle_dispatched};
use akort_daemon_mission::turns::clear_attempt_in_tx;

use super::queue_effects::{messages, send_mode, waiting_text};
use super::queued_work::{claim, owner_meta, queue};
use super::second_blocker::close;
use super::start_gate::{Reason, agent_target_of, end, host, started};
use super::*;
use crate::daemon::Actor;
use crate::state::{ActiveAttempt, AgentMeta, AttemptKey, AttemptKind, AttemptPhase};

mod ended_attempt;

fn attempt(s: &ClaimSettlement, agent: &str, daemon: &AkortDaemon) -> ActiveAttempt {
    daemon.read(|state| {
        let pin = state.get::<v1::Pin>(agent).expect("pin");
        let (_, turn_id) = s.started_turn.clone().expect("a Send");
        ActiveAttempt {
            intent_key: s.intent_key.clone(),
            turn_id,
            turn_generation: state.internal.agents[agent].turn_generation + 1,
            kind: AttemptKind::Send,
            key: AttemptKey {
                harness_key: "claude".into(),
                provider_key: "claude".into(),
                account_key: pin.account_key.clone(),
            },
            session_gen: 1,
            session_bind_token: "bind".into(),
            pin_generation: pin.generation,
            phase: AttemptPhase::Reserved,
        }
    })
}

/// Reserves the claim's delivery the way `reserve_delivery` records it: a stamp on its row and the open attempt.
async fn reserve(daemon: &AkortDaemon, agent: &str, s: &ClaimSettlement) {
    let open = attempt(s, agent, daemon);
    let id = agent.to_owned();
    host(daemon, move |tx| {
        let sql = "UPDATE outbox SET payload = CAST(json_set(payload, '$.reserved_claim', claim_generation) AS BLOB)
                   WHERE intent_key = ?1";
        let stamped = tx.sql.execute(sql, [&open.intent_key]);
        assert_eq!(stamped.map_err(|_| issue(IssueCode::Unsupported))?, 1);
        tx.internal().agents.get_mut(&id).expect("meta").active_attempt = Some(open);
        Ok(())
    })
    .await;
}

async fn fail(daemon: &AkortDaemon, s: ClaimSettlement) {
    let failed = host(daemon, move |tx| {
        fail_dispatched(tx, s, "refused".into(), None)
    })
    .await;
    assert!(failed);
}

#[tokio::test]
async fn a_message_of_unknown_outcome_stays_in_the_thread_and_comes_back_held() {
    for stopped in [true, false] {
        let (daemon, dir) = seeded_daemon("unknown-outcome");
        let agent = waiting_text(&daemon, true).await;
        end(&daemon, &agent, Reason::OpenTurn).await;
        let (_, item, _) = claim(&daemon, &agent).await;
        let settlement = item.settlement();
        reserve(&daemon, &agent, &settlement).await;
        if stopped {
            let stop = v1::StopAgentRequest {
                meta: owner_meta(agent_target_of(&agent), 0),
                ..Default::default()
            };
            let done = daemon.submit(&Actor::owner(), stop).await.expect("stop");
            assert_eq!(rejected_with(&done), None, "{done:?}");
        } else {
            // The runner got an answer it cannot use: the reservation was never released.
            fail(&daemon, settlement).await;
        }
        assert_eq!(messages(&daemon, &agent).await, 1, "stopped={stopped}");
        let (_, held, claimed) = queue(&daemon, &agent)[0].clone();
        assert_eq!((held, claimed), (true, false), "stopped={stopped}");
        close(daemon, &dir);
    }
}

#[tokio::test]
async fn an_accepted_message_whose_turn_moved_on_stays_in_the_thread() {
    let (daemon, dir) = seeded_daemon("accepted-stale");
    let agent = waiting_text(&daemon, false).await;
    end(&daemon, &agent, Reason::OpenTurn).await;
    let (_, item, _) = claim(&daemon, &agent).await;
    let (id, settlement) = (agent.clone(), item.settlement());
    host(&daemon, move |tx| {
        tx.internal()
            .agents
            .get_mut(&id)
            .expect("meta")
            .turn_generation += 1;
        settle_dispatched(tx, settlement, None)
    })
    .await;
    assert_eq!(messages(&daemon, &agent).await, 1);
    assert!(queue(&daemon, &agent)[0].1, "held: the provider has it");
    close(daemon, &dir);
}

const WAITER: &str = "agent-waiter";

/// `agent`'s message is claimed on the only account anyone can use, which takes one launch at a time; another thread
/// without a pin has a message waiting for that account.
async fn two_threads_one_account(daemon: &AkortDaemon) -> (String, ClaimSettlement) {
    let agent = waiting_text(daemon, false).await;
    end(daemon, &agent, Reason::OpenTurn).await;
    let id = agent.clone();
    host(daemon, move |tx| {
        let only = tx.get::<v1::Pin>(&id).expect("pin").account_key.clone();
        let accounts: Vec<v1::Account> = tx.rows::<v1::Account>().values().cloned().collect();
        for mut account in accounts {
            let mine = ref_id(&account.r#ref) == only;
            account.health = Some(match mine {
                true => v1::AccountHealth::Healthy as i32,
                false => v1::AccountHealth::Unhealthy as i32,
            });
            (account.slots_used, account.slots_total) = (None, None);
            tx.put(account);
        }
        for (other, meta) in &mut tx.internal().agents {
            if *other != id {
                meta.turn_settled = true;
                meta.active_attempt = None;
            }
        }
        let meta = tx.internal().accounts.get_mut(&only).expect("account");
        (meta.aimd_window, meta.aimd_capacity) = (1, 1);
        let mut waiter = tx.get::<v1::Agent>(&id).cloned().expect("agent");
        waiter.r#ref = Some(tx.make_ref("agents", WAITER, 1));
        waiter.thread_id = "thread-waiter".into();
        waiter.role_key = "coordinator".into();
        waiter.state = Some(AgentState::Waiting as i32);
        waiter.pin_ref = None;
        waiter.wave_id = None;
        tx.put(waiter);
        tx.internal().agents.insert(
            WAITER.into(),
            AgentMeta {
                mission_id: ids::MISSION_LIVE.into(),
                turn_id: "turn-waiter-0".into(),
                turn_settled: true,
                ..Default::default()
            },
        );
        Ok(())
    })
    .await;
    let queued = send_mode(daemon, WAITER, Some(v1::SendDeliveryMode::Queue)).await;
    assert_eq!(rejected_with(&queued), None, "{queued:?}");
    assert!(queued.issue.is_some(), "no room yet: {queued:?}");
    assert_eq!(started(daemon, WAITER), 0);
    let (_, item, _) = claim(daemon, &agent).await;
    (agent, item.settlement())
}

#[tokio::test]
async fn a_launch_that_fails_gives_its_account_to_the_thread_that_waits_for_it() {
    let (daemon, dir) = seeded_daemon("account-after-failure");
    let (_, settlement) = two_threads_one_account(&daemon).await;
    fail(&daemon, settlement).await;
    assert_eq!(started(&daemon, WAITER), 1);
    close(daemon, &dir);
}

#[tokio::test]
async fn a_stopped_agent_gives_its_account_to_the_thread_that_waits_for_it() {
    let (daemon, dir) = seeded_daemon("account-after-stop");
    let (agent, _) = two_threads_one_account(&daemon).await;
    let stop = v1::StopAgentRequest {
        meta: owner_meta(agent_target_of(&agent), 0),
        ..Default::default()
    };
    let stopped = daemon.submit(&Actor::owner(), stop).await.expect("stop");
    assert_eq!(rejected_with(&stopped), None, "{stopped:?}");
    assert_eq!(started(&daemon, WAITER), 1);
    close(daemon, &dir);
}

#[tokio::test]
async fn an_ended_turn_gives_its_account_away_once_its_attempt_is_cleared() {
    let (daemon, dir) = seeded_daemon("account-after-turn");
    let (agent, settlement) = two_threads_one_account(&daemon).await;
    reserve(&daemon, &agent, &settlement).await;
    let key = settlement.intent_key.clone();
    host(&daemon, move |tx| settle_dispatched(tx, settlement, None)).await;
    let (turn, pin) = daemon.active_turn(&agent).expect("turn");
    let generation = daemon.active_turn_generation(&agent).expect("generation");
    daemon
        .settle_turn(&agent, &turn, generation, pin)
        .await
        .expect("settle");
    assert_eq!(started(&daemon, WAITER), 0, "the attempt still holds it");
    let id = agent.clone();
    let cleared = host(&daemon, move |tx| {
        Ok(clear_attempt_in_tx(tx, &id, |open| open.intent_key == key))
    })
    .await;
    assert!(cleared.is_some());
    assert_eq!(started(&daemon, WAITER), 1);
    close(daemon, &dir);
}

#[tokio::test]
async fn an_agent_moved_to_another_account_leaves_room_on_the_old_one() {
    let (daemon, dir) = seeded_daemon("account-after-move");
    let (agent, _) = two_threads_one_account(&daemon).await;
    let id = agent.clone();
    host(&daemon, move |tx| {
        let pin = tx.get::<v1::Pin>(&id).cloned().expect("pin");
        let accounts = tx.rows::<v1::Account>().iter();
        let elsewhere = accounts
            .map(|(key, _)| key.clone())
            .find(|key| *key != pin.account_key)
            .expect("another account");
        let route = pin.route.expect("route");
        let kind = RouteEventKind::ManualSwitch;
        install_pin(tx, &id, route, &elsewhere, kind, None, "test_move").map(drop)
    })
    .await;
    assert_eq!(started(&daemon, WAITER), 1);
    close(daemon, &dir);
}
