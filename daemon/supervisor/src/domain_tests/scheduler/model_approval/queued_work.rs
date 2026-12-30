use super::*;
use crate::daemon::Actor;
use crate::harness::session_store::DispatchAuthorization;
use crate::mission::{
    ClaimedAgentIntent, IntentClaim, SteerFence, claim_intent, revalidate_for_dispatch,
    steer_fence_in_tx,
};

/// Requests review round `head` from the one reviewer of `slot-parked`; returns that reviewer.
pub(super) async fn request_round(daemon: &AkortDaemon, head: &str) -> String {
    let mut request = fresh_spawn("reviewer", 0, v1::SpawnAction::RequestReview);
    request.lane_id = ids::NODE_MAP_VIEW.into();
    request.head_sha = head.into();
    request.review_slot_id = "slot-parked".into();
    request.task_text = Some(format!("review {head}"));
    let receipt = submit_spawn(daemon, request).await;
    assert_eq!(rejected_with(&receipt), None, "{receipt:?}");
    receipt.result.expect("reviewer").id
}

/// Puts the reviewer's own model behind owner approval, then requests a second round, which parks it mid-turn.
pub(super) async fn park_on_card(daemon: &AkortDaemon, reviewer: &str) {
    let model = daemon.read(|s| {
        let pin = s.get::<v1::Pin>(reviewer).expect("reviewer pin");
        pin.route.as_ref().expect("route").model_key.clone()
    });
    daemon
        .host(move |tx| {
            let now = tx.now.timestamp_millis();
            governance::put_policy(tx.sql, "reviewer", &model, true, None, now)
                .map(drop)
                .map_err(|_| issue(IssueCode::Unsupported))
        })
        .await
        .expect("host")
        .expect("gate the reviewer's model");
    assert_eq!(request_round(daemon, "sha-2").await, reviewer);
    let state = daemon.read(|s| s.get::<v1::Agent>(reviewer).and_then(agent_state));
    assert_eq!(state, Some(AgentState::NeedsYou));
}

/// The reviewer's queue in order, as `(item ref, held, claimed)`.
pub(super) fn queue(daemon: &AkortDaemon, agent: &str) -> Vec<(v1::Ref, bool, bool)> {
    daemon.read(|s| {
        let thread = &s.get::<v1::Agent>(agent).expect("agent").thread_id;
        let mut items: Vec<_> = s
            .rows::<v1::QueueItem>()
            .values()
            .filter(|item| &item.thread_id == thread)
            .collect();
        items.sort_by(|a, b| a.order_key.cmp(&b.order_key));
        items
            .into_iter()
            .map(|item| {
                let item_ref = item.r#ref.clone().expect("item ref");
                (item_ref, item.held, item.claim_id.is_some())
            })
            .collect()
    })
}

pub(super) fn target_of(daemon: &AkortDaemon, agent: &str) -> v1::Target {
    let thread = daemon.read(|s| s.get::<v1::Agent>(agent).expect("agent").thread_id.clone());
    v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        thread_id: Some(thread),
        entity_id: Some(agent.to_owned()),
        ..Default::default()
    }
}

pub(super) fn owner_meta(target: v1::Target, expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: uuid::Uuid::now_v7().to_string(),
        device_id: "desktop-local".into(),
        target: Some(target),
        expected_revision,
    })
}

/// Steers `agent`'s current turn with a queued item (`Ok`) or the owner's own staged text (`Err`).
pub(super) async fn steer(
    daemon: &AkortDaemon,
    agent: &str,
    method: v1::SteerMethod,
    what: Result<&str, v1::Ref>,
) -> v1::Receipt {
    let turn_id = daemon.read(|s| s.internal.agents[agent].turn_id.clone());
    let (promote_item_id, message_ref) = match what {
        Ok(item_id) => (Some(item_id.to_owned()), None),
        Err(message) => (None, Some(message)),
    };
    let request = v1::SteerRequest {
        meta: owner_meta(target_of(daemon, agent), 0),
        turn_id,
        method: Some(method as i32),
        message_ref,
        promote_item_id,
    };
    daemon
        .submit(&Actor::owner(), request)
        .await
        .expect("steer")
}

