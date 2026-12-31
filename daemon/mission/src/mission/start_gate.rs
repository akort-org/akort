//! The one answer to "may queued work of this agent start, and may its parked route land?".

use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};

use super::auto_pin::missing_route;
use super::{mission_of_agent, pause_phase, unsettled_send_or_restart};
use crate::error::{ROUTES_BUSY_REASON, Rejection, issue};
use crate::scheduler;
use crate::state::{AgentMeta, account_status, agent_state, ref_id};
use crate::storage::Tx;

const PICK_ROUTE_REASON: &str = "The agent has no model to run on. Pick a model for it, or send it a message once an account can run it.";

/// What is about to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Start {
    /// A queued item as the agent's next turn.
    NextTurn,
    /// A queued item steered into the turn that already runs, so that turn and its waves do not count.
    JoinTurn,
    /// The agent's parked route, which starts or restarts a turn.
    Route,
}

/// Why it may not start now. Each reason names what retries it; every retry goes through `waves::wake_if_idle`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StartWait {
    /// Retried by `ResumeAgent`.
    Stopped,
    /// An unanswered request that blocks the agent; retried when the last one closes.
    OwnerRequest { request_id: String },
    /// The undecided card of the parked route; retried when it closes.
    ModelCard { card_id: String, model: String },
    /// A decided or requested route that has not landed; retried by whatever refused it, see `blockers`.
    RouteHeld,
    /// Retried by `ResumeTree`.
    Paused,
    /// The provider rejected the account's login; retried by `credential::retry_held`.
    LoginRejected,
    /// Retried when the wave wakes its parent.
    Barrier,
    /// Retried when the turn ends.
    TurnOpen,
    /// Retried when that Send's turn ends or its claim fails.
    UnsettledSend,
    /// No route can run it; retried when one lands or an account recovers.
    NoRoute { why: String },
    /// Spawned while no account was free; retried by `blockers::account_freed`.
    Capacity,
}

impl StartWait {
    /// The owner-facing text.
    pub(crate) fn reason(&self) -> String {
        match self {
            Self::Stopped => "The agent is stopped. Resume it to start its queued messages.".into(),
            Self::OwnerRequest { request_id } => format!(
                "This agent waits for an answer to request {request_id}. Its queued messages start after that."
            ),
            Self::ModelCard { card_id, model } => format!(
                "This agent waits for your decision on {model} (model approval {card_id}). Its queued messages start after you decide."
            ),
            Self::RouteHeld => {
                "This agent's new route cannot start yet. Its queued messages start after it does."
                    .into()
            }
            Self::Paused => "the mission is paused. It starts when you resume the mission.".into(),
            Self::LoginRejected => {
                "the provider rejected the login of the agent's account. It starts after you sign in again, or when another account can run the agent.".into()
            }
            Self::Barrier => {
                "the agent waits for its wave to finish. It starts when the wave does.".into()
            }
            Self::TurnOpen => {
                "the agent's current turn is still running. It starts when that turn ends.".into()
            }
            Self::UnsettledSend => {
                "an earlier message is still being delivered. It starts after that message.".into()
            }
            Self::NoRoute { why } => why.clone(),
            Self::Capacity => {
                "every account that can run this agent is busy or rate limited. It starts when one is free.".into()
            }
        }
    }

    pub(crate) fn refusal(&self) -> Rejection {
        issue(IssueCode::GateBlocked).with_reason(&self.reason())
    }
}

/// Decides from current state only; `None` means it may start. An `Err` is a storage failure, never a reason.
pub(crate) fn start_waits(
    tx: &Tx,
    agent_id: &str,
    start: Start,
) -> Result<Option<StartWait>, Rejection> {
    let (Some(agent), Some(meta)) = (
        tx.get::<v1::Agent>(agent_id),
        tx.internal_ref().agents.get(agent_id),
    ) else {
        return Ok(Some(StartWait::Stopped));
    };
    let state = agent_state(agent);
    if ended(agent, meta) {
        return Ok(Some(StartWait::Stopped));
    }
    let card = scheduler::parked_switch_card(tx, agent_id)?;
    if let Some(open) = open_request(tx, agent_id, card.as_ref().map(|(id, _)| id.as_str())) {
        return Ok(Some(open));
    }
    let route_held = match (&meta.pending_route, &card) {
        (None, _) => false,
        (Some(_), Some(_)) => true,
        // A switch the owner asked for lands at this turn's end; the turn itself and work already claimed go on.
        (Some(pending), None) => {
            start == Start::NextTurn || scheduler::awaits_dispatch_approval(pending)
        }
    };
    if route_held && start != Start::Route {
        return Ok(Some(StartWait::RouteHeld));
    }
    if mission_paused(tx, agent_id) {
        return Ok(Some(StartWait::Paused));
    }
    if start == Start::NextTurn && scheduler::credential::held_account(tx, agent_id).is_some() {
        return Ok(Some(StartWait::LoginRejected));
    }
    if start == Start::JoinTurn {
        return Ok(None);
    }
    if waits_for_wave(tx, agent_id) {
        return Ok(Some(StartWait::Barrier));
    }
    // A turn is settled before its attempt is cleared, so only an attempt of another turn is still open then.
    let other_attempt = meta.active_attempt.as_ref().is_some_and(|attempt| {
        attempt.turn_id != meta.turn_id || attempt.turn_generation != meta.turn_generation
    });
    if !meta.turn_settled || other_attempt {
        return Ok(Some(StartWait::TurnOpen));
    }
    if unsettled_send_or_restart(tx, agent_id)? {
        return Ok(Some(StartWait::UnsettledSend));
    }
    if start != Start::NextTurn {
        return Ok(None);
    }
    let queued = state == Some(AgentState::Queued);
    let why = match tx.get::<v1::Pin>(agent_id) {
        Some(pin) => {
            (queued && !account_usable(tx, &pin.account_key)).then(|| ROUTES_BUSY_REASON.to_owned())
        }
        None if meta.spawn_route.is_some() => return Ok(Some(StartWait::Capacity)),
        // Only the owner routes an agent the scheduler left without a route: a denied model is never swapped silently.
        None if queued => Some(PICK_ROUTE_REASON.to_owned()),
        None => missing_route(tx, agent_id)?,
    };
    Ok(why.map(|why| StartWait::NoRoute { why }))
}

