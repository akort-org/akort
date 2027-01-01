//! A mission created with a goal runs it as its root agent's first owner turn, once, or is refused whole.

use std::sync::Arc;

use akort_daemon_kernel::error::{NO_ROUTE_REASON, ROUTES_BUSY_REASON};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1::{self, AgentState, SendDeliveryMode as Mode};

use super::chat_ux_trio_r2_recheck::{Rig, tgt};
use super::send_auto_pin::{Thread, connect_only, host, markers, reason, send};
use crate::common::{
    self, TestDir, assert_accepted, assert_rejected, clock, count, local, meta, owner, phase,
    shutdown,
};

const GOAL: &str = "Fix the login page";

fn request(goal: &str) -> v1::CreateMissionRequest {
    let project = v1::Target {
        project_id: Some(ids::PROJECT_ATLAS.into()),
        ..local()
    };
    v1::CreateMissionRequest {
        meta: meta(project, 0),
        goal: goal.into(),
        title: Some(goal.into()),
        runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
        interaction_mode: Some(v1::InteractionMode::Default as i32),
        worktree_policy: Some(v1::WorktreePolicy::SharedCheckout as i32),
        ..Default::default()
    }
}

fn route_to(model: &str) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: ids::ENV_LOCAL.into(),
        harness_key: ids::HARNESS_CLAUDE.into(),
        model_key: model.into(),
        pool_key: ids::POOL_CLAUDE.into(),
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        ..Default::default()
    }
}

async fn submit(d: &AkortDaemon, request: &v1::CreateMissionRequest) -> v1::Receipt {
    d.submit(&owner(), request.clone()).await.unwrap()
}