pub(super) fn reason(receipt: &v1::Receipt) -> String {
    let issue = receipt.issue.as_ref().expect("issue");
    issue
        .provider
        .as_ref()
        .expect("owner-facing reason")
        .reason_code
        .clone()
}

/// The marker texts of `agent`'s thread, in order.
pub(super) async fn marker_labels(daemon: &AkortDaemon, agent: &str) -> Vec<String> {
    let thread = target_of(daemon, agent).thread_id.expect("thread");
    daemon
        .host(move |tx| {
            let transcripts = tx.transcripts();
            let unreadable = crate::transcript::unreadable;
            let mut labels = Vec::new();
            for id in transcripts.thread_item_ids(&thread).map_err(unreadable)? {
                let item = transcripts.get(&id).map_err(unreadable)?.expect("row");
                if let Some(v1::transcript_item::Body::Marker(marker)) = item.body {
                    labels.push(marker.label);
                }
            }
            Ok(labels)
        })
        .await
        .expect("host")
        .expect("markers")
}

pub(super) async fn turn_end_hook(daemon: &AkortDaemon, agent: &str) {
    let agent = agent.to_owned();
    daemon
        .host(move |tx| {
            tx.internal()
                .agents
                .get_mut(&agent)
                .expect("meta")
                .turn_settled = true;
            crate::mission::waves::on_turn_settled(tx, &agent)
        })
        .await
        .expect("host")
        .expect("turn end hook");
}

/// Claims `agent`'s only undelivered Send or Steer the way the outbox worker does.
pub(super) async fn claim(
    daemon: &AkortDaemon,
    agent: &str,
) -> (String, Box<ClaimedAgentIntent>, DispatchAuthorization) {
    let target = agent.to_owned();
    let keys: Vec<String> = daemon
        .query_ledger(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT intent_key FROM outbox WHERE state = 'pending' AND target_id = ?1
                 AND kind IN ('send_agent', 'steer_agent')",
            )?;
            let rows = stmt.query_map([target], |row| row.get(0))?;
            rows.collect::<Result<_, _>>().map_err(Into::into)
        })
        .await
        .expect("pending intents");
    let [key] = keys.as_slice() else {
        panic!("expected one pending intent, got {keys:?}");
    };
    let claimed = daemon
        .host({
            let key = key.clone();
            move |tx| claim_intent(tx, &key, true)
        })
        .await
        .expect("host")
        .expect("claim");
    let IntentClaim::Claimed(item, auth) = claimed else {
        panic!("{key} was not claimed");
    };
    (key.clone(), item, auth)
}

