//! What a parent hears about ended wave members when it is stopped or has ended itself, and when a member ends twice.

use super::*;
use akort_daemon_mission::mission::completion;
use akort_proto::v1::AgentState;

async fn finish(daemon: &AkortDaemon, agent: &str, state: AgentState) {
    let agent = agent.to_owned();
    daemon
        .host(move |tx| completion::finish(tx, &agent, state, None).map(drop))
        .await
        .expect("host")
        .expect("finish");
}

fn state_of(daemon: &AkortDaemon, agent: &str) -> Option<i32> {
    daemon.read(|s| s.get::<v1::Agent>(agent).and_then(|a| a.state))
}

/// Spec 4.4: after the barrier fired, a member that ends again is reported directly.
#[tokio::test]
async fn a_seal_fires_one_barrier_and_a_later_ending_comes_directly() {
    let (_dir, daemon) = seeded_with_pool("wave-seal-once").await;
    let parent = wave_parent(&daemon).await;
    let id = v7();
    assert_accepted(&open_wave(&daemon, &id, &parent, None).await);
    let a = spawn_ok(&daemon, &parent, Some((&id, 1))).await;
    let b = spawn_ok(&daemon, &parent, Some((&id, 1))).await;
    assert_accepted(&stop(&daemon, &a).await);
    assert_accepted(&stop(&daemon, &b).await);

    let unsealed = wave(&daemon, &id);
    assert_eq!(unsealed.finished_count, 2);
    assert!(unsealed.wake_receipt.is_none(), "ALL fired while unsealed");
    assert!(inbox(&daemon, &parent).is_empty());

    assert_accepted(&seal(&daemon, &id, 1).await);
    let results = wave(&daemon, &id)
        .wake_receipt
        .and_then(|r| r.result)
        .expect("child results ref")
        .id;
    let body = daemon.read(|s| {
        s.get::<v1::Chunk>(&format!("{results}/0"))
            .map(|c| String::from_utf8(c.data.clone()).expect("utf8"))
            .expect("results chunk")
    });
    assert!(body.contains(&a) && body.contains(&b), "{body}");
    let barrier = format!("wave_wake:{id}:2");
    assert_eq!(inbox(&daemon, &parent), std::slice::from_ref(&barrier));

    resume(&daemon, &a).await;
    assert_accepted(&stop(&daemon, &a).await);
    assert_eq!(
        inbox(&daemon, &parent),
        [barrier, format!("child_result:{a}:2")],
        "the barrier never fires twice"
    );
    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.dispatches(), 1, "one turn carries both");
    assert_eq!(rec.delivered(&wake_text(&id)), 1);
    shutdown(daemon);
}

/// Spec 4.4: a `Done` result waits in a stopped parent's inbox for the resume.
#[tokio::test]
async fn a_stopped_parent_holds_a_finished_member_and_resume_delivers_exactly_once() {
    let (_dir, daemon) = seeded_with_pool("wave-park").await;
    let parent = wave_parent(&daemon).await;
    let (id, member) = sealed_wave(&daemon, &parent).await;
    assert_accepted(&stop(&daemon, &parent).await);
    finish(&daemon, &member, AgentState::Done).await;
    assert_eq!(inbox(&daemon, &parent).len(), 1);
    assert!(
        continuations(&daemon, &parent, "pending").is_empty(),
        "held while stopped"
    );

    // Owner-recovery r1 #5: Resume settles the continued turn, so the wake is minted at Resume and never twice.
    resume(&daemon, &parent).await;
    assert_eq!(continuations(&daemon, &parent, "pending").len(), 1);
    settle_turn(&daemon, &parent).await;
    assert_eq!(continuations(&daemon, &parent, "pending").len(), 1);
    // Stop closes the undispatched wake Send; the entry stays and resume mints a successor.
    assert_accepted(&stop(&daemon, &parent).await);
    assert!(continuations(&daemon, &parent, "pending").is_empty());
    assert_eq!(inbox(&daemon, &parent).len(), 1);
    resume(&daemon, &parent).await;
    assert_eq!(continuations(&daemon, &parent, "pending").len(), 1);

    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.delivered(&wake_text(&id)), 1);
    assert!(inbox(&daemon, &parent).is_empty());
    assert_accepted(&stop(&daemon, &parent).await);
    resume(&daemon, &parent).await;
    settle_turn(&daemon, &parent).await;
    daemon.drain_agent_outbox(&rec).await.expect("drain again");
    assert_eq!(rec.delivered(&wake_text(&id)), 1, "never re-sent");
    shutdown(daemon);
}

