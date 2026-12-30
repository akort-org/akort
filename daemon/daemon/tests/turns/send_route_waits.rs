//! A Send that waits for a route is delivered exactly once when the route lands, and nothing jumps ahead of it.

use std::sync::Arc;

use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1::{self, SendDeliveryMode as Mode};

use super::chat_ux_trio_r2_recheck::{Rig, tgt};
use super::send_auto_pin::{
    Thread, connect_only, create, create_unpinned, forget_policies, host, route_of, send_text,
};
use crate::common::{
    self, TestDir, assert_accepted, assert_rejected, clock, entity, local, meta, mission, owner,
};

fn claude(model: &str) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: ids::ENV_LOCAL.into(),
        harness_key: ids::HARNESS_CLAUDE.into(),
        model_key: model.into(),
        pool_key: ids::POOL_CLAUDE.into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    }
}

async fn set_route(d: &AkortDaemon, agent: &str, model: &str) -> v1::Receipt {
    let request = v1::SetAgentRouteRequest {
        meta: meta(entity(agent), 0),
        agent_id: agent.into(),
        target_route: Some(claude(model)),
        context_policy: Some(v1::ContextPolicy::Keep as i32),
        apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
        expected_generation: 0,
        target_account_key: None,
    };
    d.submit(&owner(), request).await.unwrap()
}

async fn claude_health(d: &AkortDaemon, health: v1::AccountHealth) {
    host(d, move |tx| {
        for key in [ids::ACCOUNT_CLAUDE_TEAM, ids::ACCOUNT_CLAUDE_MAX] {
            let mut account = tx.get::<v1::Account>(key).cloned().unwrap();
            account.health = Some(health as i32);
            tx.put(account);
        }
    })
    .await;
}

fn open_card(d: &AkortDaemon, agent: &str) -> (String, v1::ModelApprovalBinding) {
    d.read(|s| {
        s.rows::<v1::OwnerRequest>()
            .values()
            .find_map(|request| match &request.body {
                Some(v1::owner_request::Body::ModelApproval(card))
                    if request.source_id == agent && request.resolution.is_none() =>
                {
                    let id = request.r#ref.as_ref()?.id.clone();
                    Some((id, card.binding.clone()?))
                }
                _ => None,
            })
            .expect("an open model card")
    })
}

/// Runs every turn that is due and returns the texts the runtime received, oldest first.
async fn run_all(d: &Arc<AkortDaemon>, rig: &Rig, agent: &str) -> Vec<String> {
    for _ in 0..4 {
        let report = d
            .drain_agent_outbox_gated(&rig.4, rig.2.clone())
            .await
            .unwrap();
        if report.settled > 0 && d.read(|s| s.internal.agents[agent].active_attempt.is_some()) {
            rig.settle(agent).await;
        }
        rig.2.join_resumes().await;
    }
    rig.1
        .delivered_turns()
        .iter()
        .map(|turn| turn.text.clone())
        .collect()
}

fn assert_delivered(texts: &[String], expected: &[&str]) {
    assert_eq!(texts.len(), expected.len(), "{texts:?}");
    for (text, expected) in texts.iter().zip(expected) {
        assert!(text.contains(expected), "{expected} in {texts:?}");
    }
}

/// An unpinned thread whose Owner picked a scarce model, then sent while its card was open.
async fn waiting_on_card(d: &AkortDaemon) -> Thread {
    forget_policies(d).await;
    let thread = create_unpinned(d).await;
    connect_only(d, &[ids::HARNESS_CLAUDE]).await;
    assert_accepted(&set_route(d, &thread.agent, "gpt-6.3-astra").await);
    let sent = send_text(d, &thread, "WAITS_FOR_CARD", Some(Mode::Auto), false).await;
    assert_accepted(&sent);
    assert_eq!(route_of(d, &thread.agent), None, "the wait picks no route");
    thread
}

