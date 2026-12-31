//! A child that was spawned while no account was free: its own route decision, repeated until one lands.

use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode, RouteEventKind};

use super::route_choice::{
    ChosenRoute, Outcome, SpawnChoice, SpawnSource, choose_spawn_route, govern, park_on_model_card,
};
use crate::capacity::InFlight;
use crate::error::{ROUTES_BUSY_REASON, Rejection, issue};
use crate::mission::start_gate::fenced;
use crate::mission::{SendRoute, completion, mission_of_agent, refresh_mission, set_agent_state};
use crate::routing::governance::{GovernanceDecision, RejectReason};
use crate::scheduler::initial_route::execution_env;
use crate::scheduler::pin::install_pin;
use crate::scheduler::policy::policy_id;
use crate::scheduler::review_family::reviewer_author;
use crate::scheduler::waiting::account_wait_reason;
use crate::storage::Tx;

/// Where a waiting child's route comes from; children with the same source wait for the same accounts.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::scheduler) enum RouteSource {
    Policy(String),
    Pool(String),
    Parent(String),
}

/// `None` for an agent that does not wait with a spawn's route.
fn spawn_source(tx: &Tx, agent_id: &str) -> Option<SpawnSource> {
    let agent = tx.get::<v1::Agent>(agent_id)?;
    let meta = tx.internal_ref().agents.get(agent_id)?;
    let spawn_route = meta.spawn_route.as_ref()?;
    Some(SpawnSource {
        mission_id: mission_of_agent(tx.state(), agent_id).unwrap_or_default(),
        role_key: agent.role_key.clone(),
        parent_id: agent.parent_id.clone().unwrap_or_default(),
        pool_hint: spawn_route.pool_hint.clone().unwrap_or_default(),
        author: reviewer_author(tx.state(), agent_id),
        exec_env: execution_env(tx, agent_id),
    })
}

pub(in crate::scheduler) fn route_source(tx: &Tx, agent_id: &str) -> Option<RouteSource> {
    let source = spawn_source(tx, agent_id)?;
    Some(match source.policy(tx.state()) {
        Some(policy) => RouteSource::Policy(policy_id(&policy)),
        None if !source.pool_hint.is_empty() => RouteSource::Pool(source.pool_hint),
        None => RouteSource::Parent(source.parent_id),
    })
}

/// Whether the agent still waits only because no account of its source is free.
pub(in crate::scheduler) fn lacks_account(tx: &Tx, agent_id: &str) -> Result<bool, Rejection> {
    if fenced(tx, agent_id) || tx.get::<v1::Pin>(agent_id).is_some() {
        return Ok(false);
    }
    let Some(source) = spawn_source(tx, agent_id) else {
        return Ok(false);
    };
    Ok(matches!(
        retry_choice(tx, agent_id, &source)?,
        Retried::Chosen(SpawnChoice {
            outcome: Outcome::NoAccount,
            ..
        })
    ))
}

enum Retried {
    Chosen(SpawnChoice),
    /// The source names no usable route now; the text says why.
    NoSource(String),
}

/// An `Err` is a storage failure; a source that went bad since the spawn keeps the child waiting.
fn retry_choice(tx: &Tx, agent_id: &str, source: &SpawnSource) -> Result<Retried, Rejection> {
    let in_flight = InFlight::read(tx, agent_id)?;
    match choose_spawn_route(tx, &in_flight, source) {
        Ok(choice) => Ok(Retried::Chosen(choice)),
        Err(refusal) if refusal.code() == Some(IssueCode::Unsupported) => Err(refusal),
        Err(refusal) => {
            let given = refusal.issue().provider.as_ref();
            let why = given
                .map(|given| given.reason_code.clone())
                .filter(|why| !why.is_empty());
            let why = why.unwrap_or_else(|| {
                "The policy, pool or parent this agent takes its model from has no usable route now. Pick a model for it.".to_owned()
            });
            tracing::warn!(%agent_id, ?refusal, "a waiting spawn has no usable route source; it keeps waiting");
            Ok(Retried::NoSource(why))
        }
    }
}

