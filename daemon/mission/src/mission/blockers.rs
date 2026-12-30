//! Closing an owner request, and what its agent may start once nothing blocks it any more.

use akort_proto::v1;
use akort_proto::v1::{AccountLifecycleStatus, AgentState, IssueCode};

use super::start_gate::{self, Start, StartWait, start_waits};
use super::{bump, delivery, mission_of_agent, refresh_mission, set_agent_state, waves};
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

/// Records `answer` on an open request and, when it was its agent's last blocker, starts what that blocker held back.
/// No other code writes a resolution. Closing always commits: a route that cannot start now stays parked for a retry.
pub fn close_request(
    tx: &mut Tx,
    mut request: v1::OwnerRequest,
    answer: v1::RequestAnswer,
    notice: Notice,
) -> Result<Option<v1::Ref>, Rejection> {
    request.resolution = Some(v1::RequestResolution {
        actor_id: tx.actor.to_owned(),
        device_id: tx.device.to_owned(),
        resolved_at: Some(ts(tx.now)),
        answer: Some(answer),
    });
    bump(&mut request.r#ref);
    let closed = request.r#ref.clone();
    let source = request.source_id.clone();
    tx.put(request.clone());
    if !start_gate::has_open_request(tx, &source) {
        release(tx, &source, &request, notice)?;
    }
    if let Some(mission_id) = mission_of_agent(tx.state(), &source) {
        refresh_mission(tx, &mission_id);
    }
    Ok(closed)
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
    }
}

/// Continues every agent that waits for `account_key` to take it, except the one whose own change is under way.
/// Each goes in its own savepoint: a waiter that cannot go on must not undo the end of another agent's work.
pub(crate) fn account_freed(tx: &mut Tx, account_key: &str, except: Option<&str>) {
    let mut waiting = scheduler::waiting_on_account(tx, account_key);
    waiting.retain(|agent_id| Some(agent_id.as_str()) != except);
    for agent_id in waiting {
        let continued =
            tx.savepoint(|tx| waves::retry_waiting_work(tx, &agent_id).map_err(DaemonError::from));
        if let Err(error) | Ok(Err(error)) = continued {
            tracing::error!(%agent_id, %account_key, %error, "an agent waiting for this account could not go on");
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
fn release(
    tx: &mut Tx,
    agent_id: &str,
    closed: &v1::OwnerRequest,
    notice: Notice,
) -> Result<(), Rejection> {
    use v1::owner_request::Body;
    let model_card = matches!(closed.body, Some(Body::ModelApproval(_)));
    if scheduler::has_carded_route(tx, agent_id)? {
        let outcome = settle_route(tx, agent_id)?;
        if matches!(outcome, Settled::Waits(StartWait::Stopped)) {
            // F552: a decision never reopens a stopped spawn; it only retires the parked route.
            return scheduler::retire_parked_route(tx, agent_id);
        }
        // The decided route is the news; an answer to anything else still has to reach the agent.
        if !model_card {
            waves::push_system_notice(tx, agent_id, &notice.key, notice.text, None)?;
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
        set_agent_state(tx, agent_id, AgentState::Running)?;
        // The inbox holds the continuation through a pause; resume schedules it.
        waves::push_system_notice(tx, agent_id, &notice.key, notice.text, None)?;
        waves::wake_if_idle(tx, agent_id)?;
    } else {
        waves::continue_on_route(tx, agent_id)?;
    }
    tx.wake_outbox();
    Ok(())
}
