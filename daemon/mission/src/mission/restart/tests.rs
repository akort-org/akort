use chrono::{TimeZone, Utc};

use super::*;
use crate::state::{AgentMeta, DaemonState, MissionMeta, SpawnRoute};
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
        state: Some(AgentState::Waiting as i32),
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

fn restart(tx: &mut Tx) -> Decision {
    let request = v1::RestartAgentRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                environment_id: "env".into(),
                entity_id: Some(AGENT.into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        context_policy: Some(v1::ContextPolicy::Keep as i32),
    };
    restart_agent(tx, &request)
}

/// Asserted inside the refusing transaction, so a rollback cannot hide a write.
fn refused_untouched(tx: &mut Tx, says: &str) {
    let agent = tx.get::<v1::Agent>(AGENT).cloned();
    let meta = tx.internal_ref().agents[AGENT].clone();
    let refusal = restart(tx).err().expect("refused");
    assert_eq!(refusal.code(), Some(IssueCode::GateBlocked));
    let provider = refusal.issue().provider.as_ref().expect("reason");
    assert!(provider.reason_code.contains(says), "{provider:?}");
    assert_eq!(tx.get::<v1::Agent>(AGENT).cloned(), agent);
    assert_eq!(tx.internal_ref().agents[AGENT], meta);
    assert!(!crate::handoff::restart_open(tx, AGENT).expect("outbox"));
}

fn ask(tx: &mut Tx, blocking: bool) {
    tx.put(v1::OwnerRequest {
        r#ref: Some(tx.make_ref("requests", "r1", 1)),
        source_id: AGENT.into(),
        blocking,
        ..Default::default()
    });
}

/// F41.
#[test]
fn a_restart_is_refused_while_a_blocking_request_is_open() {
    seeded(|tx| {
        ask(tx, true);
        refused_untouched(tx, "request r1");
        ask(tx, false);
        restart(tx).expect("a request that blocks nothing holds no restart back");
        assert!(crate::handoff::restart_open(tx, AGENT).expect("outbox"));
    });
}

#[test]
fn an_agent_that_never_started_is_resumed_not_restarted() {
    seeded(|tx| {
        let meta = tx.internal().agents.get_mut(AGENT).expect("meta");
        meta.spawn_route = Some(SpawnRoute::default());
        refused_untouched(tx, "it has not started yet; resume it instead");
    });
}
