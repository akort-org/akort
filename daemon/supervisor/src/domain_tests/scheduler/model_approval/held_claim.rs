//! A reason to wait that comes up after a queued message was claimed holds its one intent in the outbox until it ends.

use std::sync::Mutex;

use super::held_route::{choose_other_account, finish_restart};
use super::queue_effects::{messages, send_mode, waiting_text};
use super::queued_work::{claim, owner_meta, park_on_card, queue, request_round, steer, target_of};
use super::second_blocker::{close, is_parked};
use super::start_gate::{Reason, agent_target_of, begin, end, host, started, turn_boundary};
use super::*;
use crate::daemon::Actor;
use crate::harness::session_store::DispatchBlock;
use crate::mission::{
    AgentDispatch, AgentRunner, DispatchAck, DispatchError, SteerFence, revalidate_for_dispatch,
    steer_fence_in_tx,
};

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

/// The outbox worker was asked to look again since the last call.
async fn outbox_woken(daemon: &AkortDaemon) -> bool {
    let notify = akort_daemon_runtime::internal::outbox_notify(daemon);
    let woken = notify.notified();
    tokio::time::timeout(std::time::Duration::ZERO, woken)
        .await
        .is_ok()
}

async fn assert_held(daemon: &AkortDaemon, agent: &str, key: &str, what: &str) {
    let provider = Provider::default();
    assert!(provider.drain(daemon).await.is_empty(), "{what}");
    assert_eq!(open_send(daemon, agent).await, key, "{what}");
    assert_eq!(started(daemon, agent), 1, "{what}: still claimed");
    assert_eq!(messages(daemon, agent).await, 1, "{what}");
}

#[tokio::test]
async fn a_reason_raised_after_the_claim_holds_the_intent_and_its_end_delivers_it_once() {
    for reason in [
        Reason::Question,
        Reason::ModelCard,
        Reason::HeldRoute,
        Reason::Paused,
        Reason::Barrier,
    ] {
        for already_taken in [false, true] {
            let what = format!("{reason:?}, taken={already_taken}");
            let (daemon, dir) = seeded_daemon("held-claim");
            let (agent, key) = promoted(&daemon).await;
            let taken = match already_taken {
                true => Some(claim(&daemon, &agent).await),
                false => None,
            };
            begin(&daemon, &agent, reason).await;
            if let Some((_, item, auth)) = taken {
                let checked =
                    host(&daemon, move |tx| revalidate_for_dispatch(tx, item, &auth)).await;
                let block = checked.err().expect("not delivered");
                let paused = block == DispatchBlock::Paused;
                assert_eq!(paused, reason == Reason::Paused, "{what}");
            }
            assert_held(&daemon, &agent, &key, &what).await;
            outbox_woken(&daemon).await;

            end(&daemon, &agent, reason).await;
            assert!(outbox_woken(&daemon).await, "{what}");
            let provider = Provider::default();
            assert_eq!(provider.drain(&daemon).await, [key], "{what}");
            assert!(provider.drain(&daemon).await.is_empty(), "{what}");
            assert_eq!(messages(&daemon, &agent).await, 1, "{what}");
            close(daemon, &dir);
        }
    }
}

#[tokio::test]
async fn an_approval_given_while_a_runner_holds_the_claim_lands_once_the_claim_is_back() {
    let (daemon, dir) = seeded_daemon("held-claim-taken");
    let (agent, key) = promoted(&daemon).await;
    let (_, item, auth) = claim(&daemon, &agent).await;
    begin(&daemon, &agent, Reason::ModelCard).await;
    let decided = decide(&daemon, &agent, true).await;
    assert_eq!(rejected_with(&decided), None, "{decided:?}");
    assert!(is_parked(&daemon, &agent), "the claim may be delivered yet");
    let checked = host(&daemon, move |tx| revalidate_for_dispatch(tx, item, &auth)).await;
    assert!(checked.is_err());
    assert!(!is_parked(&daemon, &agent));
    assert_eq!(Provider::default().drain(&daemon).await, [key]);
    assert_eq!(messages(&daemon, &agent).await, 1);
    close(daemon, &dir);
}

#[tokio::test]
async fn a_queued_message_steered_into_a_turn_waits_for_the_card_too() {
    let (daemon, dir) = seeded_daemon("held-claim-join");
    let reviewer = request_round(&daemon, "sha-1").await;
    let task = queue(&daemon, &reviewer)[0].0.id.clone();
    let method = v1::SteerMethod::SendNow;
    let steered = steer(&daemon, &reviewer, method, Ok(&task)).await;
    assert_eq!(rejected_with(&steered), None, "{steered:?}");
    let (key, item, auth) = claim(&daemon, &reviewer).await;
    park_on_card(&daemon, &reviewer).await;
    let (id, steer_key) = (reviewer.clone(), key.clone());
    let (claim_gen, pin_gen, turn_gen) =
        (item.dispatch.claim_generation, auth.pin_gen, auth.turn_gen);
    let fence = host(&daemon, move |tx| {
        steer_fence_in_tx(tx, &id, &steer_key, claim_gen, pin_gen, turn_gen)
    })
    .await;
    assert!(matches!(fence, Some(SteerFence::Wait(_))), "{fence:?}");
    let checked = host(&daemon, move |tx| revalidate_for_dispatch(tx, item, &auth)).await;
    assert!(checked.is_err());
    let provider = Provider::default();
    assert!(provider.drain(&daemon).await.is_empty());
    assert_eq!(
        (queue(&daemon, &reviewer)[0].1, started(&daemon, &reviewer)),
        (false, 1)
    );

    // The turn it joins is still open, so the approved round itself waits for that turn's end.
    let decided = decide(&daemon, &reviewer, true).await;
    assert_eq!(rejected_with(&decided), None, "{decided:?}");
    turn_boundary(&daemon, &reviewer).await.expect("turn ends");
    assert!(!is_parked(&daemon, &reviewer));
    let first = provider.drain(&daemon).await;
    assert!(!first.is_empty(), "nothing waits for ever");
    close(daemon, &dir);
}