/// Spec 4.4, exempt: a member stopped while its parent is stopped fires the wave without a notice.
#[tokio::test]
async fn a_member_stopped_under_a_stopped_parent_is_not_reported() {
    let (_dir, daemon) = seeded_with_pool("wave-exempt").await;
    let parent = wave_parent(&daemon).await;
    let (id, member) = sealed_wave(&daemon, &parent).await;
    assert_accepted(&stop(&daemon, &parent).await);
    assert_accepted(&stop(&daemon, &member).await);
    assert!(wave(&daemon, &id).wake_receipt.is_some());
    assert!(inbox(&daemon, &parent).is_empty());
    resume(&daemon, &parent).await;
    assert!(continuations(&daemon, &parent, "pending").is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn two_finished_waves_and_a_nudge_drain_in_one_turn() {
    let (_dir, daemon) = seeded_with_pool("wave-two-and-nudge").await;
    let parent = wave_parent(&daemon).await;
    let (w1, m1) = sealed_wave(&daemon, &parent).await;
    let (w2, m2) = sealed_wave(&daemon, &parent).await;
    assert_accepted(&stop(&daemon, &parent).await);
    finish(&daemon, &m1, AgentState::Done).await;
    finish(&daemon, &m2, AgentState::Done).await;
    push_wake(
        &daemon,
        &parent,
        "stage_nudge:test",
        "Required stage checks are still unmet.",
    )
    .await;
    assert_eq!(inbox(&daemon, &parent).len(), 3);

    // Owner-recovery r1 #5: Resume settles the continued turn and mints the wake itself.
    resume(&daemon, &parent).await;
    let rec = Recorder::default();
    let report = daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!((report.settled, rec.dispatches()), (1, 1), "one turn");
    for needle in [
        wake_text(&w1),
        wake_text(&w2),
        "stage checks are still unmet".into(),
    ] {
        assert_eq!(rec.delivered(&needle), 1, "{needle}");
    }
    assert!(inbox(&daemon, &parent).is_empty());
    shutdown(daemon);
}

/// Spec 4.1: a system notice brings a `Done` parent back.
#[tokio::test]
async fn a_finished_member_brings_its_done_parent_back() {
    let (_dir, daemon) = seeded_with_pool("wave-done-parent").await;
    let parent = wave_parent(&daemon).await;
    let (id, member) = sealed_wave(&daemon, &parent).await;
    finish(&daemon, &parent, AgentState::Done).await;
    finish(&daemon, &member, AgentState::Done).await;
    assert_eq!(state_of(&daemon, &parent), Some(AgentState::Waiting as i32));
    assert_eq!(continuations(&daemon, &parent, "pending").len(), 1);
    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.delivered(&wake_text(&id)), 1);
    assert!(inbox(&daemon, &parent).is_empty());
    shutdown(daemon);
}

/// Spec 4.1: a notice never brings a `Failed` parent back, a person's restart does.
#[tokio::test]
async fn restart_delivers_a_wake_parked_for_a_failed_parent() {
    let (_dir, daemon) = seeded_with_pool("wave-failed-restart").await;
    let parent = wave_parent(&daemon).await;
    let (id, member) = sealed_wave(&daemon, &parent).await;
    finish(&daemon, &parent, AgentState::Failed).await;
    finish(&daemon, &member, AgentState::Done).await;
    assert_eq!(state_of(&daemon, &parent), Some(AgentState::Failed as i32));
    assert!(
        continuations(&daemon, &parent, "pending").is_empty(),
        "held for a Failed parent"
    );

    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::RestartAgentRequest {
                    meta: meta(entity(&parent), 0),
                    context_policy: Some(v1::ContextPolicy::Keep as i32),
                },
            )
            .await
            .expect("restart"),
    );
    let rec = Recorder::default();
    daemon
        .drain_agent_outbox(&rec)
        .await
        .expect("drain restart");
    assert_eq!(rec.delivered(&wake_text(&id)), 0, "restart carries no wake");
    settle_turn(&daemon, &parent).await;
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.delivered(&wake_text(&id)), 1);
    assert!(inbox(&daemon, &parent).is_empty());
    shutdown(daemon);
}

