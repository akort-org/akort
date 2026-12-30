use super::held_route::set_paused;
use super::parked_switch::park_gated_route_switch;
use super::queued_work::{claim, owner_meta, park_on_card, queue, request_round, steer, target_of};
use super::second_blocker::{
    ASK, answer, answer_card, assert_ran_once, close, env_target, is_parked, open_question, parked,
};
use super::*;
use crate::daemon::Actor;
use crate::mission::{IntentClaim, claim_intent, revalidate_for_dispatch, waves};
use crate::scheduler::test_support::on_route_landed;

pub(super) const WAVE: &str = "wave-gate";
pub(super) const MEMBER: &str = "agent-wave-member";
const PROBE_SEND: &str = "send:probe";

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Reason {
    Question,
    ModelCard,
    HeldRoute,
    Paused,
    Stopped,
    Barrier,
    OpenTurn,
    UnsettledSend,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Entry {
    TurnEndHook,
    TurnBoundary,
    EditQueue,
    QueueSend,
    SteerNow,
    SafeRestart,
    RouteLanded,
    SystemWake,
    OtherRequestClosed,
}

const ENTRIES: [Entry; 9] = [
    Entry::TurnEndHook,
    Entry::TurnBoundary,
    Entry::EditQueue,
    Entry::QueueSend,
    Entry::SteerNow,
    Entry::SafeRestart,
    Entry::RouteLanded,
    Entry::SystemWake,
    Entry::OtherRequestClosed,
];

pub(super) async fn host<T: Send + 'static>(
    daemon: &AkortDaemon,
    body: impl FnOnce(&mut Tx) -> Result<T, crate::error::Rejection> + Send + 'static,
) -> T {
    let done = daemon.host(body).await.expect("host");
    done.expect("host tx")
}

/// An idle pinned reviewer whose one queued task is held, so nothing may start yet.
pub(super) async fn idle_with_task(daemon: &AkortDaemon) -> String {
    let agent = request_round(daemon, "sha-1").await;
    let target = agent.clone();
    let id = queue(daemon, &agent)[0].0.id.clone();
    host(daemon, move |tx| {
        let mut item = tx.get::<v1::QueueItem>(&id).cloned().expect("item");
        item.held = true;
        tx.put(item);
        let meta = tx.internal().agents.get_mut(&target).expect("meta");
        meta.turn_settled = true;
        meta.turn_generation = meta.turn_generation.max(1);
        Ok(())
    })
    .await;
    agent
}

/// Writes the first item's hold directly, so only the entry under test can start it.
pub(super) async fn set_held(daemon: &AkortDaemon, agent: &str, held: bool) {
    let id = queue(daemon, agent)[0].0.id.clone();
    host(daemon, move |tx| {
        let mut item = tx.get::<v1::QueueItem>(&id).cloned().expect("item");
        item.held = held;
        tx.put(item);
        Ok(())
    })
    .await;
}

pub(super) fn pin_account(daemon: &AkortDaemon, agent: &str) -> String {
    daemon.read(|s| {
        let pin = s.get::<v1::Pin>(agent).expect("pin");
        pin.account_key.clone()
    })
}

pub(super) fn agent_target_of(agent: &str) -> v1::Target {
    v1::Target {
        entity_id: Some(agent.to_owned()),
        ..env_target()
    }
}