fn thread_of(d: &AkortDaemon, created: &v1::Receipt) -> Thread {
    assert_eq!(phase(created), v1::ReceiptPhase::Completed);
    let result = created.result.as_ref().unwrap();
    // Created at 1, then stamped as a person's work, which a later Stop is checked against.
    assert_eq!((result.kind.as_str(), result.revision), ("missions", 2));
    let mission = result.id.clone();
    let stored = d.read(|s| s.get::<v1::Mission>(&mission).unwrap().r#ref.clone());
    assert_eq!(stored.as_ref(), Some(result));
    let (agent, thread) = d.read(|s| {
        let agent = s.get::<v1::Mission>(&mission).unwrap().root_id.clone();
        let thread = s.get::<v1::Agent>(&agent).unwrap().thread_id.clone();
        (agent, thread)
    });
    let target = tgt(&mission, &thread, &agent);
    Thread {
        agent,
        thread,
        mission,
        target,
    }
}

async fn claude_only(dir: &TestDir) -> Arc<AkortDaemon> {
    let d = common::open_seeded(dir, clock());
    connect_only(&d, &[ids::HARNESS_CLAUDE]).await;
    d
}

fn state(d: &AkortDaemon, thread: &Thread) -> Option<AgentState> {
    let raw = d.read(|s| s.get::<v1::Agent>(&thread.agent).unwrap().state);
    raw.and_then(|raw| AgentState::try_from(raw).ok())
}

fn counts(d: &AkortDaemon, thread: &Thread) -> (u64, u64) {
    let counts = d.read(|s| s.get::<v1::Mission>(&thread.mission).unwrap().counts);
    counts.map(|c| (c.waiting, c.running)).unwrap()
}

/// The thread's text rows as `(turn id, text)`.
fn texts(d: &AkortDaemon, thread: &Thread) -> Vec<(String, String)> {
    let rows = d.transcript_rows(&thread.thread).expect("rows");
    let texts = rows.iter().filter_map(|item| match &item.body {
        Some(v1::transcript_item::Body::Text(text)) => {
            Some((item.turn_id.clone(), text.text.clone()))
        }
        _ => None,
    });
    texts.collect()
}

fn sends(d: &AkortDaemon, thread: &Thread) -> i64 {
    let agent = &thread.agent;
    count(
        d,
        &format!("SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND target_id = '{agent}'"),
    )
}

#[tokio::test]
async fn a_goal_runs_as_one_turn_and_leaves_the_create_receipt_alone() {
    let dir = TestDir::new("goal-runs");
    let d = claude_only(&dir).await;
    let request = request(GOAL);
    let created = submit(&d, &request).await;
    let thread = thread_of(&d, &created);
    assert_eq!(state(&d, &thread), Some(AgentState::Waiting));
    assert_eq!(counts(&d, &thread), (1, 0));
    assert_eq!(sends(&d, &thread), 1);
    let turn = format!("turn-{}-1", thread.agent);
    assert_eq!(texts(&d, &thread), [(turn.clone(), GOAL.to_owned())]);
    let (title, locked, reserved) = d.read(|s| {
        let mission = s.get::<v1::Mission>(&thread.mission).unwrap();
        let reserved = s.internal.missions[&thread.mission].auto_title_reserved;
        (
            mission.title.clone(),
            mission.title_locked_by_user,
            reserved,
        )
    });
    assert_eq!((title.as_str(), locked, reserved), (GOAL, true, false));

    let rig = Rig::new(&d);
    rig.drain().await;
    assert_eq!(state(&d, &thread), Some(AgentState::Running));
    assert_eq!(counts(&d, &thread), (0, 1));
    assert_eq!(rig.1.delivered_turns().len(), 1);
    assert_eq!(texts(&d, &thread).len(), 1);
    let (turn_id, generation) = d.read(|s| {
        let meta = &s.internal.agents[&thread.agent];
        (meta.turn_id.clone(), meta.turn_generation)
    });
    assert_eq!((turn_id, generation), (turn, 2), "one turn started");

    let replayed = submit(&d, &request).await;
    assert_eq!(phase(&replayed), v1::ReceiptPhase::Completed);
    assert_eq!(replayed.result, created.result);
    assert_eq!(sends(&d, &thread), 1, "a replay runs nothing again");

    rig.settle(&thread.agent).await;
    assert_eq!(state(&d, &thread), Some(AgentState::Waiting));
}

#[tokio::test]
async fn an_explicit_route_is_pinned_before_the_goal_runs() {
    let dir = TestDir::new("goal-route");
    let d = claude_only(&dir).await;
    let route = route_to(ids::MODEL_CLAUDE_OPUS);
    let with_route = v1::CreateMissionRequest {
        initial_route: Some(route.clone()),
        ..request(GOAL)
    };
    let thread = thread_of(&d, &submit(&d, &with_route).await);
    let pinned = d.read(|s| s.get::<v1::Pin>(&thread.agent).unwrap().route.clone());
    assert_eq!(pinned, Some(route));
    let rig = Rig::new(&d);
    rig.drain().await;
    assert_eq!(rig.1.delivered_turns().len(), 1);
}

#[tokio::test]
async fn a_goal_with_no_route_refuses_the_create_and_writes_nothing() {
    let dir = TestDir::new("goal-refused");
    let d = common::open_seeded(&dir, clock());
    connect_only(&d, &[]).await;
    let facts = |d: &AkortDaemon| {
        let rows = d.read(|s| {
            [
                s.rows::<v1::Mission>().len(),
                s.rows::<v1::Agent>().len(),
                s.rows::<v1::Stage>().len(),
                s.rows::<v1::Pin>().len(),
                s.rows::<v1::RouteEvent>().len(),
                s.internal.missions.len(),
                s.internal.agents.len(),
            ]
        });
        let transcript = common::agent_transcripts(d).len();
        (rows, transcript, count(d, "SELECT COUNT(*) FROM outbox"))
    };
    let before = facts(&d);
    let refused = submit(&d, &request(GOAL)).await;
    assert_rejected(&refused, v1::IssueCode::GateBlocked);
    assert_eq!(reason(&refused), NO_ROUTE_REASON);
    assert_eq!(refused.result, None);
    assert_eq!(facts(&d), before);

    let untitled = v1::CreateMissionRequest {
        goal: String::new(),
        ..request("Untitled")
    };
    let thread = thread_of(&d, &submit(&d, &untitled).await);
    assert_eq!(sends(&d, &thread), 0, "an empty thread needs no route yet");
}

#[tokio::test]
async fn an_explicit_route_whose_accounts_are_busy_is_refused_with_the_reason() {
    let dir = TestDir::new("goal-busy");
    let d = claude_only(&dir).await;
    host(&d, |tx| {
        let accounts: Vec<_> = tx.rows::<v1::Account>().keys().cloned().collect();
        for key in accounts {
            if let Some(meta) = tx.internal().accounts.get_mut(&key) {
                (meta.aimd_window, meta.aimd_capacity) = (1, 1);
            }
        }
    })
    .await;
    // One launch per Claude account at most, so two goals fill whatever the seed left free.
    for _ in 0..2 {
        submit(&d, &request(GOAL)).await;
    }
    let with_route = v1::CreateMissionRequest {
        initial_route: Some(route_to(ids::MODEL_CLAUDE_OPUS)),
        ..request(GOAL)
    };
    let refused = submit(&d, &with_route).await;
    assert_rejected(&refused, v1::IssueCode::GateBlocked);
    assert_eq!(reason(&refused), ROUTES_BUSY_REASON);
}

#[tokio::test]
async fn a_goal_that_cannot_run_says_so_and_the_thread_stays_usable() {
    let dir = TestDir::new("goal-failed");
    let d = claude_only(&dir).await;
    let request = request(GOAL);
    let created = submit(&d, &request).await;
    let thread = thread_of(&d, &created);
    let set_harness = |harness: &'static str| {
        let agent = thread.agent.clone();
        host(&d, move |tx| {
            let mut pin = tx.get::<v1::Pin>(&agent).cloned().unwrap();
            pin.route.as_mut().unwrap().harness_key = harness.into();
            tx.put(pin);
        })
    };
    set_harness("gone").await;
    let rig = Rig::new(&d);
    let drained = d.drain_agent_outbox_gated(&rig.4, rig.2.clone()).await;
    assert_eq!(drained.unwrap().failed, 1);
    let labels = markers(&d, &thread.thread);
    assert_eq!(labels.len(), 1, "{labels:?}");
    assert!(labels[0].starts_with("Not delivered: "), "{labels:?}");
    assert_eq!(state(&d, &thread), Some(AgentState::Waiting));
    let replayed = submit(&d, &request).await;
    assert_eq!(phase(&replayed), v1::ReceiptPhase::Completed);
    assert_eq!(replayed.result, created.result);

    set_harness(ids::HARNESS_CLAUDE).await;
    assert_accepted(&send(&d, &thread, Some(Mode::Auto), false).await);
    rig.drain().await;
    assert_eq!(state(&d, &thread), Some(AgentState::Running));
    assert_eq!(rig.1.delivered_turns().len(), 1);
}