#[tokio::test]
async fn a_send_behind_a_model_card_runs_once_when_the_owner_approves() {
    let dir = TestDir::new("waits-approved");
    let d = common::open_seeded(&dir, clock());
    let thread = waiting_on_card(&d).await;
    let (request_id, binding) = open_card(&d, &thread.agent);
    let approve = v1::ApproveModelRequest {
        meta: meta(local(), 0),
        request_id,
        binding: Some(binding),
    };
    assert_accepted(&d.submit(&owner(), approve).await.unwrap());
    let (_, model) = route_of(&d, &thread.agent).expect("approved route");
    assert_eq!(model, "gpt-6.3-astra");
    let rig = Rig::new(&d);
    let texts = run_all(&d, &rig, &thread.agent).await;
    assert_delivered(&texts, &["WAITS_FOR_CARD"]);
}

#[tokio::test]
async fn a_send_behind_a_denied_card_runs_once_when_the_owner_picks_another_model() {
    let dir = TestDir::new("waits-denied");
    let d = common::open_seeded(&dir, clock());
    let thread = waiting_on_card(&d).await;
    let deny = v1::DenyModelRequest {
        meta: meta(local(), 0),
        request_id: open_card(&d, &thread.agent).0,
    };
    assert_accepted(&d.submit(&owner(), deny).await.unwrap());
    assert_accepted(&set_route(&d, &thread.agent, ids::MODEL_CLAUDE_OPUS).await);
    let rig = Rig::new(&d);
    let texts = run_all(&d, &rig, &thread.agent).await;
    assert_delivered(&texts, &["WAITS_FOR_CARD"]);
}

async fn stop_and_resume(d: &AkortDaemon, agent: &str, while_stopped: impl AsyncFnOnce()) {
    let stop = v1::StopAgentRequest {
        meta: meta(entity(agent), 0),
        turn_id: String::new(),
    };
    assert_accepted(&d.submit(&owner(), stop).await.unwrap());
    while_stopped().await;
    let resume = v1::ResumeAgentRequest {
        meta: meta(entity(agent), 0),
        ..Default::default()
    };
    assert_accepted(&d.submit(&owner(), resume).await.unwrap());
}

#[tokio::test]
async fn a_resumed_agent_is_idle_and_runs_the_next_send_at_once() {
    for mode in [Mode::Auto, Mode::Queue, Mode::Restart] {
        let dir = TestDir::new("waits-resumed");
        let d = common::open_seeded(&dir, clock());
        connect_only(&d, &[ids::HARNESS_CLAUDE]).await;
        let thread = create(&d).await;
        stop_and_resume(&d, &thread.agent, async || {}).await;
        assert!(route_of(&d, &thread.agent).is_some(), "the re-pin landed");
        assert_accepted(&send_text(&d, &thread, "AFTER_RESUME", Some(mode), false).await);
        let rig = Rig::new(&d);
        let texts = run_all(&d, &rig, &thread.agent).await;
        assert_delivered(&texts, &["AFTER_RESUME"]);
    }
}

#[tokio::test]
async fn sends_across_a_refused_repin_each_run_once_after_it_lands() {
    let dir = TestDir::new("waits-repin");
    let d = common::open_seeded(&dir, clock());
    connect_only(&d, &[ids::HARNESS_CLAUDE]).await;
    let thread = create(&d).await;
    stop_and_resume(&d, &thread.agent, async || {
        claude_health(&d, v1::AccountHealth::Unhealthy).await;
        let sent = send_text(&d, &thread, "WHILE_STOPPED", None, false).await;
        assert_accepted(&sent);
    })
    .await;
    assert_eq!(route_of(&d, &thread.agent), None);
    let waiting = send_text(&d, &thread, "WHILE_UNPINNED", Some(Mode::Auto), false).await;
    assert_accepted(&waiting);
    let rig = Rig::new(&d);
    assert_delivered(&run_all(&d, &rig, &thread.agent).await, &[]);

    claude_health(&d, v1::AccountHealth::Healthy).await;
    let last = send_text(&d, &thread, "AFTER_RECOVERY", Some(Mode::Auto), false).await;
    assert_accepted(&last);
    assert!(route_of(&d, &thread.agent).is_some());
    let texts = run_all(&d, &rig, &thread.agent).await;
    let expected = ["WHILE_STOPPED", "WHILE_UNPINNED", "AFTER_RECOVERY"];
    assert_delivered(&texts, &expected);
}