pub(super) async fn begin(daemon: &AkortDaemon, agent: &str, reason: Reason) {
    let id = agent.to_owned();
    match reason {
        Reason::Question => open_question(daemon, agent).await,
        Reason::ModelCard => park_on_card(daemon, agent).await,
        Reason::HeldRoute => {
            park_on_card(daemon, agent).await;
            let account = pin_account(daemon, agent);
            host(daemon, move |tx| {
                let mut row = tx.get::<v1::Account>(&account).cloned().expect("account");
                row.health = Some(v1::AccountHealth::Unhealthy as i32);
                tx.put(row);
                Ok(())
            })
            .await;
            decide(daemon, agent, true).await;
            assert!(is_parked(daemon, agent));
        }
        Reason::Paused => set_paused(daemon, true).await,
        Reason::Stopped => {
            let stop = v1::StopAgentRequest {
                meta: owner_meta(agent_target_of(agent), 0),
                ..Default::default()
            };
            let stopped = daemon.submit(&Actor::owner(), stop).await.expect("stop");
            assert_eq!(rejected_with(&stopped), None, "{stopped:?}");
        }
        Reason::Barrier => {
            host(daemon, move |tx| {
                let mut member = tx
                    .get::<v1::Agent>(ids::AGENT_QUALITY)
                    .cloned()
                    .expect("agent");
                member.r#ref = Some(tx.make_ref("agents", MEMBER, 1));
                member.thread_id = "thread-wave-member".into();
                member.wave_id = Some(WAVE.into());
                member.state = Some(AgentState::Running as i32);
                tx.put(member);
                tx.put(v1::Wave {
                    r#ref: Some(tx.make_ref("waves", WAVE, 1)),
                    parent_id: id,
                    generation: 1,
                    required_count: 1,
                    sealed: true,
                    ..Default::default()
                });
                Ok(())
            })
            .await;
        }
        Reason::OpenTurn => {
            host(daemon, move |tx| {
                let meta = tx.internal().agents.get_mut(&id).expect("meta");
                meta.turn_settled = false;
                Ok(())
            })
            .await;
        }
        Reason::UnsettledSend => {
            host(daemon, move |tx| {
                tx.enqueue(PROBE_SEND, "send_agent", ("agents", &id), Vec::new());
                Ok(())
            })
            .await;
        }
    }
}

/// Ends `reason` the way it ends for real, which is the event that has to retry the queue.
pub(super) async fn end(daemon: &AkortDaemon, agent: &str, reason: Reason) {
    let id = agent.to_owned();
    match reason {
        Reason::Question => answer(daemon).await,
        Reason::ModelCard => {
            let decided = decide(daemon, agent, true).await;
            assert_eq!(rejected_with(&decided), None, "{decided:?}");
        }
        Reason::HeldRoute => {
            let account = pin_account(daemon, agent);
            daemon.report_green(&account).await.expect("recovery");
        }
        Reason::Paused => set_paused(daemon, false).await,
        Reason::Stopped => {
            let resume = v1::ResumeAgentRequest {
                meta: owner_meta(agent_target_of(agent), 0),
                ..Default::default()
            };
            let resumed = daemon.submit(&Actor::owner(), resume).await;
            let resumed = resumed.expect("resume");
            assert_eq!(rejected_with(&resumed), None, "{resumed:?}");
        }
        Reason::Barrier => {
            host(daemon, |tx| {
                crate::mission::set_agent_state(tx, MEMBER, AgentState::Done).map(drop)
            })
            .await;
        }
        Reason::OpenTurn => turn_boundary(daemon, agent).await.expect("turn ends"),
        Reason::UnsettledSend => {
            host(daemon, move |tx| {
                let sql = "UPDATE outbox SET state = 'done' WHERE intent_key = ?1";
                let done = tx.sql.execute(sql, [PROBE_SEND]);
                assert_eq!(done.map_err(|_| issue(IssueCode::Unsupported))?, 1);
                waves::on_turn_settled(tx, &id)
            })
            .await;
        }
    }
}

pub(super) async fn turn_boundary(daemon: &AkortDaemon, agent: &str) -> Result<(), String> {
    let (turn, pin) = daemon.active_turn(agent).ok_or("no pinned turn")?;
    let generation = daemon.active_turn_generation(agent).ok_or("no turn")?;
    let ended = daemon.turn_boundary(agent, &turn, generation, pin).await;
    ended.map(drop).map_err(|status| status.to_string())
}

