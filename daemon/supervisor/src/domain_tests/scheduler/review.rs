use super::*;

#[tokio::test]
async fn request_review_reuses_the_slot_reviewer_and_requires_head_sha() {
    let (daemon, dir) = seeded_daemon("spawn-review");
    let review = |head_sha: &str, text: &str| {
        let mut request = fresh_spawn("reviewer", 0, v1::SpawnAction::RequestReview);
        request.lane_id = ids::NODE_MAP_VIEW.into();
        request.head_sha = head_sha.into();
        request.task_text = Some(text.into());
        request
    };
    let missing = submit_spawn(&daemon, review("", "no sha")).await;
    assert_eq!(rejected_with(&missing), Some(IssueCode::InvalidArgument));

    let first = submit_spawn(&daemon, review("sha-1", "round one")).await;
    let reviewer = first.result.expect("reviewer ref").id;
    let agents = daemon.read(|s| s.tables.agents.len());
    let second = submit_spawn(&daemon, review("sha-2", "round two")).await;
    assert_eq!(rejected_with(&second), None, "{second:?}");
    assert_eq!(second.result.expect("reviewer ref").id, reviewer);
    let (count, binding, queued) = daemon.read(|s| {
        (
            s.tables.agents.len(),
            s.internal.agents[&reviewer].review_binding.clone(),
            thread_queue(s, &reviewer),
        )
    });
    assert_eq!(count, agents, "second round must not spawn a new reviewer");
    let binding = binding.expect("review binding");
    assert_eq!((binding.round, binding.head_sha.as_str()), (2, "sha-2"));
    assert_eq!(binding.lane_id, ids::NODE_MAP_VIEW);
    let slot = binding.review_slot_id.as_str();
    let lane = ids::NODE_MAP_VIEW;
    assert_eq!(
        queued,
        vec![
            format!(
                "round one\n\nReview binding: lane_id={lane}, head_sha=sha-1, review_slot_id={slot}, review_round=1"
            ),
            format!(
                "round two\n\nReview binding: lane_id={lane}, head_sha=sha-2, review_slot_id={slot}, review_round=2"
            ),
        ]
    );
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

fn review_spawn(parent: &str, action: v1::SpawnAction, lane: &str) -> v1::SpawnRequest {
    let role = if action == v1::SpawnAction::RequestSpecReview {
        "spec_reviewer"
    } else {
        "reviewer"
    };
    let mut request = fresh_spawn(role, 0, action);
    request.parent_id = parent.into();
    request.lane_id = lane.into();
    request.head_sha = "sha-1".into();
    request
}

/// Fixture leads have no pin; launched agents always do, so copy the coordinator's route.
async fn pin_like_coordinator(daemon: &AkortDaemon, leads: &'static [&'static str]) {
    daemon
        .host(move |tx| {
            let route = tx
                .get::<v1::Pin>(ids::AGENT_COORDINATOR)
                .and_then(|pin| pin.route.clone());
            for lead in leads {
                let pin_ref = tx.make_ref("pins", lead, 1);
                tx.put(v1::Pin {
                    r#ref: Some(pin_ref),
                    agent_id: (*lead).to_owned(),
                    generation: 1,
                    route: route.clone(),
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("pin leads");
}

#[tokio::test]
async fn review_subject_must_sit_in_the_requesting_parents_subtree() {
    let (daemon, dir) = seeded_daemon("spawn-review-subject");
    pin_like_coordinator(&daemon, &[ids::AGENT_CLIENT, ids::AGENT_LOCATION_STREAM]).await;
    for (parent, action, lane, code) in [
        (
            ids::AGENT_LOCATION_STREAM,
            v1::SpawnAction::RequestReview,
            ids::NODE_MAP_VIEW,
            Some(IssueCode::PermissionDenied),
        ),
        (
            ids::AGENT_LOCATION_STREAM,
            v1::SpawnAction::RequestSpecReview,
            ids::NODE_MAP_VIEW,
            Some(IssueCode::PermissionDenied),
        ),
        (
            ids::AGENT_CLIENT,
            v1::SpawnAction::RequestReview,
            "node-missing",
            Some(IssueCode::NotFound),
        ),
        (
            ids::AGENT_CLIENT,
            v1::SpawnAction::RequestReview,
            ids::NODE_MAP_VIEW,
            None,
        ),
    ] {
        let receipt = submit_spawn(&daemon, review_spawn(parent, action, lane)).await;
        assert_eq!(
            rejected_with(&receipt),
            code,
            "{parent} {lane}: {receipt:?}"
        );
    }
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn reused_reviewer_only_submits_for_the_current_round() {
    let (daemon, dir) = seeded_daemon("spawn-review-round");
    pin_like_coordinator(&daemon, &[ids::AGENT_CLIENT]).await;
    let spawn = || {
        review_spawn(
            ids::AGENT_CLIENT,
            v1::SpawnAction::RequestReview,
            ids::NODE_MAP_VIEW,
        )
    };
    let reviewer = submit_spawn(&daemon, spawn())
        .await
        .result
        .expect("reviewer")
        .id;
    let again = submit_spawn(&daemon, spawn()).await;
    assert_eq!(again.result.expect("reused reviewer").id, reviewer);
    assert_eq!(
        submit_review_as(&daemon, &reviewer, 1),
        Err(tonic::Code::PermissionDenied)
    );
    assert_eq!(submit_review_as(&daemon, &reviewer, 2), Ok(()));
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Authorizes a `review_submit` from `reviewer` on the map-view slot, as the writer would.
fn submit_review_as(daemon: &AkortDaemon, reviewer: &str, round: u32) -> Result<(), tonic::Code> {
    let reviewer = reviewer.to_owned();
    daemon.read(move |s| {
        let slot = s
            .get::<v1::PlanNode>(ids::NODE_MAP_VIEW)
            .and_then(|node| node.review_slot_id.clone())
            .expect("lane slot");
        let actor = crate::daemon::Actor::agent(
            "tok-review-round",
            reviewer.as_str(),
            "reviewer",
            ids::MISSION_LIVE,
            s.internal.missions[ids::MISSION_LIVE].owner_epoch,
            s.tables.pins.get(&reviewer).map_or(0, |pin| pin.generation),
        );
        akort_daemon_authz::authz::authorize_command_with_sql(
            None,
            s,
            &actor,
            &akort_daemon_authz::authz::CommandAction::ReviewSubmit {
                reviewed_sha: "sha-1".into(),
                review_slot_id: slot,
                review_round: round,
                verdict: Some(v1::ReviewVerdict::default()),
            },
            &v1::Target {
                node_id: Some(ids::NODE_MAP_VIEW.into()),
                ..Default::default()
            },
        )
        .map_err(|status| status.code())
    })
}

#[tokio::test]
async fn replaced_reviewer_cannot_submit_for_its_slot() {
    let (daemon, dir) = seeded_daemon("spawn-review-replaced");
    pin_like_coordinator(&daemon, &[ids::AGENT_CLIENT]).await;
    let spawn = || {
        review_spawn(
            ids::AGENT_CLIENT,
            v1::SpawnAction::RequestReview,
            ids::NODE_MAP_VIEW,
        )
    };
    let old = submit_spawn(&daemon, spawn()).await.result.expect("old").id;
    let failed = old.clone();
    daemon
        .host(move |tx| {
            akort_daemon_mission::mission::completion::finish(tx, &failed, AgentState::Failed, None)
        })
        .await
        .expect("host")
        .expect("fail the reviewer");
    let new = submit_spawn(&daemon, spawn()).await.result.expect("new").id;
    assert_ne!(new, old, "a failed holder must be replaced, not reused");
    assert_eq!(
        submit_review_as(&daemon, &old, 1),
        Err(tonic::Code::PermissionDenied)
    );
    assert_eq!(
        submit_review_as(&daemon, &old, 2),
        Err(tonic::Code::PermissionDenied)
    );
    assert_eq!(submit_review_as(&daemon, &new, 2), Ok(()));
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn task_ref_review_spawn_queues_body_then_binding_notice() {
    let (daemon, dir) = seeded_daemon("spawn-review-task-ref");
    let stage_target = fresh_spawn("reviewer", 0, v1::SpawnAction::RequestReview)
        .meta
        .and_then(|meta| meta.target)
        .expect("target");
    let review = |task_ref: v1::Ref, head_sha: &str| {
        let mut request = fresh_spawn("reviewer", 0, v1::SpawnAction::RequestReview);
        request.lane_id = ids::NODE_MAP_VIEW.into();
        request.head_sha = head_sha.into();
        request.task_ref = Some(task_ref);
        request
    };
    let stage = || async {
        let request = stage_task(stage_target.clone(), "sealed body");
        let task = v1::Ref {
            kind: STAGED_BATCH_KIND.into(),
            id: request.batch_id.clone(),
            ..Default::default()
        };
        let receipt = daemon
            .submit(&crate::daemon::Actor::owner(), request)
            .await
            .expect("stage");
        assert_ne!(phase(&receipt), Some(v1::ReceiptPhase::Rejected));
        task
    };
    let first = submit_spawn(&daemon, review(stage().await, "sha-1")).await;
    assert_eq!(rejected_with(&first), None, "{first:?}");
    let reviewer = first.result.expect("reviewer ref").id;
    let second = submit_spawn(&daemon, review(stage().await, "sha-2")).await;
    assert_eq!(rejected_with(&second), None, "{second:?}");
    assert_eq!(second.result.expect("reviewer ref").id, reviewer);
    let (binding, queued) = daemon.read(|s| {
        (
            s.internal.agents[&reviewer].review_binding.clone(),
            thread_queue(s, &reviewer),
        )
    });
    let slot = binding.expect("review binding").review_slot_id;
    let lane = ids::NODE_MAP_VIEW;
    assert_eq!(
        queued,
        vec![
            "sealed body".to_owned(),
            format!(
                "Review binding: lane_id={lane}, head_sha=sha-1, review_slot_id={slot}, review_round=1"
            ),
            "sealed body".to_owned(),
            format!(
                "Review binding: lane_id={lane}, head_sha=sha-2, review_slot_id={slot}, review_round=2"
            ),
        ]
    );
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

/// T4: a reviewer that finished round one takes round two in the same thread and on the same pin.
#[tokio::test]
async fn a_done_reviewer_takes_the_next_round() {
    let (daemon, dir) = seeded_daemon("spawn-review-done");
    let review = |head_sha: &str, text: &str| {
        let mut request = fresh_spawn("reviewer", 0, v1::SpawnAction::RequestReview);
        request.lane_id = ids::NODE_MAP_VIEW.into();
        request.head_sha = head_sha.into();
        request.task_text = Some(text.into());
        request
    };
    let first = submit_spawn(&daemon, review("sha-1", "round one")).await;
    let reviewer = first.result.expect("reviewer").id;
    let pin = daemon.read(|s| s.get::<v1::Pin>(&reviewer).cloned());
    assert!(pin.is_some());
    let id = reviewer.clone();
    daemon
        .host(move |tx| {
            // Round one was delivered and its turn has ended.
            tx.sql
                .execute(
                    "UPDATE outbox SET state = 'done' WHERE kind = 'send_agent' AND target_id = ?1",
                    [&id],
                )
                .map_err(|_| issue(IssueCode::Unsupported))?;
            let thread = tx.get::<v1::Agent>(&id).expect("agent").thread_id.clone();
            let items = tx.rows::<v1::QueueItem>().values();
            let delivered: Vec<String> = items
                .filter(|item| item.thread_id == thread)
                .map(|item| ref_id(&item.r#ref))
                .collect();
            for item in delivered {
                tx.internal().queued_send_meta.remove(&item);
                tx.remove::<v1::QueueItem>(&item);
            }
            akort_daemon_mission::mission::completion::finish(tx, &id, AgentState::Done, None)
        })
        .await
        .expect("host")
        .expect("finish round one");

    let second = submit_spawn(&daemon, review("sha-2", "round two")).await;
    assert_eq!(rejected_with(&second), None, "{second:?}");
    assert_eq!(second.result.expect("reviewer").id, reviewer);
    let (state, round, claimed, pin_now) = daemon.read(|s| {
        let agent = &s.tables.agents[&reviewer];
        let items = s.tables.queue_items.values();
        let claimed: Vec<bool> = items
            .filter(|item| item.thread_id == agent.thread_id)
            .map(|item| item.claim_id.is_some())
            .collect();
        let binding = s.internal.agents[&reviewer].review_binding.as_ref();
        let round = binding.map(|binding| binding.round);
        let pin = s.get::<v1::Pin>(&reviewer).cloned();
        (agent_state(agent), round, claimed, pin)
    });
    assert_eq!(state, Some(AgentState::Running));
    assert_eq!((round, claimed), (Some(2), vec![true]), "round two starts");
    assert_eq!(pin_now, pin);
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}
