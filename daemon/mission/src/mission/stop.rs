use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};

use super::agent_state::{agent_target, refresh_mission};
use super::close_sends::close_unsettled_sends;
use super::completion;
use super::intents::{CancelOutboxPayload, cancel_intent_key};
use super::owner_recovery::drop_owner_recovery;
use super::person_work;
use crate::error::{Rejection, invalid, issue, not_found};
use crate::ledger::{descendants, mission_of_agent, revision};
use crate::outbox::OUTBOX_KIND_CANCEL_TURN;
use crate::scheduler;
use crate::state::agent_state;
use crate::storage::{Accepted, Decision, Tx};

/// Marks every target before the first one is stopped, so the result does not depend on the order and the capacity a
/// stop frees starts none of them. A `Done` member stays as it is, warm for its next message; answers how many stopped.
fn stop_members(tx: &mut Tx, members: &[String]) -> Result<u64, Rejection> {
    let state_of = |id: &String| tx.get::<v1::Agent>(id).map(agent_state);
    let (mut targets, mut ended) = (Vec::new(), Vec::new());
    for id in members {
        match state_of(id) {
            None | Some(Some(AgentState::Done)) => {}
            Some(Some(AgentState::Failed | AgentState::Stopped)) => ended.push(id),
            Some(_) => targets.push(id),
        }
    }
    for id in &targets {
        if let Some(meta) = tx.internal().agents.get_mut(*id) {
            meta.explicit_stop = true;
        }
    }
    for id in &targets {
        stop_target(tx, id)?;
    }
    for id in ended {
        retire_leftovers(tx, id)?;
    }
    Ok(targets.len() as u64)
}

/// Ends one marked target. Its `spawn_route` stays, so a resume goes on with the spawn's own decision.
fn stop_target(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    let open_attempt = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .and_then(|meta| meta.active_attempt.clone());
    if let Some(attempt) = open_attempt {
        let key = cancel_intent_key(&attempt.intent_key);
        let payload = CancelOutboxPayload::CancelTurn {
            agent_id: agent_id.to_owned(),
            attempt,
        };
        let bytes = serde_json::to_vec(&payload).map_err(|_| issue(IssueCode::Unsupported))?;
        tx.enqueue(key, OUTBOX_KIND_CANCEL_TURN, ("agents", agent_id), bytes);
    }
    retire_leftovers(tx, agent_id)?;
    completion::finish(tx, agent_id, AgentState::Stopped, None)?;
    scheduler::release_pin(tx, agent_id, v1::RouteEventKind::Stopped, "explicit_stop")
}

/// Revokes the agent's tokens and closes its open Sends; one that may have reached the provider comes back held.
fn retire_leftovers(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    akort_daemon_authz::agent_tokens::revoke_agent_tokens_in_tx(tx, agent_id)?;
    drop_owner_recovery(tx, agent_id);
    close_unsettled_sends(tx, agent_id, "stop")
}

#[doc(hidden)]
pub fn stop_agent(tx: &mut Tx, request: &v1::StopAgentRequest) -> Decision {
    let agent_id = agent_target(&request.meta)?;
    tx.get::<v1::Agent>(&agent_id).ok_or_else(not_found)?;
    let current_turn = tx
        .internal_ref()
        .agents
        .get(&agent_id)
        .map(|meta| meta.turn_id.clone())
        .unwrap_or_default();
    // A person stops the agent whatever turn it moved on to; an agent has no armed revision, so its turn is checked.
    if person_work::from_agent(tx)
        && !request.turn_id.is_empty()
        && !current_turn.is_empty()
        && request.turn_id != current_turn
    {
        return Err(issue(IssueCode::StaleTurn));
    }
    if let Some(mission_id) = mission_of_agent(tx.state(), &agent_id) {
        person_work::fence_stop(tx, &mission_id, &request.meta)?;
    }
    stop_members(tx, std::slice::from_ref(&agent_id))?;
    if let Some(mission_id) = mission_of_agent(tx.state(), &agent_id) {
        refresh_mission(tx, &mission_id);
    }
    let stopped = tx.get::<v1::Agent>(&agent_id).ok_or_else(not_found)?;
    Ok(Accepted::completed(
        revision(&stopped.r#ref),
        stopped.r#ref.clone(),
    ))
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
    let members: Vec<String> = descendants(tx.state(), &scope.id)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let stopped = stop_members(tx, &members)?;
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
    let stopped = stop_members(tx, &members)?;
    refresh_mission(tx, &scope.id);
    Ok(Accepted::completed(stopped, Some(scope)))
}