#[derive(Debug, Clone, Copy)]
enum StopScope {
    Subtree,
    Mission,
}

async fn stop_scope(daemon: &AkortDaemon, scope: StopScope, parent: &str) -> v1::Receipt {
    let scope_ref = |kind: &str, id: &str| {
        Some(v1::Ref {
            environment_id: ids::ENV_LOCAL.into(),
            kind: kind.into(),
            id: id.into(),
            ..Default::default()
        })
    };
    let stopped = match scope {
        StopScope::Subtree => {
            let request = v1::StopSubtreeRequest {
                meta: meta(entity(parent), 0),
                scope_ref: scope_ref("agents", parent),
            };
            daemon.submit(&owner(), request).await
        }
        StopScope::Mission => {
            let request = v1::StopAllRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                scope_ref: scope_ref("missions", ids::MISSION_LIVE),
            };
            daemon.submit(&owner(), request).await
        }
    };
    stopped.expect("stop")
}

/// A pinned idle parent with a wave that expects two members and has one; returns `(parent, wave_id, member)`.
async fn partly_spawned_wave(daemon: &AkortDaemon) -> (String, String, String) {
    install_probe_policy(daemon).await;
    let request = v1::SpawnRequest {
        meta: meta(mission(ids::MISSION_LIVE), 0),
        parent_id: ids::AGENT_COORDINATOR.into(),
        role_key: ids::ROLE_PROBE.into(),
        stages_ref: Some(v1::Ref {
            kind: "stages".into(),
            id: "guided".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let spawned = daemon.submit(&owner(), request).await.expect("spawn");
    assert_accepted(&spawned);
    let parent = spawned.result.expect("parent").id;
    let id = v7();
    assert_accepted(&open_wave(daemon, &id, &parent, Some(2)).await);
    let member = spawn_ok(daemon, &parent, Some((&id, 1))).await;
    assert!(!wave(daemon, &id).sealed);
    (parent, id, member)
}

/// Queues an owner message, which stays in the queue for as long as the parent waits for a wave.
async fn queue_message(daemon: &AkortDaemon, agent: &str) {
    let thread_id = daemon.read(|s| s.get::<v1::Agent>(agent).expect("agent").thread_id.clone());
    let thread = v1::Target {
        thread_id: Some(thread_id),
        ..entity(agent)
    };
    let message = staged_message(daemon, &owner(), thread.clone(), MESSAGE).await;
    let sent = daemon.submit(&owner(), queue_send(thread, message)).await;
    assert_accepted(&sent.expect("send"));
}

const MESSAGE: &str = "Carry on without the second member.";

fn turn_is_open(daemon: &AkortDaemon, agent: &str) -> bool {
    daemon.read(|s| !s.internal.agents[agent].turn_settled)
}

/// F83: the member stops in the same transaction, so nothing is left to report or to wait for.
#[tokio::test]
async fn a_parent_stopped_with_its_partly_spawned_wave_runs_messages_after_a_resume() {
    for scope in [StopScope::Subtree, StopScope::Mission] {
        let (_dir, daemon) = seeded_with_pool("wave-stop-partial").await;
        let (parent, id, member) = partly_spawned_wave(&daemon).await;
        assert_accepted(&stop_scope(&daemon, scope, &parent).await);
        let stopped = Some(AgentState::Stopped as i32);
        assert_eq!(state_of(&daemon, &parent), stopped, "{scope:?}");
        assert_eq!(state_of(&daemon, &member), stopped, "{scope:?}");
        let fired = wave(&daemon, &id);
        assert!(fired.sealed && fired.wake_receipt.is_some(), "{scope:?}");
        assert_eq!(fired.required_count, 1, "{scope:?}");
        assert!(inbox(&daemon, &parent).is_empty(), "{scope:?}");
        assert_eq!(send_rows(&daemon, &parent), 0, "{scope:?}");

        resume(&daemon, &parent).await;
        queue_message(&daemon, &parent).await;
        let rec = Recorder::default();
        daemon.drain_agent_outbox(&rec).await.expect("drain");
        assert_eq!(rec.delivered(MESSAGE), 1, "{scope:?}");
        assert!(turn_is_open(&daemon, &parent), "{scope:?}");
        shutdown(daemon);
    }
}

/// A parent with a fired wave, ended in `state`: the results wait in its inbox and nothing starts it.
fn assert_told_but_not_woken(daemon: &AkortDaemon, parent: &str, wave_id: &str, state: AgentState) {
    let fired = wave(daemon, wave_id);
    assert!(fired.sealed && fired.wake_receipt.is_some(), "{state:?}");
    assert_eq!(state_of(daemon, parent), Some(state as i32));
    assert_eq!(send_rows(daemon, parent), 0, "{state:?}: nothing starts it");
    assert_eq!(inbox(daemon, parent), [format!("wave_wake:{wave_id}:2")]);
}

/// The resumed parent first hears of its wave, then runs the owner's message in a turn of its own.
async fn resume_and_run_message(daemon: &AkortDaemon, parent: &str, wave_id: &str) {
    resume(daemon, parent).await;
    queue_message(daemon, parent).await;
    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.delivered(&wake_text(wave_id)), 1);
    end_turn(daemon, parent).await.expect("the wake's turn");
    daemon.drain_agent_outbox(&rec).await.expect("drain again");
    assert_eq!(rec.delivered(MESSAGE), 1);
    assert!(turn_is_open(daemon, parent));
}

/// F83: sealing fires the wave at once, but the stopped parent hears of it only after its resume.
#[tokio::test]
async fn a_finished_member_of_an_unsealed_wave_neither_wakes_nor_blocks_its_stopped_parent() {
    let (_dir, daemon) = seeded_with_pool("wave-stop-finished").await;
    let (parent, id, member) = partly_spawned_wave(&daemon).await;
    finish(&daemon, &member, AgentState::Done).await;
    assert!(wave(&daemon, &id).wake_receipt.is_none());

    assert_accepted(&stop(&daemon, &parent).await);
    assert_told_but_not_woken(&daemon, &parent, &id, AgentState::Stopped);
    resume_and_run_message(&daemon, &parent, &id).await;
    shutdown(daemon);
}

/// F83: a recovery pause ends the parent without a stop command, so only its state keeps it from starting.
#[tokio::test]
async fn a_spawning_parent_paused_by_recovery_runs_messages_after_a_resume() {
    let (_dir, daemon) = seeded_with_pool("wave-recovery-pause").await;
    let (parent, id, member) = partly_spawned_wave(&daemon).await;
    finish(&daemon, &member, AgentState::Done).await;

    let paused = daemon.recovery_pause("rec-wave", vec![parent.clone()]);
    paused.await.expect("recovery pause");
    assert!(!daemon.read(|s| s.internal.agents[&parent].explicit_stop));
    assert_told_but_not_woken(&daemon, &parent, &id, AgentState::Stopped);
    resume_and_run_message(&daemon, &parent, &id).await;
    shutdown(daemon);
}

/// F83: a message, not a resume, brings a failed parent back; the wave's results go along in its turn.
#[tokio::test]
async fn a_spawning_parent_that_failed_runs_the_message_that_brings_it_back() {
    let (_dir, daemon) = seeded_with_pool("wave-failed-message").await;
    let (parent, id, member) = partly_spawned_wave(&daemon).await;
    finish(&daemon, &member, AgentState::Done).await;

    finish(&daemon, &parent, AgentState::Failed).await;
    assert_told_but_not_woken(&daemon, &parent, &id, AgentState::Failed);
    queue_message(&daemon, &parent).await;
    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.delivered(MESSAGE), 1);
    assert_eq!(rec.delivered(&wake_text(&id)), 1);
    assert!(turn_is_open(&daemon, &parent));
    shutdown(daemon);
}

/// F83: a member that outlives the stop is still waited for, and its end releases the message.
#[tokio::test]
async fn a_member_that_still_runs_holds_the_resumed_parent_only_until_it_ends() {
    let (_dir, daemon) = seeded_with_pool("wave-stop-live-member").await;
    let (parent, id, member) = partly_spawned_wave(&daemon).await;
    assert_accepted(&stop(&daemon, &parent).await);
    let sealed = wave(&daemon, &id);
    assert!(sealed.sealed && sealed.wake_receipt.is_none());

    resume(&daemon, &parent).await;
    queue_message(&daemon, &parent).await;
    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.delivered(MESSAGE), 0, "the wave still runs");

    finish(&daemon, &member, AgentState::Done).await;
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.delivered(MESSAGE), 1);
    assert_eq!(rec.delivered(&wake_text(&id)), 1, "in the same turn");
    shutdown(daemon);
}
