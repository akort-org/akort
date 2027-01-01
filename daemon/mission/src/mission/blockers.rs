//! Closing an owner request, and what its agent may start once nothing blocks it any more.

use akort_proto::v1;
use akort_proto::v1::owner_request::Body;
use akort_proto::v1::{AccountLifecycleStatus, AgentState, IssueCode};

use super::start_gate::{self, Start, StartWait, start_waits};
use super::{ask, bump, delivery, mission_of_agent, refresh_mission, set_agent_state, waves};
use crate::clock::ts;
use crate::error::{DaemonError, Rejection, issue};
use crate::routing::accounts;
use crate::routing::governance::LOCAL_V1_ADAPTER;
use crate::scheduler;
use crate::state::{AccountEndpoint, account_status, agent_state, ref_id};
use crate::storage::Tx;

/// What the agent's next turn is told about the request that closed; `key` makes it idempotent.
pub struct Notice {
    pub key: String,
    pub text: String,
}

/// Records `answer` on an open request and takes back what its addressee was not told yet. No other code writes a resolution.
pub(super) fn resolve(
    tx: &mut Tx,
    request: &mut v1::OwnerRequest,
    answer: v1::RequestAnswer,
) -> Option<v1::Ref> {
    ask::retract_notices(tx, request);
    request.resolution = Some(v1::RequestResolution {
        actor_id: tx.actor.to_owned(),
        device_id: tx.device.to_owned(),
        resolved_at: Some(ts(tx.now)),
        answer: Some(answer),
    });
    bump(&mut request.r#ref);
    tx.put(request.clone());
    request.r#ref.clone()
}

/// A provider permission: the agent's CLI waits for it inside its open turn and gets the answer there.
pub(super) fn answered_in_turn(request: &v1::OwnerRequest) -> bool {
    matches!(
        &request.body,
        Some(Body::Approval(body))
            if body.provider_request_ref.as_deref().is_some_and(|id| !id.is_empty())
    )
}

/// Closes an open request: the agent's inbox gets `notice`, and its last blocker starts what it held back.
/// Closing always commits: a route that cannot start now stays parked for a retry.
pub fn close_request(
    tx: &mut Tx,
    mut request: v1::OwnerRequest,
    answer: v1::RequestAnswer,
    notice: Notice,
) -> Result<Option<v1::Ref>, Rejection> {
    let closed = resolve(tx, &mut request, answer);
    let source = request.source_id.clone();
    let in_turn = answered_in_turn(&request);
    if !in_turn {
        tell_asker(tx, &request, notice)?;
    }
    if !start_gate::has_open_request(tx, &source) {
        match in_turn {
            true => resume_open_turn(tx, &source)?,
            false => release(tx, &source, &request)?,
        }
    }
    if let Some(mission_id) = mission_of_agent(tx.state(), &source) {
        refresh_mission(tx, &mission_id);
    }
    Ok(closed)
}

/// Leaves the answer in the asker's inbox, whether or not anything else still blocks it.
fn tell_asker(tx: &mut Tx, closed: &v1::OwnerRequest, notice: Notice) -> Result<(), Rejection> {
    let source = &closed.source_id;
    if tx.get::<v1::Agent>(source).is_none() {
        tracing::warn!(%source, key = %notice.key, "a closed request has no agent to tell");
        return Ok(());
    }
    // A decided route is the news itself; a notice beside a denied one would start its agent on another model.
    if is_model_card(closed) && scheduler::has_carded_route(tx, source)? {
        return Ok(());
    }
    waves::push_system_notice(tx, source, &notice.key, notice.text, None).map(drop)
}

fn is_model_card(request: &v1::OwnerRequest) -> bool {
    matches!(request.body, Some(Body::ModelApproval(_)))
}

/// The CLI goes on inside its turn, so nothing new may start; only a turn that ended meanwhile leaves work to continue.
fn resume_open_turn(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    let state = tx.get::<v1::Agent>(agent_id).and_then(agent_state);
    if state != Some(AgentState::NeedsYou) {
        return Ok(());
    }
    let agents = &tx.internal_ref().agents;
    if agents.get(agent_id).is_some_and(|meta| !meta.turn_settled) {
        return set_agent_state(tx, agent_id, AgentState::Running).map(drop);
    }
    tracing::warn!(%agent_id, "a provider permission was answered after its turn had ended");
    set_agent_state(tx, agent_id, AgentState::Waiting)?;
    waves::continue_on_route(tx, agent_id)
}

/// What became of the agent's parked route.
enum Settled {
    /// None is parked.
    Absent,
    /// It may not land yet; the route stays as it is.
    Waits(StartWait),
    /// Its admission was refused; the route stays as it is.
    Refused(Rejection),
    /// It landed, was denied or replaced, or the owner was asked again.
    Done,
}

/// Lands or retires the parked route when the start gate lets it, in its own savepoint: a refused admission undoes only
/// that. A storage or decode failure is an `Err` and aborts the caller's transaction.
fn settle_route(tx: &mut Tx, agent_id: &str) -> Result<Settled, Rejection> {
    if !scheduler::has_pending_route(tx, agent_id) {
        return Ok(Settled::Absent);
    }
    if let Some(wait) = start_waits(tx, agent_id, Start::Route)? {
        return Ok(Settled::Waits(wait));
    }
    let outcome = tx
        .savepoint(|tx| scheduler::settle_pending_route(tx, agent_id).map_err(DaemonError::from))
        .map_err(|error| internal(agent_id, &error))?;
    match outcome {
        Ok(()) => Ok(Settled::Done),
        Err(DaemonError::Rejected(rejection)) if refuses_admission(&rejection) => {
            Ok(Settled::Refused(rejection))
        }
        Err(DaemonError::Rejected(rejection)) => Err(rejection),
        Err(error) => Err(internal(agent_id, &error)),
    }
}

fn internal(agent_id: &str, error: &DaemonError) -> Rejection {
    tracing::error!(%agent_id, %error, "reconciling a parked route failed");
    issue(IssueCode::Unsupported)
}

/// Storage, decode and invariant failures carry other codes, so an unknown one is never taken for a refusal.
fn refuses_admission(rejection: &Rejection) -> bool {
    matches!(
        rejection.code(),
        Some(
            IssueCode::GateBlocked
                | IssueCode::OwnershipUncertain
                | IssueCode::RevisionConflict
                | IssueCode::InvalidArgument
                | IssueCode::NotFound
                | IssueCode::PermissionDenied
        )
    )
}

/// Tries the parked route again because what it waited for may be gone; `true` when it was settled.
pub(crate) fn retry_parked_route(tx: &mut Tx, agent_id: &str) -> Result<bool, Rejection> {
    match settle_route(tx, agent_id)? {
        Settled::Done => Ok(true),
        Settled::Absent => Ok(false),
        Settled::Waits(wait) => {
            tracing::debug!(%agent_id, ?wait, "a parked route still waits");
            Ok(false)
        }
        Settled::Refused(refusal) => {
            tracing::info!(%agent_id, ?refusal, "a parked route is still refused; it stays parked");
            Ok(false)
        }
    }
}

/// Everything that lowers what `agent_id` holds of its account calls this: a claim or attempt that ends, a turn that
/// stops running, a pin that goes. Whoever waits for that account goes on.
pub(crate) fn capacity_freed(tx: &mut Tx, agent_id: &str) {
    let pin = tx.get::<v1::Pin>(agent_id);
    if let Some(account_key) = pin.map(|pin| pin.account_key.clone()) {
        account_freed(tx, &account_key, Some(agent_id));
        // A forced drain may have waited for exactly this end; the worker continues it before it claims anything.
        let agents_account = tx.internal_ref().accounts.get(&account_key);
        if agents_account.is_some_and(|meta| meta.drain_request.is_some()) {
            tx.wake_outbox();
        }
    }
}

/// Continues every agent that waits for `account_key` to take it, except the one whose own change is under way.
/// Each goes in its own savepoint: a waiter that cannot go on must not undo the end of another agent's work.
pub(crate) fn account_freed(tx: &mut Tx, account_key: &str, except: Option<&str>) {
    let mut waiting = scheduler::waiting_on_account(tx, account_key);
    waiting.retain(|agent_id| Some(agent_id.as_str()) != except);
    let mut exhausted = scheduler::ExhaustedSources::default();
    for agent_id in waiting {
        if exhausted.covers(tx, &agent_id) {
            continue;
        }
        let continued =
            tx.savepoint(|tx| waves::retry_waiting_work(tx, &agent_id).map_err(DaemonError::from));
        match continued {
            Ok(Ok(())) => exhausted.note(tx, &agent_id),
            Err(error) | Ok(Err(error)) => {
                tracing::error!(%agent_id, %account_key, %error, "an agent waiting for this account could not go on");
            }
        }
    }
}

/// Retries whatever waits for an account that takes work again; a waiter that still cannot go on is only logged.
pub fn account_usable_again(tx: &mut Tx, account_id: &str) {
    account_freed(tx, account_id, None);
}

/// Whether an account takes work and where it is reached; the first one is read before the source row is written.
#[derive(Debug, PartialEq, Eq)]
pub struct AccountReach {
    usable: bool,
    endpoint: Option<AccountEndpoint>,
}

impl AccountReach {
    pub fn read(tx: &Tx, account_id: &str) -> Result<Self, Rejection> {
        // `SetAccountStatus` can make the account Active while its source is off or missing.
        let source = accounts::get(tx.sql, account_id).map_err(scheduler::pool_error)?;
        let source_on = source.is_some_and(|source| source.enabled);
        let meta = tx.internal_ref().accounts.get(account_id);
        let endpoint = meta.and_then(|meta| meta.endpoint.clone());
        // Health is left out: no source change touches it, and its own recovery retries the waiters.
        let account = tx.get::<v1::Account>(account_id).filter(|account| {
            account_status(account) == Some(AccountLifecycleStatus::AccountStatusActive)
                && account.sign_in_required.is_none()
                && (account.harness_key != LOCAL_V1_ADAPTER || endpoint.is_some())
        });
        let usable = source_on && account.is_some();
        Ok(Self { usable, endpoint })
    }

    /// Runs [`account_usable_again`] when the account became usable, or its endpoint appeared or changed, since `self`.
    pub fn retry_if_opened(&self, tx: &mut Tx, account_id: &str) -> Result<(), Rejection> {
        let now = Self::read(tx, account_id)?;
        let moved = now.endpoint.is_some() && now.endpoint != self.endpoint;
        if (now.usable && !self.usable) || moved {
            account_usable_again(tx, account_id);
        }
        Ok(())
    }
}

/// The owner asks for the held route again: a refusal is their answer; `false` when no decided route is parked.
pub(crate) fn retry_now(tx: &mut Tx, agent_id: &str) -> Result<bool, Rejection> {
    if scheduler::parked_decision(tx, agent_id)?.is_none() {
        return Ok(false);
    }
    match settle_route(tx, agent_id)? {
        Settled::Done => waves::continue_on_route(tx, agent_id).map(|()| true),
        Settled::Absent => Ok(false),
        Settled::Waits(wait) => Err(wait.refusal()),
        Settled::Refused(refusal) => Err(refusal),
    }
}

/// Tells the owner why the decided route of `agent_id` has not started; the queue and the approval stay as they are.
fn hold(
    tx: &mut Tx,
    agent_id: &str,
    closed: &v1::OwnerRequest,
    reason: &str,
) -> Result<(), Rejection> {
    let request_id = ref_id(&closed.r#ref);
    tracing::warn!(%agent_id, %request_id, %reason, "a decided route cannot start; it stays parked");
    delivery::mark_route_held(tx, agent_id, reason)
}

fn refusal_reason(refusal: &Rejection) -> String {
    let provider = refusal.issue().provider.as_ref();
    match provider.map(|provider| provider.reason_code.as_str()) {
        Some(reason) if !reason.is_empty() => reason.to_owned(),
        _ => format!(
            "it was refused ({}). Choose the model again for this agent to retry.",
            refusal.code().map_or("unknown", |code| code.as_str_name())
        ),
    }
}

/// Continues an agent whose last blocker, `closed`, is gone: its parked route first, else its queue and inbox.
/// A route without a card lands through `waves`, which retries it before anything else starts.
fn release(tx: &mut Tx, agent_id: &str, closed: &v1::OwnerRequest) -> Result<(), Rejection> {
    let model_card = is_model_card(closed);
    if scheduler::has_carded_route(tx, agent_id)? {
        let outcome = settle_route(tx, agent_id)?;
        if matches!(outcome, Settled::Waits(StartWait::Stopped)) {
            // F552: a decision never reopens a stopped spawn; it only retires the parked route.
            return scheduler::retire_parked_route(tx, agent_id);
        }
        return match outcome {
            Settled::Refused(refusal) => hold(tx, agent_id, closed, &refusal_reason(&refusal)),
            Settled::Waits(wait) => {
                let state = match wait {
                    StartWait::TurnOpen | StartWait::UnsettledSend => AgentState::Running,
                    _ => {
                        hold(tx, agent_id, closed, &wait.reason())?;
                        AgentState::Waiting
                    }
                };
                set_agent_state(tx, agent_id, state).map(drop)
            }
            Settled::Done if start_gate::has_open_request(tx, agent_id) => Ok(()),
            Settled::Done | Settled::Absent if model_card => waves::continue_on_route(tx, agent_id),
            Settled::Done | Settled::Absent => waves::wake_if_idle(tx, agent_id),
        };
    }
    let blocked = match tx.get::<v1::Agent>(agent_id).and_then(agent_state) {
        Some(AgentState::NeedsYou) => true,
        // `ask_parent` parks the asker in Waiting until its parent answers.
        Some(AgentState::Waiting) => model_card || matches!(closed.body, Some(Body::Escalation(_))),
        _ => false,
    };
    if blocked {
        // A rejected login still needs the owner; `credential::leave_hold` sets the state when that is over.
        if scheduler::credential::held_account(tx, agent_id).is_none() {
            set_agent_state(tx, agent_id, AgentState::Running)?;
        }
        // The inbox holds the continuation through a pause; resume schedules it.
        waves::wake_if_idle(tx, agent_id)?;
    } else {
        waves::continue_on_route(tx, agent_id)?;
    }
    tx.wake_outbox();
    Ok(())
}

#[cfg(test)]
mod tests;
