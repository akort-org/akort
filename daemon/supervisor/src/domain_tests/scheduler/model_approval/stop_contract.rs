//! T25, T40, T48: what a Stop refuses, what it stops, and what it leaves alone.

use akort_daemon_mission::mission::{completion, refresh_mission, set_agent_state};

use super::held_route::queue_message;
use super::queued_work::{owner_meta, queue, request_round, target_of};
use super::second_blocker::{answer, close, env_target, open_question};
use super::start_gate::{Reason, agent_target_of, end, host, set_held};
use super::*;
use crate::daemon::Actor;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Stop {
    Agent,
    Subtree,
    All,
}

const STOPS: [Stop; 3] = [Stop::Agent, Stop::Subtree, Stop::All];

fn mission_revision(daemon: &AkortDaemon) -> u64 {
    daemon.read(|s| {
        let mission = s.get::<v1::Mission>(ids::MISSION_LIVE).expect("mission");
        mission.r#ref.as_ref().expect("ref").revision
    })
}

fn state(daemon: &AkortDaemon, agent: &str) -> Option<AgentState> {
    daemon.read(|s| s.get::<v1::Agent>(agent).and_then(agent_state))
}

fn scope(kind: &str, id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        environment_id: ids::ENV_LOCAL.into(),
        kind: kind.into(),
        id: id.into(),
        ..Default::default()
    })
}

async fn stop(daemon: &AkortDaemon, how: Stop, agent: &str, expected: u64) -> v1::Receipt {
    let owner = Actor::owner();
    let meta = owner_meta(agent_target_of(agent), expected);
    match how {
        Stop::Agent => {
            let turn_id = String::new();
            let request = v1::StopAgentRequest { meta, turn_id };
            daemon.submit(&owner, request).await
        }
        Stop::Subtree => {
            let scope_ref = scope("agents", agent);
            let request = v1::StopSubtreeRequest { meta, scope_ref };
            daemon.submit(&owner, request).await
        }
        Stop::All => {
            let target = v1::Target {
                mission_id: Some(ids::MISSION_LIVE.into()),
                ..env_target()
            };
            let request = v1::StopAllRequest {
                meta: owner_meta(target, expected),
                scope_ref: scope("missions", ids::MISSION_LIVE),
            };
            daemon.submit(&owner, request).await
        }
    }
    .expect("stop")
}

/// The agent works on by itself, which moves the mission's revision without a person.
async fn fifty_agent_turns(daemon: &AkortDaemon, agent: &str) {
    let id = agent.to_owned();
    host(daemon, move |tx| {
        for _ in 0..50 {
            for state in [AgentState::Running, AgentState::Waiting] {
                set_agent_state(tx, &id, state)?;
                refresh_mission(tx, ids::MISSION_LIVE);
            }
        }
        Ok(())
    })
    .await;
}

/// T25.
#[tokio::test]
async fn every_stop_refuses_only_newer_work_of_a_person() {
    for how in STOPS {
        for case in [
            "no check",
            "current",
            "older than a Send",
            "older than agent turns",
        ] {
            let what = format!("{how:?}, {case}");
            let (daemon, dir) = seeded_daemon("stop-contract");
            let agent = spawn_implementer(&daemon, None).await;
            let armed = mission_revision(&daemon);
            let expected = match case {
                "no check" => 0,
                _ => armed,
            };
            match case {
                "older than a Send" => queue_message(&daemon, &agent).await,
                "older than agent turns" => {
                    fifty_agent_turns(&daemon, &agent).await;
                    assert!(mission_revision(&daemon) > armed, "{what}");
                }
                _ => {}
            }
            let before = state(&daemon, &agent);
            let current = mission_revision(&daemon);
            let receipt = stop(&daemon, how, &agent, expected).await;
            if case == "older than a Send" {
                let refused = Some(IssueCode::RevisionConflict);
                assert_eq!(rejected_with(&receipt), refused, "{what}: {receipt:?}");
                let issue = receipt.issue.expect("issue");
                assert_eq!(issue.current_revision, Some(current), "{what}");
                assert_eq!(state(&daemon, &agent), before, "{what}: nothing stops");
            } else {
                assert_eq!(rejected_with(&receipt), None, "{what}: {receipt:?}");
                let after = state(&daemon, &agent);
                assert_eq!(after, Some(AgentState::Stopped), "{what}");
            }
            close(daemon, &dir);
        }
    }
}