/// Fires `entry`; whether the request itself is refused is not the point, only that nothing starts.
async fn fire(daemon: &AkortDaemon, agent: &str, entry: Entry) {
    let id = agent.to_owned();
    let owner = Actor::owner();
    let item = queue(daemon, agent)[0].0.clone();
    match entry {
        Entry::TurnEndHook => host(daemon, move |tx| waves::on_turn_settled(tx, &id)).await,
        Entry::TurnBoundary => drop(turn_boundary(daemon, agent).await),
        Entry::RouteLanded => host(daemon, move |tx| on_route_landed(tx, &id)).await,
        Entry::SystemWake => {
            host(daemon, move |tx| {
                waves::enqueue_system_wake(tx, &id, "probe", "probe".into(), None)
            })
            .await;
        }
        Entry::EditQueue => {
            let target = v1::Target {
                entity_id: Some(item.id.clone()),
                ..target_of(daemon, agent)
            };
            let edit = v1::EditQueueRequest {
                meta: owner_meta(target, item.revision),
                item_id: item.id,
                edit: Some(v1::edit_queue_request::Edit::SetHeld(false)),
                ..Default::default()
            };
            daemon.submit(&owner, edit).await.expect("edit");
        }
        Entry::QueueSend => {
            let body = stage_task(target_of(daemon, agent), "another message");
            let staged = daemon.submit(&owner, body).await.expect("stage");
            let send = v1::SendRequest {
                meta: owner_meta(target_of(daemon, agent), 0),
                message_ref: staged.result,
                delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
                ..Default::default()
            };
            daemon.submit(&owner, send).await.expect("send");
        }
        Entry::SteerNow | Entry::SafeRestart => {
            let method = match entry {
                Entry::SteerNow => v1::SteerMethod::SendNow,
                _ => v1::SteerMethod::SafeRestart,
            };
            let steered = steer(daemon, agent, method, Ok(&item.id)).await;
            assert!(rejected_with(&steered).is_some(), "{steered:?}");
        }
        Entry::OtherRequestClosed => {
            host(daemon, move |tx| {
                tx.put(v1::OwnerRequest {
                    r#ref: Some(tx.make_ref("requests", "aside", 1)),
                    source_id: id,
                    blocking: false,
                    body: Some(v1::owner_request::Body::Escalation(Default::default())),
                    ..Default::default()
                });
                Ok(())
            })
            .await;
            let closed = answer_card(daemon, "aside").await;
            assert_eq!(rejected_with(&closed), None, "{closed:?}");
        }
    }
}

pub(super) fn started(daemon: &AkortDaemon, agent: &str) -> usize {
    let items = queue(daemon, agent);
    items.iter().filter(|(_, _, claimed)| *claimed).count()
}

/// The queue started exactly one item, and later turn-end hooks start no second one beside it.
pub(super) async fn assert_one_start(daemon: &AkortDaemon, agent: &str, what: &str) {
    for _ in 0..2 {
        assert_eq!(started(daemon, agent), 1, "{what}");
        assert_eq!(send_outbox_count(daemon, agent).await, 1, "{what}");
        let id = agent.to_owned();
        host(daemon, move |tx| waves::on_turn_settled(tx, &id)).await;
    }
}

async fn no_entry_starts_work_until(reason: Reason) {
    // A steered item joins the running turn, so that turn, its Send and its waves are no reason to wait.
    let joins = [Reason::Barrier, Reason::OpenTurn, Reason::UnsettledSend].contains(&reason);
    for entry in ENTRIES {
        if joins && matches!(entry, Entry::SteerNow | Entry::SafeRestart)
            || (reason, entry) == (Reason::OpenTurn, Entry::TurnBoundary)
        {
            continue;
        }
        let what = format!("{reason:?} x {entry:?}");
        let (daemon, dir) = seeded_daemon("start-gate");
        let agent = idle_with_task(&daemon).await;
        begin(&daemon, &agent, reason).await;
        set_held(&daemon, &agent, false).await;
        fire(&daemon, &agent, entry).await;
        assert_eq!(started(&daemon, &agent), 0, "{what}");
        end(&daemon, &agent, reason).await;
        assert_one_start(&daemon, &agent, &what).await;
        close(daemon, &dir);
    }
}

#[tokio::test]
async fn an_open_question_holds_every_entry() {
    no_entry_starts_work_until(Reason::Question).await;
}

#[tokio::test]
async fn an_undecided_model_card_holds_every_entry() {
    no_entry_starts_work_until(Reason::ModelCard).await;
}

#[tokio::test]
async fn a_held_route_holds_every_entry() {
    no_entry_starts_work_until(Reason::HeldRoute).await;
}

#[tokio::test]
async fn a_paused_mission_holds_every_entry() {
    no_entry_starts_work_until(Reason::Paused).await;
}

#[tokio::test]
async fn a_stopped_agent_holds_every_entry() {
    no_entry_starts_work_until(Reason::Stopped).await;
}

#[tokio::test]
async fn an_open_wave_holds_every_entry() {
    no_entry_starts_work_until(Reason::Barrier).await;
}

#[tokio::test]
async fn an_open_turn_holds_every_entry() {
    no_entry_starts_work_until(Reason::OpenTurn).await;
}

#[tokio::test]
async fn an_unsettled_send_holds_every_entry() {
    no_entry_starts_work_until(Reason::UnsettledSend).await;
}

