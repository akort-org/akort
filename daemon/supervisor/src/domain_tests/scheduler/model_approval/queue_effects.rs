//! What a Send that fails leaves behind, and what becomes of a message that cannot be sent.

use akort_daemon_mission::mission::{fail_dispatched, waves};

use super::queued_work::{claim, marker_labels, owner_meta, queue, steer, target_of};
use super::second_blocker::{ASK, answer_card, close, open_question};
use super::start_gate::{Reason, assert_one_start, begin, end, host, idle_with_task, started};
use super::*;
use crate::daemon::Actor;

const TEXT: &str = "queued in detail";

/// How often `TEXT` stands in the thread.
pub(super) async fn messages(daemon: &AkortDaemon, agent: &str) -> usize {
    let id = agent.to_owned();
    host(daemon, move |tx| {
        let thread = tx.get::<v1::Agent>(&id).expect("agent").thread_id.clone();
        let rows = tx.transcripts().thread_range(&thread, 0..=u64::MAX);
        let rows = rows.map_err(crate::transcript::unreadable)?;
        let shown = rows.iter().filter(|row| {
            matches!(&row.body, Some(v1::transcript_item::Body::Text(text)) if text.text.contains(TEXT))
        });
        Ok(shown.count())
    })
    .await
}

/// Queues `TEXT` for a paused start: the agent's own turn is open, so nothing promotes it yet.
async fn queue_text(daemon: &AkortDaemon, agent: &str, fresh_context: bool) {
    let body = stage_task(target_of(daemon, agent), TEXT);
    let staged = daemon.submit(&Actor::owner(), body).await.expect("stage");
    let send = v1::SendRequest {
        meta: owner_meta(target_of(daemon, agent), 0),
        message_ref: staged.result,
        delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
        fresh_context,
        ..Default::default()
    };
    let sent = daemon.submit(&Actor::owner(), send).await.expect("send");
    assert_eq!(rejected_with(&sent), None, "{sent:?}");
}

/// An idle agent whose queue holds only `TEXT`, with a hibernated native session a context clear would discard.
pub(super) async fn waiting_text(daemon: &AkortDaemon, fresh_context: bool) -> String {
    let agent = idle_with_task(daemon).await;
    let task = queue(daemon, &agent)[0].0.id.clone();
    let id = agent.clone();
    host(daemon, move |tx| {
        tx.internal().queued_send_meta.remove(&task);
        tx.remove::<v1::QueueItem>(&task);
        tx.sql
            .execute(
                "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state, session_gen,
                   external_session_id, control_channel_uri, session_bind_token)
                 VALUES (?1, 'other', 'other', 'other', 'hibernated', 3, 'native-1', 'chan', 'bind')",
                [&id],
            )
            .map(drop)
            .map_err(|_| issue(IssueCode::Unsupported))
    })
    .await;
    begin(daemon, &agent, Reason::OpenTurn).await;
    queue_text(daemon, &agent, fresh_context).await;
    agent
}

#[tokio::test]
async fn a_failed_message_is_held_and_the_next_one_starts() {
    let (daemon, dir) = seeded_daemon("failed-send-effects");
    let agent = waiting_text(&daemon, true).await;
    let behind = {
        super::held_route::queue_message(&daemon, &agent).await;
        queue(&daemon, &agent)[1].0.id.clone()
    };
    end(&daemon, &agent, Reason::OpenTurn).await;
    let (_, item, _) = claim(&daemon, &agent).await;
    let settlement = item.settlement();
    host(&daemon, move |tx| {
        fail_dispatched(tx, settlement, "the runtime refused".into(), None)
    })
    .await;
    assert_eq!(messages(&daemon, &agent).await, 1, "the thread keeps it");
    let items = queue(&daemon, &agent);
    assert_eq!(
        (items[0].1, items[0].2),
        (true, false),
        "held for the owner"
    );
    assert_eq!(items[1].0.id, behind);
    assert_one_start(&daemon, &agent, "the message behind it").await;
    let told = marker_labels(&daemon, &agent).await;
    assert!(
        told.iter()
            .any(|label| label.contains("the runtime refused"))
    );
    close(daemon, &dir);
}

#[tokio::test]
async fn an_owners_steer_that_failed_is_queued_again_and_held() {
    let (daemon, dir) = seeded_daemon("failed-steer-effects");
    let agent = idle_with_task(&daemon).await;
    begin(&daemon, &agent, Reason::OpenTurn).await;
    let body = stage_task(target_of(&daemon, &agent), TEXT);
    let staged = daemon.submit(&Actor::owner(), body).await.expect("stage");
    let message = staged.result.expect("body");
    let send = v1::SendRequest {
        meta: owner_meta(target_of(&daemon, &agent), 0),
        message_ref: Some(message),
        delivery_mode: Some(v1::SendDeliveryMode::Restart as i32),
        ..Default::default()
    };
    let sent = daemon.submit(&Actor::owner(), send).await.expect("send");
    assert_eq!(rejected_with(&sent), None, "{sent:?}");
    assert_eq!(messages(&daemon, &agent).await, 1);
    let (_, item, _) = claim(&daemon, &agent).await;
    let settlement = item.settlement();
    host(&daemon, move |tx| {
        fail_dispatched(tx, settlement, "fenced".into(), None)
    })
    .await;
    let returned = queue(&daemon, &agent);
    assert_eq!(returned.len(), 2);
    assert_eq!((returned[0].1, returned[0].2), (true, false));
    let again = steer(
        &daemon,
        &agent,
        v1::SteerMethod::SendNow,
        Ok(&returned[0].0.id),
    )
    .await;
    assert_eq!(rejected_with(&again), None, "{again:?}");
    close(daemon, &dir);
}

