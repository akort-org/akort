//! A child spawned while no account is free: what starts it, and what a message to it does meanwhile.

use akort_daemon_mission::mission::blockers;
use akort_proto::v1::SendDeliveryMode as Mode;

use super::*;
use crate::daemon::Actor;
use crate::state::AgentMeta;

const CLAUDE: [&str; 2] = [ids::ACCOUNT_CLAUDE_TEAM, ids::ACCOUNT_CLAUDE_MAX];
const QUEUED_MODES: [Option<Mode>; 3] = [None, Some(Mode::Auto), Some(Mode::Queue)];

async fn host(daemon: &AkortDaemon, body: impl FnOnce(&mut Tx) + Send + 'static) {
    let done = daemon.host(move |tx| {
        body(tx);
        Ok(())
    });
    done.await.expect("host").expect("host tx");
}

/// Every account of the coordinator's pool, the one its children inherit; the other providers stay free.
async fn set_health(daemon: &AkortDaemon, health: v1::AccountHealth) {
    host(daemon, move |tx| {
        for key in CLAUDE {
            let mut account = tx.get::<v1::Account>(key).cloned().expect("account");
            account.health = Some(health as i32);
            tx.put(account);
        }
        if health == v1::AccountHealth::Healthy {
            for key in CLAUDE {
                blockers::account_usable_again(tx, key);
            }
        }
    })
    .await;
}

async fn spawn_child(daemon: &AkortDaemon, task: Option<&str>) -> String {
    let mut request = fresh_spawn("implementer", 1, v1::SpawnAction::Implement);
    request.task_text = task.map(str::to_owned);
    let receipt = submit_spawn(daemon, request).await;
    assert_eq!(rejected_with(&receipt), None, "{receipt:?}");
    receipt.result.expect("child").id
}

async fn waiter(daemon: &AkortDaemon, task: Option<&str>) -> String {
    set_health(daemon, v1::AccountHealth::Unhealthy).await;
    let child = spawn_child(daemon, task).await;
    assert_eq!(state(daemon, &child), Some(AgentState::Queued));
    assert!(meta(daemon, &child).spawn_route.is_some());
    child
}

fn state(daemon: &AkortDaemon, agent: &str) -> Option<AgentState> {
    daemon.read(|s| s.get::<v1::Agent>(agent).and_then(agent_state))
}

fn meta(daemon: &AkortDaemon, agent: &str) -> AgentMeta {
    daemon.read(|s| s.internal.agents[agent].clone())
}

fn harness(daemon: &AkortDaemon, agent: &str) -> Option<String> {
    daemon.read(|s| {
        let pin = s.get::<v1::Pin>(agent)?;
        pin.route.as_ref().map(|route| route.harness_key.clone())
    })
}

/// The agent's queue in order, as `(text, claimed)`; nothing in it may be held.
fn queue(daemon: &AkortDaemon, agent: &str) -> Vec<(String, bool)> {
    daemon.read(|s| {
        let thread = &s.get::<v1::Agent>(agent).expect("agent").thread_id;
        let mut items: Vec<_> = s.rows::<v1::QueueItem>().values().collect();
        items.retain(|item| &item.thread_id == thread);
        items.sort_by(|a, b| a.order_key.cmp(&b.order_key));
        assert!(items.iter().all(|item| !item.held));
        items
            .into_iter()
            .map(|item| (item.text_preview.clone(), item.claim_id.is_some()))
            .collect()
    })
}

async fn sends_to(daemon: &AkortDaemon, agent: &str) -> i64 {
    let agent = agent.to_owned();
    let count = "SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND target_id = ?1";
    daemon
        .query_ledger(move |conn| Ok(conn.query_row(count, [agent], |row| row.get(0))?))
        .await
        .expect("count")
}

fn command(target: v1::Target) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: uuid::Uuid::now_v7().to_string(),
        device_id: "desktop-local".into(),
        target: Some(target),
        ..Default::default()
    })
}

fn target(daemon: &AkortDaemon, agent: &str) -> v1::Target {
    let thread = daemon.read(|s| s.get::<v1::Agent>(agent).expect("agent").thread_id.clone());
    v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        thread_id: Some(thread),
        entity_id: Some(agent.to_owned()),
        ..Default::default()
    }
}