#[tokio::test]
async fn a_send_during_the_first_turn_waits_for_it_and_then_runs() {
    let dir = TestDir::new("goal-then-send");
    let d = claude_only(&dir).await;
    let thread = thread_of(&d, &submit(&d, &request(GOAL)).await);
    let rig = Rig::new(&d);
    rig.drain().await;
    let queued = send(&d, &thread, Some(Mode::Auto), false).await;
    assert_accepted(&queued);
    assert_eq!(queued.result.unwrap().kind, "queue");
    assert_eq!(sends(&d, &thread), 1);

    rig.settle(&thread.agent).await;
    assert_eq!(sends(&d, &thread), 2, "the end of the turn promotes it");
    rig.drain().await;
    assert_eq!(state(&d, &thread), Some(AgentState::Running));
    assert_eq!(rig.1.delivered_turns().len(), 2);
    let texts: Vec<_> = texts(&d, &thread)
        .into_iter()
        .map(|(_, text)| text)
        .collect();
    assert_eq!(texts, [GOAL, "hello"]);
}

#[tokio::test]
async fn a_restart_before_the_claim_still_runs_the_goal_once() {
    let dir = TestDir::new("goal-restart");
    let d = claude_only(&dir).await;
    let thread = thread_of(&d, &submit(&d, &request(GOAL)).await);
    shutdown(d);

    let d = common::open_plain(&dir, ids::ENV_LOCAL, clock());
    assert_eq!(state(&d, &thread), Some(AgentState::Waiting));
    let rig = Rig::new(&d);
    rig.drain().await;
    assert_eq!(state(&d, &thread), Some(AgentState::Running));
    let again = d.drain_agent_outbox_gated(&rig.4, rig.2.clone()).await;
    assert_eq!(again.unwrap().claimed, 0);
    assert_eq!(rig.1.delivered_turns().len(), 1);
    assert_eq!(texts(&d, &thread).len(), 1);
}