/// T40. The turn alone moved on; then a person released a message, then answered a question.
#[tokio::test]
async fn a_person_stops_the_current_turn_but_not_past_newer_work() {
    let (daemon, dir) = seeded_daemon("stop-displayed-turn");
    let agent = spawn_implementer(&daemon, None).await;
    let shown = daemon.read(|s| s.internal.agents[&agent].turn_id.clone());
    let armed = mission_revision(&daemon);
    let id = agent.clone();
    host(&daemon, move |tx| {
        tx.internal().agents.get_mut(&id).expect("meta").turn_id = "turn-moved-on".into();
        Ok(())
    })
    .await;
    let request = v1::StopAgentRequest {
        meta: owner_meta(agent_target_of(&agent), armed),
        turn_id: shown,
    };
    let stopped = daemon.submit(&Actor::owner(), request).await.expect("stop");
    assert_eq!(rejected_with(&stopped), None, "{stopped:?}");
    assert_eq!(state(&daemon, &agent), Some(AgentState::Stopped));
    close(daemon, &dir);

    let (daemon, dir) = seeded_daemon("stop-after-release");
    let agent = spawn_implementer(&daemon, None).await;
    open_question(&daemon, &agent).await;
    queue_message(&daemon, &agent).await;
    set_held(&daemon, &agent, true).await;
    let armed = mission_revision(&daemon);
    let item = queue(&daemon, &agent)[0].0.clone();
    let release = v1::EditQueueRequest {
        meta: owner_meta(
            v1::Target {
                entity_id: Some(item.id.clone()),
                ..target_of(&daemon, &agent)
            },
            item.revision,
        ),
        item_id: item.id,
        edit: Some(v1::edit_queue_request::Edit::SetHeld(false)),
        ..Default::default()
    };
    let released = daemon.submit(&Actor::owner(), release).await;
    assert_eq!(rejected_with(&released.expect("release")), None);
    let refused = stop(&daemon, Stop::Agent, &agent, armed).await;
    let conflict = Some(IssueCode::RevisionConflict);
    assert_eq!(rejected_with(&refused), conflict, "after a release");

    let armed = mission_revision(&daemon);
    answer(&daemon).await;
    let refused = stop(&daemon, Stop::Agent, &agent, armed).await;
    assert_eq!(rejected_with(&refused), conflict, "after an answer");
    assert_ne!(state(&daemon, &agent), Some(AgentState::Stopped));
    close(daemon, &dir);
}

/// T48.
#[tokio::test]
async fn a_batch_stop_leaves_a_finished_reviewer_warm() {
    for how in [Stop::Subtree, Stop::All] {
        let (daemon, dir) = seeded_daemon("stop-warm-reviewer");
        let reviewer = request_round(&daemon, "sha-1").await;
        let implementer = spawn_implementer(&daemon, Some("build it")).await;
        let done = reviewer.clone();
        host(&daemon, move |tx| {
            crate::domain_tests::forget_delivered_task(tx, &done);
            completion::finish(tx, &done, AgentState::Done, None).map(drop)
        })
        .await;
        let receipt = stop(&daemon, how, ids::AGENT_COORDINATOR, 0).await;
        assert_eq!(rejected_with(&receipt), None, "{how:?}: {receipt:?}");
        assert_eq!(state(&daemon, &reviewer), Some(AgentState::Done), "{how:?}");
        let marked = daemon.read(|s| s.internal.agents[&reviewer].explicit_stop);
        assert!(!marked, "{how:?}: only a stopped agent carries the mark");
        let pinned = daemon.read(|s| s.get::<v1::Pin>(&reviewer).is_some());
        assert!(pinned, "{how:?}: it keeps its account and session");
        let live = daemon.read(|s| {
            let ended = [AgentState::Done, AgentState::Failed, AgentState::Stopped];
            let members = s.internal.agents.iter();
            members
                .filter(|(_, meta)| meta.mission_id == ids::MISSION_LIVE)
                .filter_map(|(id, _)| Some((id, agent_state(s.get::<v1::Agent>(id)?)?)))
                .filter(|(_, state)| !ended.contains(state))
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>()
        });
        assert!(live.is_empty(), "{how:?}: started or reopened: {live:?}");

        end(&daemon, ids::AGENT_COORDINATOR, Reason::Stopped).await;
        end(&daemon, &implementer, Reason::Stopped).await;
        assert_eq!(request_round(&daemon, "sha-2").await, reviewer, "{how:?}");
        close(daemon, &dir);
    }
}
