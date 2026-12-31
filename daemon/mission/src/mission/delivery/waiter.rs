//! A spawned child that still waits for its first account: how it starts, and how a message reaches it meanwhile.

use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode, SendDeliveryMode};

use super::{enqueue_queued_send, start_from_queue, with_current_item};
use crate::error::{Rejection, issue};
use crate::mission::attachments::resolve_attachments;
use crate::mission::auto_pin::{SendRoute, no_route};
use crate::mission::start_gate::fenced;
use crate::mission::{mission_of_agent, pause_phase, refresh_mission, set_agent_state};
use crate::scheduler;
use crate::state::{agent_state, ref_id};
use crate::storage::{Decision, Tx};

const NOT_STARTED_REASON: &str =
    "this agent has not started yet; send a normal message and it will be queued";
const PAUSED_REASON: &str = "The mission is paused, so the agent cannot be restarted. Resume the mission, then send this again.";

/// What one try to route and start a waiting child did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    /// Its first queued message was sent.
    Started,
    /// It still waits, or it got its account and has nothing to do yet.
    Idle,
    /// Its route was refused for good, which ended it; the text says why.
    Refused(String),
}

/// Tries the spawn's own route once and, when it lands, starts the task or leaves the child idle.
pub(super) fn start(tx: &mut Tx, agent_id: &str) -> Result<Outcome, Rejection> {
    if fenced(tx, agent_id) {
        return Ok(Outcome::Idle);
    }
    match scheduler::spawn::route_waiting_spawn(tx, agent_id)? {
        SendRoute::Pinned | SendRoute::Installed => {}
        SendRoute::Pending => return Ok(Outcome::Idle),
        // Only a refusal ends the child; without a free account it is as live as before.
        SendRoute::Missing(reason) if fenced(tx, agent_id) => return Ok(Outcome::Refused(reason)),
        SendRoute::Missing(reason) => {
            tracing::debug!(%agent_id, %reason, "a spawned agent still waits for an account");
            return Ok(Outcome::Idle);
        }
    }
    let started = start_from_queue(tx, agent_id)?;
    let state = match started {
        true => AgentState::Running,
        false => AgentState::Waiting,
    };
    set_agent_state(tx, agent_id, state)?;
    if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
        refresh_mission(tx, &mission_id);
    }
    if !started {
        return Ok(Outcome::Idle);
    }
    tx.wake_outbox();
    Ok(Outcome::Started)
}

/// A message to a waiting child joins the queue behind its task; no mode asks for another route or writes a Send.
pub(super) fn send(
    tx: &mut Tx,
    agent: &v1::Agent,
    stored_target: &v1::Target,
    request: &v1::SendRequest,
    message: v1::Ref,
    mode: Option<SendDeliveryMode>,
) -> Decision {
    let agent_id = ref_id(&agent.r#ref);
    let restarts = mode == Some(SendDeliveryMode::Restart);
    let steers = mode == Some(SendDeliveryMode::Steer);
    // It never had a turn, so whatever turn the sender saw is not this agent's.
    if (restarts || steers) && request.expected_turn_id.is_some() {
        return Err(issue(IssueCode::StaleTurn));
    }
    if steers {
        return Err(issue(IssueCode::GateBlocked).with_reason(NOT_STARTED_REASON));
    }
    if restarts {
        lift_stop(tx, &agent_id)?;
    }
    let attachments = resolve_attachments(tx, &request.attachment_refs)?;
    let accepted = enqueue_queued_send(tx, agent, stored_target, request, message, attachments)?;
    match start(tx, &agent_id)? {
        // Rolls the message back: it would wait in the queue of an agent that has just failed.
        Outcome::Refused(reason) => Err(no_route(&reason)),
        Outcome::Started | Outcome::Idle => Ok(with_current_item(tx, accepted)),
    }
}

/// Lifts a stop as `ResumeAgent` does for a child without a route: back to `Queued`, its spawn's decision kept.
fn lift_stop(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    let mission_id = mission_of_agent(tx.state(), agent_id).unwrap_or_default();
    if tx
        .get::<v1::Mission>(&mission_id)
        .is_some_and(|mission| pause_phase(mission) != v1::PausePhase::Live)
    {
        return Err(issue(IssueCode::GateBlocked).with_reason(PAUSED_REASON));
    }
    let stopped = tx.get::<v1::Agent>(agent_id).and_then(agent_state) == Some(AgentState::Stopped);
    if !stopped {
        return Ok(());
    }
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.explicit_stop = false;
        meta.recovery_paused = false;
    }
    set_agent_state(tx, agent_id, AgentState::Queued)?;
    refresh_mission(tx, &mission_id);
    Ok(())
}