#[tokio::test]
async fn a_parked_reviewers_task_cannot_be_steered_in_and_runs_once_after_approval() {
    let (daemon, dir) = seeded_daemon("steer-parked");
    let reviewer = request_round(&daemon, "sha-1").await;
    let first = queue(&daemon, &reviewer)[0].0.id.clone();
    daemon
        .host(move |tx| {
            tx.internal().queued_send_meta.remove(&first);
            tx.remove::<v1::QueueItem>(&first);
            Ok(())
        })
        .await
        .expect("host")
        .expect("drop round one");
    park_on_card(&daemon, &reviewer).await;
    let parked = queue(&daemon, &reviewer);
    let task = parked[0].0.id.clone();
    let (card, _) = model_card(&daemon, &reviewer).await;

    let pin = daemon.read(|s| s.get::<v1::Pin>(&reviewer).cloned().expect("pin"));
    let same_route = v1::SetAgentRouteRequest {
        meta: owner_meta(target_of(&daemon, &reviewer), 0),
        agent_id: reviewer.clone(),
        target_route: pin.route.clone(),
        context_policy: Some(ContextPolicy::Keep as i32),
        apply_timing: Some(RouteApplyTiming::NextTurn as i32),
        expected_generation: pin.generation,
        target_account_key: Some(pin.account_key.clone()),
    };
    let kept = daemon.submit(&Actor::owner(), same_route).await;
    assert_eq!(rejected_with(&kept.expect("set route")), None);

    for method in [v1::SteerMethod::SendNow, v1::SteerMethod::SafeRestart] {
        let refused = steer(&daemon, &reviewer, method, Ok(&task)).await;
        assert_eq!(
            rejected_with(&refused),
            Some(IssueCode::GateBlocked),
            "{method:?}: {refused:?}"
        );
        assert!(reason(&refused).contains(&card), "{refused:?}");
        assert_eq!(queue(&daemon, &reviewer), parked, "{method:?}");
    }
    turn_end_hook(&daemon, &reviewer).await;
    assert_eq!(send_outbox_count(&daemon, &reviewer).await, 0);

    decide(&daemon, &reviewer, true).await;
    assert_eq!(send_outbox_count(&daemon, &reviewer).await, 1);
    turn_end_hook(&daemon, &reviewer).await;
    assert_eq!(send_outbox_count(&daemon, &reviewer).await, 1);
    let after = queue(&daemon, &reviewer);
    assert_eq!(after.len(), 1);
    assert_eq!((after[0].1, after[0].2), (false, true), "claimed, not held");
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_owners_own_text_still_steers_a_parked_reviewers_running_turn() {
    let (daemon, dir) = seeded_daemon("steer-parked-own-text");
    let reviewer = request_round(&daemon, "sha-1").await;
    park_on_card(&daemon, &reviewer).await;
    let before = queue(&daemon, &reviewer);
    let body = stage_task(target_of(&daemon, &reviewer), "look at the map too");
    let staged = daemon.submit(&Actor::owner(), body).await.expect("stage");
    let message = staged.result.expect("staged body");
    let method = v1::SteerMethod::SendNow;
    let steered = steer(&daemon, &reviewer, method, Err(message)).await;
    assert_eq!(rejected_with(&steered), None, "{steered:?}");
    let (_, item, auth) = claim(&daemon, &reviewer).await;
    let checked = daemon
        .host(move |tx| revalidate_for_dispatch(tx, item, &auth))
        .await
        .expect("host")
        .expect("revalidate");
    assert!(matches!(checked, Ok(Some(_))), "own text is delivered");
    assert_eq!(queue(&daemon, &reviewer), before);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_card_raised_after_the_claim_takes_the_queued_item_back() {
    for by_steer in [true, false] {
        let (daemon, dir) = seeded_daemon("card-after-claim");
        let reviewer = request_round(&daemon, "sha-1").await;
        let task = queue(&daemon, &reviewer)[0].0.id.clone();
        if by_steer {
            let method = v1::SteerMethod::SendNow;
            let steered = steer(&daemon, &reviewer, method, Ok(&task)).await;
            assert_eq!(rejected_with(&steered), None, "{steered:?}");
        } else {
            turn_end_hook(&daemon, &reviewer).await;
        }
        let (key, item, auth) = claim(&daemon, &reviewer).await;
        assert!(queue(&daemon, &reviewer)[0].2, "claimed before the card");

        park_on_card(&daemon, &reviewer).await;
        let (claim_gen, pin_gen, turn_gen) =
            (item.dispatch.claim_generation, auth.pin_gen, auth.turn_gen);
        let fence = daemon
            .host({
                let reviewer = reviewer.clone();
                move |tx| steer_fence_in_tx(tx, &reviewer, &key, claim_gen, pin_gen, turn_gen)
            })
            .await
            .expect("host")
            .expect("fence");
        assert!(matches!(fence, Some(SteerFence::Wait(_))), "{fence:?}");
        let checked = daemon
            .host(move |tx| revalidate_for_dispatch(tx, item, &auth))
            .await
            .expect("host")
            .expect("revalidate");
        assert!(matches!(checked, Ok(None)), "by_steer={by_steer}");
        let waiting: Vec<_> = queue(&daemon, &reviewer)
            .into_iter()
            .map(|(_, held, claimed)| (held, claimed))
            .collect();
        assert_eq!(waiting, [(false, false); 2], "by_steer={by_steer}");
        assert_eq!(send_outbox_count(&daemon, &reviewer).await, 0);

        decide(&daemon, &reviewer, true).await;
        // The steered turn is still open; its end starts the item it gave back.
        turn_end_hook(&daemon, &reviewer).await;
        let started = queue(&daemon, &reviewer);
        assert_eq!(started[0].0.id, task);
        assert_eq!((started[0].2, started[1].2), (true, false));
        assert_eq!(send_outbox_count(&daemon, &reviewer).await, 1);
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn stopping_and_resuming_a_parked_reviewer_does_not_release_its_task() {
    let (daemon, dir) = seeded_daemon("resume-parked");
    let reviewer = request_round(&daemon, "sha-1").await;
    park_on_card(&daemon, &reviewer).await;
    let owner = Actor::owner();
    let agent_target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        entity_id: Some(reviewer.clone()),
        ..Default::default()
    };
    let stop = v1::StopAgentRequest {
        meta: owner_meta(agent_target.clone(), 0),
        ..Default::default()
    };
    let stopped = daemon.submit(&owner, stop).await.expect("stop");
    assert_eq!(rejected_with(&stopped), None, "{stopped:?}");
    let resume = v1::ResumeAgentRequest {
        meta: owner_meta(agent_target, 0),
        ..Default::default()
    };
    let resumed = daemon.submit(&owner, resume).await.expect("resume");
    assert_eq!(rejected_with(&resumed), None, "{resumed:?}");
    assert!(
        daemon.read(|s| s.get::<v1::Pin>(&reviewer).is_some()),
        "re-pinned, so only the open card holds the task back"
    );

    let (item, held, _) = queue(&daemon, &reviewer)[0].clone();
    assert!(held, "Stop holds the queue");
    let release = v1::EditQueueRequest {
        meta: owner_meta(
            v1::Target {
                entity_id: Some(item.id.clone()),
                ..target_of(&daemon, &reviewer)
            },
            item.revision,
        ),
        item_id: item.id.clone(),
        edit: Some(v1::edit_queue_request::Edit::SetHeld(false)),
        ..Default::default()
    };
    let released = daemon.submit(&owner, release).await.expect("release");
    assert_eq!(rejected_with(&released), None, "{released:?}");
    let (_, held, claimed) = queue(&daemon, &reviewer)[0].clone();
    assert_eq!((held, claimed), (false, false));
    assert_eq!(send_outbox_count(&daemon, &reviewer).await, 0);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_undecodable_attachment_holds_the_queued_message_with_a_reason() {
    let (daemon, dir) = seeded_daemon("undecodable-attachment");
    let reviewer = request_round(&daemon, "sha-1").await;
    let task = queue(&daemon, &reviewer)[0].0.id.clone();
    daemon
        .host({
            let task = task.clone();
            move |tx| {
                let sent = tx.internal().queued_send_meta.get_mut(&task);
                sent.expect("send options").attachments = vec![vec![0xff]];
                Ok(())
            }
        })
        .await
        .expect("host")
        .expect("corrupt the attachment");
    let before = queue(&daemon, &reviewer);
    let method = v1::SteerMethod::SendNow;
    let refused = steer(&daemon, &reviewer, method, Ok(&task)).await;
    assert_eq!(rejected_with(&refused), Some(IssueCode::Unsupported));
    assert!(reason(&refused).contains("attachment"), "{refused:?}");
    assert_eq!(queue(&daemon, &reviewer), before);

    turn_end_hook(&daemon, &reviewer).await;
    let (_, held, claimed) = queue(&daemon, &reviewer)[0].clone();
    assert_eq!((held, claimed), (true, false));
    assert_eq!(send_outbox_count(&daemon, &reviewer).await, 0);
    let labels = marker_labels(&daemon, &reviewer).await;
    assert!(
        labels
            .iter()
            .any(|label| label.starts_with("Not delivered:") && label.contains("attachment")),
        "{labels:?}"
    );
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
