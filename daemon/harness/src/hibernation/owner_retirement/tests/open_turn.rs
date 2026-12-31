//! F25: the Owner's recovery ends an open turn and continues the agent, so it never counts as failed in between.

use super::*;
use crate::state::{
    ActiveAttempt, AgentMeta, AttemptDaemon, AttemptKey, AttemptKind, AttemptPhase,
};

const LEAD: &str = "lead";
const TURN: &str = "turn-1";

/// Gives the held agent a lead, a pin and an open turn on exactly the held session.
async fn open_turn(rig: &Rig) {
    ts::seed_agent(&rig.daemon, LEAD, v1::AgentState::Waiting).await;
    let handle = ts::get(&rig.daemon, &rig.key).await;
    let instance = rig.hibernator.instance().to_owned();
    store::write(&rig.daemon, move |tx| {
        let mut lead = tx.get::<v1::Agent>(LEAD).cloned().expect("lead");
        lead.thread_id = format!("thread-{LEAD}");
        tx.put(lead);
        let settled = AgentMeta {
            turn_settled: true,
            ..Default::default()
        };
        tx.internal().agents.insert(LEAD.into(), settled);
        let id = handle.key.agent_id.clone();
        let mut agent = tx.get::<v1::Agent>(&id).cloned().expect("agent");
        agent.parent_id = Some(LEAD.into());
        agent.state = Some(v1::AgentState::Running as i32);
        tx.put(agent);
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", &id, 1)),
            agent_id: id.clone(),
            generation: 1,
            account_key: handle.key.account_key.clone(),
            route: Some(v1::RouteTarget {
                harness_key: HARNESS.into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        let attempt = ActiveAttempt {
            intent_key: "send:1".into(),
            turn_id: TURN.into(),
            turn_generation: 1,
            kind: AttemptKind::Send,
            key: AttemptKey {
                harness_key: handle.key.harness_key.clone(),
                provider_key: handle.key.provider_key.clone(),
                account_key: handle.key.account_key.clone(),
            },
            session_gen: handle.session_gen,
            session_bind_token: handle.session_bind_token.clone().unwrap_or_default(),
            pin_generation: 1,
            phase: AttemptPhase::Accepted {
                provider_turn_id: None,
            },
        };
        let meta = tx.internal().agents.get_mut(&id).expect("meta");
        meta.turn_id = TURN.into();
        meta.turn_generation = 1;
        meta.turn_settled = false;
        meta.attempt_daemon = Some(AttemptDaemon {
            intent_key: attempt.intent_key.clone(),
            turn_id: attempt.turn_id.clone(),
            turn_generation: attempt.turn_generation,
            instance,
            in_process: true,
        });
        meta.active_attempt = Some(attempt);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_owner_recovery_that_continues_the_agent_never_fails_it() {
    let provider = retiring(Ok(TerminateOutcome::Unbound));
    let rig = rig("retire-open-turn", Some(provider)).await;
    open_turn(&rig).await;
    assert_eq!(rig.owner_recover().await, Reconciled::ReleasedCold);
    rig.daemon.read(|s| {
        let meta = &s.internal.agents[&rig.key.agent_id];
        assert!(meta.turn_settled && meta.active_attempt.is_none());
        let end = meta.last_turn_end.as_ref().expect("the ending is recorded");
        assert!(!end.completed);
        assert_eq!(
            end.reason.as_deref(),
            Some(crate::mission::RUNTIME_GONE_REASON)
        );
        let agent = s.get::<v1::Agent>(&rig.key.agent_id).expect("agent");
        assert_eq!(agent.state, Some(v1::AgentState::Waiting as i32));
        assert_eq!(meta.terminal_seq, 0, "it never ended");
        let mut inbox = meta.system_inbox.iter();
        assert!(inbox.any(|wake| wake.key.starts_with("owner-recovered:")));
        assert!(s.internal.agents[LEAD].system_inbox.is_empty());
    });
}
