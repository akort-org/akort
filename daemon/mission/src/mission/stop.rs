use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};

use super::agent_state::{agent_target, refresh_mission};
use super::close_sends::close_unsettled_sends;
use super::completion;
use super::intents::{CancelOutboxPayload, cancel_intent_key};
use super::owner_recovery::drop_owner_recovery;
use super::person_work;
use crate::error::{invalid, issue, not_found};
use crate::ledger::{bump, descendants, mission_of_agent, revision};
use crate::outbox::OUTBOX_KIND_CANCEL_TURN;
use crate::scheduler;
use crate::state::agent_state;
use crate::storage::{Accepted, Decision, Tx};

fn stop_one(tx: &mut Tx, agent_id: &str) -> Result<bool, crate::error::Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(false);
    };
    akort_daemon_authz::agent_tokens::revoke_agent_tokens_in_tx(tx, agent_id)?;
    drop_owner_recovery(tx, agent_id);
    let live = !matches!(
        agent_state(&agent),
        Some(AgentState::Done | AgentState::Failed | AgentState::Stopped)
    );
    // Marked before its Sends close, so neither their retirement nor the terminal hook sees a deliverable agent.
    let open_attempt = match live {
        true => tx.internal().agents.get_mut(agent_id).and_then(|meta| {
            meta.explicit_stop = true;
            meta.active_attempt.clone()
        }),
        false => None,
    };
    if let Some(attempt) = open_attempt {
        let payload = CancelOutboxPayload::CancelTurn {
            agent_id: agent_id.to_owned(),
            attempt,
        };
        let CancelOutboxPayload::CancelTurn { attempt, .. } = &payload;
        let key = cancel_intent_key(&attempt.intent_key);
        let bytes = serde_json::to_vec(&payload).map_err(|_| issue(IssueCode::Unsupported))?;
        tx.enqueue(key, OUTBOX_KIND_CANCEL_TURN, ("agents", agent_id), bytes);
    }
    close_unsettled_sends(tx, agent_id, "stop")?;
    if !live {
        return Ok(false);
    }
    completion::finish(tx, agent_id, AgentState::Stopped, None)?;
    let held: Vec<v1::QueueItem> = tx
        .rows::<v1::QueueItem>()
        .values()
        .filter(|item| item.thread_id == agent.thread_id && !item.held)
        .cloned()
        .collect();
    for mut item in held {
        item.held = true;
        bump(&mut item.r#ref);
        tx.put(item);
    }
    scheduler::release_pin(tx, agent_id, v1::RouteEventKind::Stopped, "explicit_stop")?;
    Ok(true)
}

#[doc(hidden)]
pub fn stop_agent(tx: &mut Tx, request: &v1::StopAgentRequest) -> Decision {
    let agent_id = agent_target(&request.meta)?;
    let agent = tx
        .get::<v1::Agent>(&agent_id)
        .cloned()
        .ok_or_else(not_found)?;
    let current_turn = tx
        .internal_ref()
        .agents
        .get(&agent_id)
        .map(|meta| meta.turn_id.clone())
        .unwrap_or_default();
    if !request.turn_id.is_empty() && !current_turn.is_empty() && request.turn_id != current_turn {
        return Err(issue(IssueCode::StaleTurn));
    }
    if let Some(mission_id) = mission_of_agent(tx.state(), &agent_id) {
        person_work::fence_stop(tx, &mission_id, &request.meta)?;
    }
    stop_one(tx, &agent_id)?;
    if let Some(mission_id) = mission_of_agent(tx.state(), &agent_id) {
        refresh_mission(tx, &mission_id);
    }
    let rev = tx
        .get::<v1::Agent>(&agent_id)
        .map(|a| revision(&a.r#ref))
        .unwrap_or(revision(&agent.r#ref));
    Ok(Accepted::completed(rev, agent.r#ref))
}

#[doc(hidden)]
pub fn stop_subtree(tx: &mut Tx, request: &v1::StopSubtreeRequest) -> Decision {
    let scope = request.scope_ref.clone().ok_or_else(invalid)?;
    if tx.get::<v1::Agent>(&scope.id).is_none() {
        return Err(not_found());
    }
    if let Some(mission_id) = mission_of_agent(tx.state(), &scope.id) {
        person_work::fence_stop(tx, &mission_id, &request.meta)?;
    }
    let members = descendants(tx.state(), &scope.id);
    let mut stopped = 0u64;
    for (id, _) in &members {
        if stop_one(tx, id)? {
            stopped += 1;
        }
    }
    if let Some(mission_id) = mission_of_agent(tx.state(), &scope.id) {
        refresh_mission(tx, &mission_id);
    }
    Ok(Accepted::completed(stopped, Some(scope)))
}

#[doc(hidden)]
pub fn stop_all(tx: &mut Tx, request: &v1::StopAllRequest) -> Decision {
    let scope = request.scope_ref.clone().ok_or_else(invalid)?;
    if !matches!(scope.kind.as_str(), "mission" | "missions")
        || tx.get::<v1::Mission>(&scope.id).is_none()
    {
        return Err(invalid());
    }
    person_work::fence_stop(tx, &scope.id, &request.meta)?;
    let members: Vec<String> = tx
        .internal_ref()
        .agents
        .iter()
        .filter(|(_, meta)| meta.mission_id == scope.id)
        .map(|(id, _)| id.clone())
        .collect();
    let mut stopped = 0u64;
    for id in &members {
        if stop_one(tx, id)? {
            stopped += 1;
        }
    }
    refresh_mission(tx, &scope.id);
    Ok(Accepted::completed(stopped, Some(scope)))
}