/// Repeats the spawn's own route choice and governance check for a child that waits for an account. Behind the
/// fence it changes nothing. `Missing` after a governance refusal means that the child has just failed.
pub(crate) fn route_waiting_spawn(tx: &mut Tx, agent_id: &str) -> Result<SendRoute, Rejection> {
    if fenced(tx, agent_id) {
        return Ok(SendRoute::Pending);
    }
    let Some(source) = spawn_source(tx, agent_id) else {
        tracing::error!(%agent_id, "an agent without a spawn route was asked to repeat its spawn's choice");
        return Err(issue(IssueCode::Unsupported));
    };
    if tx.get::<v1::Pin>(agent_id).is_some() {
        tracing::warn!(%agent_id, "a pinned agent still had its spawn route; the pin wins");
        clear_spawn_route(tx, agent_id);
        return Ok(SendRoute::Pinned);
    }
    let choice = match retry_choice(tx, agent_id, &source)? {
        Retried::Chosen(choice) => choice,
        Retried::NoSource(why) => return Ok(SendRoute::Missing(why)),
    };
    let Outcome::Route(chosen) = &choice.outcome else {
        return Ok(SendRoute::Missing(ROUTES_BUSY_REASON.to_owned()));
    };
    match govern(tx, agent_id, &source, &choice, chosen) {
        Ok(GovernanceDecision::Admit { .. }) => {
            adopt(tx, agent_id, &choice, chosen);
            install_pin(
                tx,
                agent_id,
                chosen.route.clone(),
                &chosen.account_key,
                RouteEventKind::Pinned,
                None,
                "launch",
            )?;
            Ok(SendRoute::Installed)
        }
        Ok(GovernanceDecision::NeedsOwnerApproval {
            approval_id, tuple, ..
        }) => {
            adopt(tx, agent_id, &choice, chosen);
            park_on_model_card(tx, agent_id, &source, &choice, chosen, &approval_id, &tuple)?;
            set_agent_state(tx, agent_id, AgentState::NeedsYou)?;
            refresh_mission(tx, &source.mission_id);
            Ok(SendRoute::Pending)
        }
        Ok(GovernanceDecision::Reject(reason)) if account_may_return(&reason) => {
            tracing::info!(%agent_id, ?reason, "the account of a waiting spawn takes no work now; it keeps waiting");
            Ok(SendRoute::Missing(ROUTES_BUSY_REASON.to_owned()))
        }
        Ok(GovernanceDecision::Reject(reason)) => {
            let why = refusal_text(tx, chosen, &reason);
            fail_refused(tx, agent_id, &source, why)
        }
        Err(rejection) if rejection.code() == Some(IssueCode::InvalidArgument) => {
            let model = &chosen.route.model_key;
            let why = format!(
                "The route of this agent is not valid (model \"{model}\"). Pick a model for it."
            );
            fail_refused(tx, agent_id, &source, why)
        }
        Err(rejection) => Err(rejection),
    }
}

fn clear_spawn_route(tx: &mut Tx, agent_id: &str) {
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.spawn_route = None;
    }
}

/// The decision now lives in the pin or the parked route.
fn adopt(tx: &mut Tx, agent_id: &str, choice: &SpawnChoice, chosen: &ChosenRoute) {
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.spawn_route = None;
        meta.policy_id = choice.policy_id();
        meta.route_ordinal = chosen.ordinal;
    }
}

/// The refusal is about the account's state now, not about the model, so it is the same as no free account.
fn account_may_return(reason: &RejectReason) -> bool {
    match reason {
        RejectReason::HardCap
        | RejectReason::AccountIneligible
        | RejectReason::EndpointChanged
        | RejectReason::AccountNotRegistered => true,
        RejectReason::FallbackOnly | RejectReason::UnsupportedBinding { .. } => false,
    }
}

fn refusal_text(tx: &Tx, chosen: &ChosenRoute, reason: &RejectReason) -> String {
    let model = &chosen.route.model_key;
    match reason {
        RejectReason::FallbackOnly => {
            format!("model {model} may only run as a fallback. Pick another model for this agent.")
        }
        reason => account_wait_reason(tx, &chosen.account_key, model, reason),
    }
}

fn fail_refused(
    tx: &mut Tx,
    agent_id: &str,
    source: &SpawnSource,
    why: String,
) -> Result<SendRoute, Rejection> {
    tracing::warn!(%agent_id, %why, "model governance refuses the route of a waiting spawn; the agent fails");
    clear_spawn_route(tx, agent_id);
    completion::finish(tx, agent_id, AgentState::Failed, Some(why.clone()))?;
    refresh_mission(tx, &source.mission_id);
    Ok(SendRoute::Missing(why))
}

/// Why [`route_waiting_spawn`] would find no route now; `None` when it would decide one, or may not try. Whether
/// governance refuses that route is known only once it is asked, which writes.
pub(crate) fn missing_spawn_route(tx: &Tx, agent_id: &str) -> Result<Option<String>, Rejection> {
    if fenced(tx, agent_id) {
        return Ok(None);
    }
    let Some(source) = spawn_source(tx, agent_id) else {
        return Ok(None);
    };
    Ok(match retry_choice(tx, agent_id, &source)? {
        Retried::NoSource(why) => Some(why),
        Retried::Chosen(choice) => match choice.outcome {
            Outcome::Route(_) => None,
            Outcome::NoAccount | Outcome::FamilyWait(_) => Some(ROUTES_BUSY_REASON.to_owned()),
        },
    })
}

#[cfg(test)]
mod tests;