async fn send(
    daemon: &AkortDaemon,
    agent: &str,
    mode: Option<Mode>,
    expected_turn_id: Option<String>,
) -> v1::Receipt {
    let owner = Actor::owner();
    let body = stage_task(target(daemon, agent), "message");
    let staged = daemon.submit(&owner, body).await.expect("stage");
    let request = v1::SendRequest {
        meta: command(target(daemon, agent)),
        message_ref: staged.result,
        delivery_mode: mode.map(|mode| mode as i32),
        expected_turn_id,
        ..Default::default()
    };
    daemon.submit(&owner, request).await.expect("send")
}

async fn stop(daemon: &AkortDaemon, agent: &str) {
    let request = v1::StopAgentRequest {
        meta: command(target(daemon, agent)),
        ..Default::default()
    };
    let stopped = daemon.submit(&Actor::owner(), request).await.expect("stop");
    assert_eq!(rejected_with(&stopped), None, "{stopped:?}");
    assert_eq!(state(daemon, agent), Some(AgentState::Stopped));
}

async fn resume(daemon: &AkortDaemon, agent: &str) {
    let request = v1::ResumeAgentRequest {
        meta: command(target(daemon, agent)),
        ..Default::default()
    };
    let resumed = daemon.submit(&Actor::owner(), request).await;
    let resumed = resumed.expect("resume");
    assert_eq!(rejected_with(&resumed), None, "{resumed:?}");
}

/// The queue of a waiter with the message behind its task, none of it started.
fn unstarted(task: Option<&str>) -> Vec<(String, bool)> {
    let texts = task.into_iter().chain(["message"]);
    texts.map(|text| (text.to_owned(), false)).collect()
}

/// An account frees: the first item starts on the spawn's own provider, the rest waits its turn.
async fn assert_starts_in_order(daemon: &AkortDaemon, child: &str, task: Option<&str>) {
    set_health(daemon, v1::AccountHealth::Healthy).await;
    let mut expected = unstarted(task);
    expected[0].1 = true;
    assert_eq!(queue(daemon, child), expected);
    assert_eq!(state(daemon, child), Some(AgentState::Running));
    assert_eq!(harness(daemon, child).as_deref(), Some(ids::HARNESS_CLAUDE));
    assert_eq!(sends_to(daemon, child).await, 1);
    assert_eq!(meta(daemon, child).spawn_route, None);
}

