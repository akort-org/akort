use akort_proto::v1::{AgentState, IssueCode};
use chrono::{TimeZone, Utc};

use super::*;
use crate::mission::stop_agent;
use crate::state::{AgentMeta, DaemonState, MissionMeta, agent_state};
use crate::storage::run_detached;

const AGENT: &str = "a1";

fn seed(tx: &mut Tx) {
    tx.internal()
        .missions
        .insert("m1".into(), MissionMeta::default());
    tx.put(v1::Mission {
        r#ref: Some(tx.make_ref("missions", "m1", 5)),
        root_id: AGENT.into(),
        pause_phase: Some(v1::PausePhase::Live as i32),
        ..Default::default()
    });
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", AGENT, 1)),
        thread_id: "thread-1".into(),
        state: Some(AgentState::Running as i32),
        ..Default::default()
    });
    let meta = AgentMeta {
        mission_id: "m1".into(),
        turn_id: "turn-2".into(),
        turn_generation: 2,
        turn_settled: true,
        ..Default::default()
    };
    tx.internal().agents.insert(AGENT.into(), meta);
}

fn seeded(body: impl FnOnce(&mut Tx)) {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        seed(tx);
        body(tx);
        Ok(())
    })
    .expect("ledger")
    .expect("seed");
}

fn armed(expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        target: Some(v1::Target {
            environment_id: "env".into(),
            entity_id: Some(AGENT.into()),
            ..Default::default()
        }),
        expected_revision,
        ..Default::default()
    })
}

fn mission_revision(tx: &Tx) -> u64 {
    revision(&tx.get::<v1::Mission>("m1").expect("mission").r#ref)
}

#[test]
fn only_a_persons_command_is_recorded() {
    for (actor, request_id, stamps) in [
        ("owner", Some("r1"), true),
        ("host", None, false),
        (AGENT, Some("r1"), false),
    ] {
        seeded(|tx| {
            tx.actor = actor;
            tx.request_id = request_id;
            let expected = stamps.then_some(6);
            assert_eq!(stamp(tx, "m1").expect("stamp"), expected, "{actor}");
            assert_eq!(mission_revision(tx), expected.unwrap_or(5), "{actor}");
            let work = tx.internal_ref().missions["m1"].work_revision;
            assert_eq!(work, expected.unwrap_or(0), "{actor}");
        });
    }
}

#[test]
fn a_stop_is_refused_only_when_a_person_started_newer_work() {
    seeded(|tx| {
        fence_stop(tx, "m1", &armed(1)).expect("nobody worked yet, however old the revision");
        tx.request_id = Some("r1");
        tx.actor = "owner";
        let stamped = stamp(tx, "m1").expect("stamp").expect("a person");
        let mut mission = tx.get::<v1::Mission>("m1").cloned().expect("mission");
        bump(&mut mission.r#ref);
        tx.put(mission);
        for allowed in [0, stamped, stamped + 1] {
            fence_stop(tx, "m1", &armed(allowed)).expect("not older than the work");
        }
        fence_stop(tx, "m1", &None).expect("no meta is no check");
        let refusal = fence_stop(tx, "m1", &armed(stamped - 1)).expect_err("older");
        assert_eq!(refusal.code(), Some(IssueCode::RevisionConflict));
        assert_eq!(refusal.issue().current_revision, Some(stamped + 1));
    });
}

/// T40: the agent moved on to `turn-2` while the caller still showed `turn-1`.
#[test]
fn a_displayed_turn_binds_an_agent_and_never_a_person() {
    for (actor, stops) in [("owner", true), ("parent", false)] {
        seeded(|tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", "parent", 1)),
                ..Default::default()
            });
            tx.actor = actor;
            tx.request_id = Some("r1");
            let request = v1::StopAgentRequest {
                meta: armed(0),
                turn_id: "turn-1".into(),
            };
            let answer = stop_agent(tx, &request);
            assert_eq!(answer.is_ok(), stops, "{actor}");
            if let Err(refusal) = answer {
                assert_eq!(refusal.code(), Some(IssueCode::StaleTurn));
            }
            let state = agent_state(tx.get::<v1::Agent>(AGENT).expect("agent"));
            assert_eq!(state == Some(AgentState::Stopped), stops, "{actor}");
        });
    }
}