#[tokio::test]
async fn an_install_that_fails_midway_rejects_the_send_and_leaves_no_pin() {
    let dir = TestDir::new("waits-install-error");
    let d = common::open_seeded(&dir, clock());
    connect_only(&d, &[ids::HARNESS_CLAUDE]).await;
    let thread = create(&d).await;
    stop_and_resume(&d, &thread.agent, async || {
        claude_health(&d, v1::AccountHealth::Unhealthy).await;
        let sent = send_text(&d, &thread, "WHILE_STOPPED", None, false).await;
        assert_accepted(&sent);
    })
    .await;
    claude_health(&d, v1::AccountHealth::Healthy).await;
    host(&d, |tx| {
        let broken = "CREATE TRIGGER no_restamp BEFORE UPDATE OF payload ON outbox
             BEGIN SELECT RAISE(ABORT, 'broken'); END";
        tx.sql().execute_batch(broken).unwrap();
    })
    .await;
    let failed = send_text(&d, &thread, "NEVER", Some(Mode::Auto), false).await;
    assert_rejected(&failed, v1::IssueCode::Unsupported);
    assert_eq!(route_of(&d, &thread.agent), None);
}

#[tokio::test]
async fn a_parked_spawn_runs_its_own_task_before_the_owners_sends() {
    let dir = TestDir::new("waits-spawn");
    let d = common::open_seeded(&dir, clock());
    forget_policies(&d).await;
    host(&d, |tx| {
        tx.put(v1::FallbackPolicy {
            r#ref: Some(tx.make_ref("policies", "policy-implementer", 1)),
            scope: Some(v1::fallback_policy::Scope::RoleKey("implementer".into())),
            primary: Some(claude(ids::MODEL_CLAUDE_OPUS)),
            ..Default::default()
        });
    })
    .await;
    connect_only(&d, &[]).await;
    claude_health(&d, v1::AccountHealth::Unhealthy).await;
    let spawn = v1::SpawnRequest {
        meta: meta(mission(ids::MISSION_LIVE), 0),
        parent_id: ids::AGENT_COORDINATOR.into(),
        role_key: "implementer".into(),
        owned_files: vec!["src/f0.rs".into()],
        action: Some(v1::SpawnAction::Implement as i32),
        task_text: Some("SPAWN_TASK".into()),
        ..Default::default()
    };
    let spawned = d.submit(&owner(), spawn).await.unwrap();
    assert_accepted(&spawned);
    let agent = spawned.result.unwrap().id;
    let (state, thread_id) = d.read(|s| {
        let row = s.get::<v1::Agent>(&agent).unwrap();
        (row.state, row.thread_id.clone())
    });
    assert_eq!(state, Some(v1::AgentState::Queued as i32));
    let thread = Thread {
        target: tgt(ids::MISSION_LIVE, &thread_id, &agent),
        mission: ids::MISSION_LIVE.into(),
        thread: thread_id,
        agent,
    };
    // The spawn's own task is queued already, so this Auto queues behind it.
    let queued = send_text(&d, &thread, "QUEUED_EARLY", Some(Mode::Auto), false).await;
    assert_accepted(&queued);
    assert_eq!(route_of(&d, &thread.agent), None);

    connect_only(&d, &[ids::HARNESS_CLAUDE]).await;
    claude_health(&d, v1::AccountHealth::Healthy).await;
    let sent = send_text(&d, &thread, "OWNER_SEND", Some(Mode::Auto), false).await;
    assert_accepted(&sent);
    let rig = Rig::new(&d);
    let texts = run_all(&d, &rig, &thread.agent).await;
    assert_delivered(&texts, &["SPAWN_TASK", "QUEUED_EARLY", "OWNER_SEND"]);
}