/// T1, up to the outbox.
#[tokio::test]
async fn a_pinned_child_with_a_task_starts_in_its_spawn() {
    let (daemon, dir) = seeded_daemon("waiter-pinned");
    let child = spawn_child(&daemon, Some("task")).await;
    assert_eq!(state(&daemon, &child), Some(AgentState::Running));
    assert_eq!(queue(&daemon, &child), [("task".to_owned(), true)]);
    assert_eq!(sends_to(&daemon, &child).await, 1);
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_waiting_child_without_a_task_gets_its_account_and_waits() {
    let (daemon, dir) = seeded_daemon("waiter-no-task");
    let child = waiter(&daemon, None).await;
    set_health(&daemon, v1::AccountHealth::Healthy).await;
    assert_eq!(state(&daemon, &child), Some(AgentState::Waiting));
    assert_eq!(
        harness(&daemon, &child).as_deref(),
        Some(ids::HARNESS_CLAUDE)
    );
    assert_eq!(sends_to(&daemon, &child).await, 0);
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

/// T34.
#[tokio::test]
async fn a_message_to_a_waiting_child_queues_behind_its_task() {
    for mode in QUEUED_MODES.into_iter().chain([Some(Mode::Restart)]) {
        let (daemon, dir) = seeded_daemon("waiter-send");
        let child = waiter(&daemon, Some("task")).await;
        let sent = send(&daemon, &child, mode, None).await;
        assert_eq!(sent.issue, None, "{mode:?}");
        assert_eq!(sent.result.expect("queue item").kind, "queue", "{mode:?}");
        assert_eq!(harness(&daemon, &child), None, "{mode:?}: no other route");
        assert_eq!(sends_to(&daemon, &child).await, 0, "{mode:?}");
        assert_eq!(queue(&daemon, &child), unstarted(Some("task")), "{mode:?}");
        assert_starts_in_order(&daemon, &child, Some("task")).await;
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// T50: a message never lifts the stop, and runs after the resume, behind the task.
#[tokio::test]
async fn a_message_to_a_stopped_waiter_runs_after_the_resume() {
    for task in [Some("task"), None] {
        for mode in QUEUED_MODES {
            let (daemon, dir) = seeded_daemon("waiter-stopped");
            let child = waiter(&daemon, task).await;
            stop(&daemon, &child).await;
            let sent = send(&daemon, &child, mode, None).await;
            assert_eq!(sent.issue, None, "{task:?} {mode:?}");
            assert_eq!(state(&daemon, &child), Some(AgentState::Stopped));
            assert!(meta(&daemon, &child).explicit_stop);
            assert_eq!(queue(&daemon, &child), unstarted(task));
            resume(&daemon, &child).await;
            assert_eq!(state(&daemon, &child), Some(AgentState::Queued));
            assert_eq!(sends_to(&daemon, &child).await, 0);
            assert_starts_in_order(&daemon, &child, task).await;
            drop(daemon);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// T50.
#[tokio::test]
async fn a_restart_message_lifts_the_stop_of_a_waiter() {
    for task in [Some("task"), None] {
        let (daemon, dir) = seeded_daemon("waiter-restart");
        let child = waiter(&daemon, task).await;
        stop(&daemon, &child).await;
        let sent = send(&daemon, &child, Some(Mode::Restart), None).await;
        assert_eq!(sent.issue, None, "{task:?}");
        assert_eq!(state(&daemon, &child), Some(AgentState::Queued));
        assert!(!meta(&daemon, &child).explicit_stop);
        assert_eq!(queue(&daemon, &child), unstarted(task));
        assert_eq!(sends_to(&daemon, &child).await, 0);
        assert_starts_in_order(&daemon, &child, task).await;
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// T50: refused messages leave the agent's row, its stop mark and its queue as they were.
#[tokio::test]
async fn a_steer_or_an_obsolete_turn_changes_nothing() {
    for stopped in [true, false] {
        let (daemon, dir) = seeded_daemon("waiter-refused");
        let child = waiter(&daemon, Some("task")).await;
        if stopped {
            stop(&daemon, &child).await;
        }
        let snapshot = || {
            let row = daemon.read(|s| s.get::<v1::Agent>(&child).cloned());
            (row, meta(&daemon, &child), queue(&daemon, &child))
        };
        let before = snapshot();
        let steer = send(&daemon, &child, Some(Mode::Steer), None).await;
        assert_eq!(rejected_with(&steer), Some(IssueCode::GateBlocked));
        let reason = steer.issue.and_then(|issue| issue.provider);
        assert_eq!(
            reason.expect("reason").reason_code,
            "this agent has not started yet; send a normal message and it will be queued"
        );
        assert_eq!(snapshot(), before);
        for mode in [Mode::Steer, Mode::Restart] {
            for turn in ["turn-old".to_owned(), before.1.turn_id.clone()] {
                let stale = send(&daemon, &child, Some(mode), Some(turn)).await;
                assert_eq!(
                    rejected_with(&stale),
                    Some(IssueCode::StaleTurn),
                    "{mode:?}"
                );
                assert_eq!(snapshot(), before, "{mode:?}");
            }
        }
        assert_eq!(sends_to(&daemon, &child).await, 0);
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// T50: in a paused mission a message queues, but a restart is refused and queues nothing.
#[tokio::test]
async fn a_paused_mission_queues_messages_and_refuses_a_restart() {
    let (daemon, dir) = seeded_daemon("waiter-paused");
    let child = waiter(&daemon, Some("task")).await;
    let revision = daemon.read(|s| {
        let mission = s.get::<v1::Mission>(ids::MISSION_LIVE).expect("mission");
        mission.r#ref.as_ref().expect("ref").revision
    });
    let mut meta = command(v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        mission_id: Some(ids::MISSION_LIVE.into()),
        ..Default::default()
    });
    meta.as_mut().expect("meta").expected_revision = revision;
    let request = v1::PauseTreeRequest { meta };
    let paused = daemon.submit(&Actor::owner(), request).await;
    assert_eq!(rejected_with(&paused.expect("pause")), None);

    let before = queue(&daemon, &child);
    let refused = send(&daemon, &child, Some(Mode::Restart), None).await;
    assert_eq!(rejected_with(&refused), Some(IssueCode::GateBlocked));
    assert_eq!(queue(&daemon, &child), before);
    let sent = send(&daemon, &child, None, None).await;
    assert_eq!(sent.issue, None);
    set_health(&daemon, v1::AccountHealth::Healthy).await;
    assert_eq!(queue(&daemon, &child), unstarted(Some("task")));
    assert_eq!(harness(&daemon, &child), None);
    assert_eq!(sends_to(&daemon, &child).await, 0);
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}