#[tokio::test]
async fn stop_after_the_claim_returns_the_message_held_and_a_release_delivers_it() {
    let (daemon, dir) = seeded_daemon("held-claim-stop");
    let (agent, key) = promoted(&daemon).await;
    begin(&daemon, &agent, Reason::Question).await;
    assert_held(&daemon, &agent, &key, "question").await;
    begin(&daemon, &agent, Reason::Stopped).await;
    super::second_blocker::answer(&daemon).await;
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

#[tokio::test]
async fn a_message_held_by_a_question_blocks_neither_the_owners_steer_nor_stop() {
    let (daemon, dir) = seeded_daemon("held-claim-steer");
    let (agent, key) = promoted(&daemon).await;
    begin(&daemon, &agent, Reason::Question).await;
    let sent = send_mode(&daemon, &agent, Some(v1::SendDeliveryMode::Restart)).await;
    assert_eq!(rejected_with(&sent), None, "{sent:?}");
    let delivered = Provider::default().drain(&daemon).await;
    assert_eq!(delivered.len(), 1, "{delivered:?}");
    assert!(delivered[0].starts_with("steer:"), "{delivered:?}");
    assert_eq!(open_send(&daemon, &agent).await, key);

    let stop = v1::StopAgentRequest {
        meta: owner_meta(agent_target_of(&agent), 0),
        ..Default::default()
    };
    let stopped = daemon.submit(&Actor::owner(), stop).await.expect("stop");
    assert_eq!(rejected_with(&stopped), None, "{stopped:?}");
    assert_eq!(send_outbox_count(&daemon, &agent).await, 0);
    close(daemon, &dir);
}

/// An idle implementer with a promoted message, then a switch to a gated model on `account` that waits for its card.
async fn gated_switch(daemon: &AkortDaemon, account: &str) -> (String, String) {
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
    let key = open_send(daemon, &agent).await;
    let before = daemon.read(|s| s.get::<v1::Pin>(&agent).cloned().expect("pin"));
    let target = v1::Pin {
        account_key: account.into(),
        ..before
    };
    super::parked_switch::submit_gated_switch(daemon, &agent, &target).await;
    assert_held(daemon, &agent, &key, "gated switch").await;
    (agent, key)
}

#[tokio::test]
async fn a_decided_switch_lands_although_the_message_it_held_is_in_the_outbox() {
    for (account, approve) in [
        (ids::ACCOUNT_CLAUDE_TEAM, true),
        (ids::ACCOUNT_CLAUDE_MAX, true),
        (ids::ACCOUNT_CLAUDE_TEAM, false),
    ] {
        let (daemon, dir) = seeded_daemon("held-claim-switch");
        let (agent, key) = gated_switch(&daemon, account).await;
        let pin =
            |daemon: &AkortDaemon| daemon.read(|s| s.get::<v1::Pin>(&agent).cloned().expect("pin"));
        let before = pin(&daemon);
        let what = format!("{} -> {account}, approve={approve}", before.account_key);
        decide(&daemon, &agent, approve).await;
        assert!(!is_parked(&daemon, &agent), "{what}");
        let after = pin(&daemon);
        assert_eq!(after.generation > before.generation, approve, "{what}");
        let restarts = approve && before.account_key == account;
        if restarts {
            assert_eq!(started(&daemon, &agent), 0, "{what}: queued again");
            finish_restart(&daemon, &agent).await;
        }
        let provider = Provider::default();
        let delivered = provider.drain(&daemon).await;
        assert_eq!(delivered.len(), 1, "{what}");
        assert_eq!(delivered == [key], !restarts, "{what}");
        assert!(provider.drain(&daemon).await.is_empty(), "{what}");
        assert_eq!(
            messages(&daemon, &agent).await,
            1 + usize::from(restarts),
            "{what}"
        );
        close(daemon, &dir);
    }
}

#[tokio::test]
async fn the_owner_can_choose_another_route_for_an_agent_whose_message_waits_for_its_card() {
    let (daemon, dir) = seeded_daemon("held-claim-other");
    let (agent, key) = gated_switch(&daemon, ids::ACCOUNT_CLAUDE_MAX).await;
    let chosen = choose_other_account(&daemon, &agent).await;
    assert_eq!(rejected_with(&chosen), None, "{chosen:?}");
    assert!(!is_parked(&daemon, &agent));
    // The card of the switch they gave up still asks; until it is closed the message waits.
    assert!(Provider::default().drain(&daemon).await.is_empty());
    decide(&daemon, &agent, false).await;
    assert_eq!(Provider::default().drain(&daemon).await, [key]);
    close(daemon, &dir);
}