/// Moves `agent` off every route: no pin, and no account that could take it.
async fn without_route(daemon: &AkortDaemon, agent: &str) {
    let id = agent.to_owned();
    host(daemon, move |tx| {
        let accounts: Vec<v1::Account> = tx.rows::<v1::Account>().values().cloned().collect();
        for mut account in accounts {
            account.health = Some(v1::AccountHealth::Unhealthy as i32);
            tx.put(account);
        }
        tx.remove::<v1::Pin>(&id);
        akort_daemon_mission::mission::set_agent_state(tx, &id, AgentState::Waiting).map(drop)
    })
    .await;
}

pub(super) async fn send_mode(
    daemon: &AkortDaemon,
    agent: &str,
    mode: Option<v1::SendDeliveryMode>,
) -> v1::Receipt {
    let body = stage_task(target_of(daemon, agent), TEXT);
    let staged = daemon.submit(&Actor::owner(), body).await.expect("stage");
    let send = v1::SendRequest {
        meta: owner_meta(target_of(daemon, agent), 0),
        message_ref: staged.result,
        delivery_mode: mode.map(|mode| mode as i32),
        ..Default::default()
    };
    daemon.submit(&Actor::owner(), send).await.expect("send")
}

#[tokio::test]
async fn a_queued_message_without_a_route_is_kept_and_says_why() {
    use v1::SendDeliveryMode::{Auto, Queue, Restart};
    let (daemon, dir) = seeded_daemon("queue-no-route");
    let agent = waiting_text(&daemon, false).await;
    let first = queue(&daemon, &agent)[0].0.id.clone();
    let id = agent.clone();
    host(&daemon, move |tx| {
        tx.internal().queued_send_meta.remove(&first);
        tx.remove::<v1::QueueItem>(&first);
        tx.internal()
            .agents
            .get_mut(&id)
            .expect("meta")
            .turn_settled = true;
        Ok(())
    })
    .await;
    without_route(&daemon, &agent).await;
    for mode in [None, Some(Auto), Some(Restart)] {
        let refused = send_mode(&daemon, &agent, mode).await;
        assert_eq!(
            rejected_with(&refused),
            Some(IssueCode::GateBlocked),
            "{mode:?}"
        );
        assert!(queue(&daemon, &agent).is_empty(), "{mode:?}");
    }
    // Auto queues behind a message that already waits.
    for mode in [Queue, Auto] {
        let kept = send_mode(&daemon, &agent, Some(mode)).await;
        assert_eq!(rejected_with(&kept), None, "{mode:?}: {kept:?}");
        assert_eq!(kept.result.as_ref().expect("item").kind, "queue");
        let why = kept
            .issue
            .as_ref()
            .and_then(|issue| issue.provider.as_ref());
        assert!(!why.expect("a reason").reason_code.is_empty(), "{mode:?}");
    }
    let items = queue(&daemon, &agent);
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|(_, held, claimed)| !held && !claimed));
    let told = marker_labels(&daemon, &agent).await;
    let told = told
        .iter()
        .filter(|label| label.starts_with("Not delivered yet"));
    assert_eq!(told.count(), 1, "said once, not per message");

    daemon
        .report_green(ids::ACCOUNT_CLAUDE_MAX)
        .await
        .expect("recovery");
    assert_one_start(&daemon, &agent, "the account recovered").await;
    close(daemon, &dir);
}

#[tokio::test]
async fn an_unreadable_account_table_refuses_the_send_instead_of_calling_it_no_route() {
    let (daemon, dir) = seeded_daemon("auto-pin-internal");
    let agent = idle_with_task(&daemon).await;
    let id = agent.clone();
    host(&daemon, move |tx| {
        tx.remove::<v1::Pin>(&id);
        tx.sql
            .execute_batch("ALTER TABLE account_sources RENAME TO sources_away")
            .map_err(|_| issue(IssueCode::Unsupported))
    })
    .await;
    let before = queue(&daemon, &agent);
    let failed = send_mode(&daemon, &agent, Some(v1::SendDeliveryMode::Queue)).await;
    assert_eq!(rejected_with(&failed), Some(IssueCode::Unsupported));
    assert_eq!(queue(&daemon, &agent), before, "nothing was written");
    close(daemon, &dir);
}

#[tokio::test]
async fn a_failed_wake_lets_the_queue_behind_it_go_on() {
    let (daemon, dir) = seeded_daemon("failed-wake");
    let agent = waiting_text(&daemon, false).await;
    let item = queue(&daemon, &agent)[0].0.id.clone();
    let id = agent.clone();
    // The wake is staged first; the message arrives while it is still undelivered.
    host(&daemon, move |tx| {
        let kept = tx.remove::<v1::QueueItem>(&item).expect("item");
        tx.internal()
            .agents
            .get_mut(&id)
            .expect("meta")
            .turn_settled = true;
        waves::enqueue_system_wake(tx, &id, "probe", "probe".into(), None)?;
        tx.put(kept);
        Ok(())
    })
    .await;
    assert_eq!(started(&daemon, &agent), 0);
    let (_, wake, _) = claim(&daemon, &agent).await;
    let settlement = wake.settlement();
    host(&daemon, move |tx| {
        fail_dispatched(tx, settlement, "refused".into(), None)
    })
    .await;
    assert_one_start(&daemon, &agent, "behind the failed wake").await;
    open_question(&daemon, &agent).await;
    assert_eq!(rejected_with(&answer_card(&daemon, ASK).await), None);
    close(daemon, &dir);
}