#[tokio::test]
async fn a_reason_raised_after_the_claim_returns_the_item_and_its_end_starts_it_once() {
    let reasons = [
        Reason::Question,
        Reason::ModelCard,
        Reason::HeldRoute,
        Reason::Barrier,
    ];
    for reason in reasons {
        for already_claimed in [false, true] {
            let what = format!("{reason:?}, claimed={already_claimed}");
            let (daemon, dir) = seeded_daemon("start-gate-claim");
            let agent = idle_with_task(&daemon).await;
            fire(&daemon, &agent, Entry::EditQueue).await;
            assert_eq!(started(&daemon, &agent), 1, "{what}");
            if already_claimed {
                let (_, item, auth) = claim(&daemon, &agent).await;
                begin(&daemon, &agent, reason).await;
                let checked =
                    host(&daemon, move |tx| revalidate_for_dispatch(tx, item, &auth)).await;
                assert!(matches!(checked, Ok(None)), "{what}");
            } else {
                let key = queue_claim(&daemon, &agent);
                begin(&daemon, &agent, reason).await;
                let claimed = host(&daemon, move |tx| claim_intent(tx, &key, true)).await;
                assert!(matches!(claimed, IntentClaim::Stale), "{what}");
            }
            assert_eq!(started(&daemon, &agent), 0, "{what}");
            assert_eq!(send_outbox_count(&daemon, &agent).await, 0, "{what}");
            assert!(!queue(&daemon, &agent)[0].1, "{what}: back unheld");
            end(&daemon, &agent, reason).await;
            assert_one_start(&daemon, &agent, &what).await;
            close(daemon, &dir);
        }
    }
}

/// The intent key that claimed the agent's first item.
pub(super) fn queue_claim(daemon: &AkortDaemon, agent: &str) -> String {
    let id = queue(daemon, agent)[0].0.id.clone();
    daemon.read(|s| {
        let item = s.get::<v1::QueueItem>(&id).expect("item");
        item.claim_id.clone().expect("claimed")
    })
}

#[tokio::test]
async fn a_turn_end_between_two_answers_neither_lands_nor_starts_the_approved_review() {
    let (daemon, dir) = seeded_daemon("start-gate-reviewer");
    let agent = parked(&daemon, true).await;
    let id = agent.clone();
    host(&daemon, move |tx| {
        let meta = tx.internal().agents.get_mut(&id).expect("meta");
        meta.turn_settled = false;
        meta.turn_generation = meta.turn_generation.max(1);
        Ok(())
    })
    .await;
    open_question(&daemon, &agent).await;
    let decided = decide(&daemon, &agent, true).await;
    assert_eq!(rejected_with(&decided), None, "{decided:?}");

    turn_boundary(&daemon, &agent).await.expect("old turn ends");
    assert!(is_parked(&daemon, &agent), "the question is still open");
    assert_eq!(started(&daemon, &agent), 0);
    assert_eq!(send_outbox_count(&daemon, &agent).await, 0);

    answer(&daemon).await;
    assert_ran_once(&daemon, &agent).await;
    close(daemon, &dir);
}

#[tokio::test]
async fn an_unreadable_policy_aborts_the_answer_instead_of_retiring_the_approved_switch() {
    let (daemon, dir) = seeded_daemon("start-gate-policy-read");
    let (agent, before, command_id) = park_gated_route_switch(&daemon).await;
    open_question(&daemon, &agent).await;
    decide(&daemon, &agent, true).await;
    let rename = |from: &'static str, to: &'static str| {
        host(&daemon, move |tx| {
            let sql = format!("ALTER TABLE {from} RENAME TO {to}");
            let renamed = tx.sql.execute_batch(&sql);
            renamed.map_err(|_| issue(IssueCode::Unsupported))
        })
    };
    rename("model_approval_policies", "policies_away").await;
    let failed = answer_card(&daemon, ASK).await;
    assert_eq!(rejected_with(&failed), Some(IssueCode::Unsupported));
    assert!(is_parked(&daemon, &agent));
    let receipt = stored_receipt(&daemon, &command_id).await;
    assert_eq!(phase(&receipt), Some(v1::ReceiptPhase::Accepted));

    rename("policies_away", "model_approval_policies").await;
    answer(&daemon).await;
    let receipt = stored_receipt(&daemon, &command_id).await;
    assert_eq!(phase(&receipt), Some(v1::ReceiptPhase::Completed));
    assert_eq!(receipt.revision, before.generation + 1);
    close(daemon, &dir);
}
