//! Once a queued message is claimed only Stop, Pause, a stale turn and route admission decide what becomes of it.

use std::sync::Mutex;

use akort_daemon_mission::mission::{AgentDispatch, AgentRunner, DispatchAck, DispatchError};

use super::queue_effects::{messages, send_mode, waiting_text};
use super::queued_work::{owner_meta, queue, target_of};
use super::second_blocker::{close, is_parked};
use super::start_gate::{Reason, begin, end, host, started, turn_boundary};
use super::*;
use crate::daemon::Actor;

/// Accepts what the outbox hands over and keeps its keys in order.
#[derive(Default)]
struct Provider(Mutex<Vec<String>>);

impl AgentRunner for Provider {
    fn dispatch(
        &self,
        intent: AgentDispatch,
    ) -> akort_daemon_kernel::Io<'_, Result<DispatchAck, DispatchError>> {
        self.0.lock().expect("keys").push(intent.intent_key.clone());
        Box::pin(async move { Ok(DispatchAck::new(intent.intent_key)) })
    }
}

impl Provider {
    /// What one drain of the outbox delivers.
    async fn drain(&self, daemon: &AkortDaemon) -> Vec<String> {
        daemon.drain_agent_outbox(self).await.expect("drain");
        std::mem::take(&mut self.0.lock().expect("keys"))
    }
}

async fn open_send(daemon: &AkortDaemon, agent: &str) -> String {
    let agent = agent.to_owned();
    let sql = "SELECT intent_key FROM outbox WHERE kind = 'send_agent' AND state != 'done' AND target_id = ?1";
    let key = daemon.query_ledger(move |conn| {
        conn.query_row(sql, [agent], |row| row.get(0))
            .map_err(Into::into)
    });
    key.await.expect("one open Send")
}

/// An idle agent whose message was promoted and not delivered yet; also returns its intent's key.
async fn promoted(daemon: &AkortDaemon) -> (String, String) {
    let agent = waiting_text(daemon, true).await;
    end(daemon, &agent, Reason::OpenTurn).await;
    assert_eq!(started(daemon, &agent), 1);
    let key = open_send(daemon, &agent).await;
    (agent, key)
}

#[tokio::test]
async fn a_question_or_a_card_raised_after_the_claim_does_not_stop_the_delivery() {
    for reason in [Reason::Question, Reason::ModelCard] {
        let (daemon, dir) = seeded_daemon("after-claim-card");
        let (agent, key) = promoted(&daemon).await;
        begin(&daemon, &agent, reason).await;
        let provider = Provider::default();
        assert_eq!(provider.drain(&daemon).await, [key], "{reason:?}");
        turn_boundary(&daemon, &agent).await.expect("turn ends");
        assert!(provider.drain(&daemon).await.is_empty(), "{reason:?}");
        assert_eq!(messages(&daemon, &agent).await, 1, "{reason:?}");
        close(daemon, &dir);
    }
}

#[tokio::test]
async fn pause_after_the_claim_keeps_the_intent_and_resume_delivers_it_once() {
    let (daemon, dir) = seeded_daemon("after-claim-pause");
    let (agent, key) = promoted(&daemon).await;
    begin(&daemon, &agent, Reason::Paused).await;
    let provider = Provider::default();
    assert!(provider.drain(&daemon).await.is_empty());
    assert_eq!(open_send(&daemon, &agent).await, key);
    assert_eq!(started(&daemon, &agent), 1, "still claimed");
    end(&daemon, &agent, Reason::Paused).await;
    assert_eq!(provider.drain(&daemon).await, [key]);
    assert!(provider.drain(&daemon).await.is_empty());
    assert_eq!(messages(&daemon, &agent).await, 1);
    close(daemon, &dir);
}

#[tokio::test]
async fn stop_after_the_claim_returns_the_message_held_and_a_release_delivers_it() {
    let (daemon, dir) = seeded_daemon("after-claim-stop");
    let (agent, key) = promoted(&daemon).await;
    begin(&daemon, &agent, Reason::Stopped).await;
    end(&daemon, &agent, Reason::Stopped).await;
    assert!(Provider::default().drain(&daemon).await.is_empty());
    let (item, held, claimed) = queue(&daemon, &agent)[0].clone();
    assert_eq!((held, claimed), (true, false));

    let target = v1::Target {
        entity_id: Some(item.id.clone()),
        ..target_of(&daemon, &agent)
    };
    let release = v1::EditQueueRequest {
        meta: owner_meta(target, item.revision),
        item_id: item.id,
        edit: Some(v1::edit_queue_request::Edit::SetHeld(false)),
        ..Default::default()
    };
    let released = daemon.submit(&Actor::owner(), release).await.expect("edit");
    assert_eq!(rejected_with(&released), None, "{released:?}");
    let provider = Provider::default();
    let delivered = provider.drain(&daemon).await;
    assert_eq!(delivered.len(), 1);
    assert_ne!(delivered, [key], "Stop closed the first Send");
    assert!(provider.drain(&daemon).await.is_empty());
    close(daemon, &dir);
}

/// An idle implementer with a promoted message, then a switch to a gated model that waits for its card.
async fn gated_switch(daemon: &AkortDaemon) -> (String, v1::Pin) {
    put_implementer_primary(daemon, ids::MODEL_CLAUDE_OPUS).await;
    let agent = spawn_implementer(daemon, None).await;
    turn_boundary(daemon, &agent).await.expect("first turn");
    host(daemon, |tx| {
        let now = tx.now.timestamp_millis();
        governance::put_policy(tx.sql, "implementer", "claude-sonnet", true, None, now)
            .map(drop)
            .map_err(|_| issue(IssueCode::Unsupported))
    })
    .await;
    let queued = send_mode(daemon, &agent, Some(v1::SendDeliveryMode::Queue)).await;
    assert_eq!(rejected_with(&queued), None, "{queued:?}");
    let before = daemon.read(|s| s.get::<v1::Pin>(&agent).cloned().expect("pin"));
    super::parked_switch::submit_gated_switch(daemon, &agent, &before).await;
    (agent, before)
}

#[tokio::test]
async fn a_switch_that_restarts_is_refused_while_a_card_is_open_and_a_message_is_undelivered() {
    let (daemon, dir) = seeded_daemon("after-claim-switch");
    let (agent, pin) = gated_switch(&daemon).await;
    let replace = v1::SetAgentRouteRequest {
        meta: owner_meta(target_of(&daemon, &agent), 0),
        agent_id: agent.clone(),
        target_route: Some(claude_route("claude-haiku")),
        context_policy: Some(ContextPolicy::Keep as i32),
        apply_timing: Some(RouteApplyTiming::Immediate as i32),
        expected_generation: pin.generation,
        target_account_key: Some(pin.account_key.clone()),
    };
    let replaced = daemon.submit(&Actor::owner(), replace).await;
    let replaced = replaced.expect("replace");
    assert_eq!(rejected_with(&replaced), Some(IssueCode::GateBlocked));
    assert!(is_parked(&daemon, &agent));
    assert_eq!(started(&daemon, &agent), 1);
    close(daemon, &dir);
}
