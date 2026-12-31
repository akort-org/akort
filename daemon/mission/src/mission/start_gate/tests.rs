use chrono::{TimeZone, Utc};

use super::*;
use crate::state::DaemonState;
use crate::storage::run_detached;

fn fenced_when(state: AgentState, stopping: bool, phase: v1::PausePhase) -> bool {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        tx.put(v1::Mission {
            r#ref: Some(tx.make_ref("missions", "m1", 1)),
            pause_phase: Some(phase as i32),
            ..Default::default()
        });
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", "a1", 1)),
            state: Some(state as i32),
            ..Default::default()
        });
        let meta = AgentMeta {
            mission_id: "m1".into(),
            explicit_stop: stopping,
            ..Default::default()
        };
        tx.internal().agents.insert("a1".into(), meta);
        assert!(fenced(tx, "unknown"));
        Ok(fenced(tx, "a1"))
    })
    .expect("ledger")
    .expect("fenced")
}

#[test]
fn each_condition_fences_on_its_own() {
    use v1::PausePhase::Live;
    for state in [
        AgentState::Running,
        AgentState::Waiting,
        AgentState::Queued,
        AgentState::NeedsYou,
    ] {
        assert!(!fenced_when(state, false, Live), "{state:?}");
        assert!(fenced_when(state, true, Live), "{state:?} while stopping");
        assert!(
            fenced_when(state, false, v1::PausePhase::Paused),
            "{state:?} in a paused mission"
        );
    }
    for state in [AgentState::Done, AgentState::Failed, AgentState::Stopped] {
        assert!(fenced_when(state, false, Live), "{state:?}");
    }
}