/// Whether no retry may change this agent: it is unknown, stopped, stopping or finished, or its mission is not live.
pub(crate) fn fenced(tx: &Tx, agent_id: &str) -> bool {
    has_ended(tx, agent_id) || mission_paused(tx, agent_id)
}

/// Stopped, stopping, finished or unknown.
pub(crate) fn has_ended(tx: &Tx, agent_id: &str) -> bool {
    let agent = tx.get::<v1::Agent>(agent_id);
    let meta = tx.internal_ref().agents.get(agent_id);
    agent
        .zip(meta)
        .is_none_or(|(agent, meta)| ended(agent, meta))
}

/// Stopped, stopping or finished.
pub(crate) fn ended(agent: &v1::Agent, meta: &AgentMeta) -> bool {
    meta.explicit_stop || terminal(agent_state(agent))
}

fn mission_paused(tx: &Tx, agent_id: &str) -> bool {
    mission_of_agent(tx.state(), agent_id)
        .and_then(|mission_id| tx.get::<v1::Mission>(&mission_id))
        .is_some_and(|mission| pause_phase(mission) != v1::PausePhase::Live)
}

pub(crate) fn has_open_request(tx: &Tx, agent_id: &str) -> bool {
    open_request(tx, agent_id, None).is_some()
}

/// The agent's open blocking request other than a model card: its answer belongs to the turn that asked. A model card
/// decides a route, and one that was replaced stays open, so neither holds back a notice or another route.
pub(crate) fn open_question(tx: &Tx, agent_id: &str) -> Option<String> {
    use v1::owner_request::Body::ModelApproval;
    let mut open = tx.rows::<v1::OwnerRequest>().values();
    let question = open.find(|request| {
        request.source_id == agent_id
            && request.blocking
            && request.resolution.is_none()
            && !matches!(request.body, Some(ModelApproval(_)))
    })?;
    Some(ref_id(&question.r#ref))
}

/// The open request that blocks the agent, its parked route's own card first.
fn open_request(tx: &Tx, agent_id: &str, card: Option<&str>) -> Option<StartWait> {
    let mut open = tx.rows::<v1::OwnerRequest>().values().filter(|request| {
        request.source_id == agent_id && request.blocking && request.resolution.is_none()
    });
    let first = open.next()?;
    let request = std::iter::once(first)
        .chain(open)
        .find(|request| card == Some(ref_id(&request.r#ref).as_str()))
        .unwrap_or(first);
    let request_id = ref_id(&request.r#ref);
    Some(match &request.body {
        Some(v1::owner_request::Body::ModelApproval(body)) => StartWait::ModelCard {
            card_id: request_id,
            model: body
                .binding
                .as_ref()
                .map(|binding| binding.selected_model.clone())
                .unwrap_or_default(),
        },
        _ => StartWait::OwnerRequest { request_id },
    })
}

/// A parent whose wave has not woken it yet. A wave without members never fires, so it holds nobody back.
pub(super) fn waits_for_wave(tx: &Tx, agent_id: &str) -> bool {
    let has_members = |wave_id: String| {
        tx.rows::<v1::Agent>()
            .values()
            .any(|agent| agent.wave_id.as_deref() == Some(wave_id.as_str()))
    };
    tx.rows::<v1::Wave>().values().any(|wave| {
        wave.parent_id == agent_id
            && wave.wake_receipt.is_none()
            && has_members(ref_id(&wave.r#ref))
    })
}

pub(super) fn terminal(state: Option<AgentState>) -> bool {
    matches!(
        state,
        Some(AgentState::Done | AgentState::Failed | AgentState::Stopped)
    )
}

/// A throttle that ends by itself is left to dispatch: no event would retry it here.
fn account_usable(tx: &Tx, account_key: &str) -> bool {
    tx.get::<v1::Account>(account_key).is_some_and(|account| {
        account_status(account) == Some(v1::AccountLifecycleStatus::AccountStatusActive)
            && scheduler::account_health_admits(account)
    })
}

#[cfg(test)]
mod tests;
