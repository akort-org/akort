//! Closing an owner request, and what its agent may start once nothing blocks it any more.

use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};

use super::{
    bump, delivery, mission_of_agent, pause_phase, refresh_mission, set_agent_state, waves,
};
use crate::clock::ts;
use crate::error::{DaemonError, Rejection, issue};
use crate::scheduler::{self, ParkedRoute};
use crate::state::{agent_state, ref_id};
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
    if !has_open_blocker(tx, &source) {
        release(tx, &source, &request, notice)?;
    }
    if let Some(mission_id) = mission_of_agent(tx.state(), &source) {
        refresh_mission(tx, &mission_id);
    }
    Ok(closed)
}

pub(crate) fn has_open_blocker(tx: &Tx, agent_id: &str) -> bool {
    tx.rows::<v1::OwnerRequest>()
        .values()
        .any(|open| open.source_id == agent_id && open.blocking && open.resolution.is_none())
}

/// A decided route nothing but its own admission holds back.
fn awaits_retry(tx: &Tx, agent_id: &str) -> bool {
    let agent = tx.internal_ref().agents.get(agent_id);
    agent.is_some_and(|meta| meta.pending_route.is_some() && !meta.explicit_stop)
        && scheduler::parked_decision(tx, agent_id).is_some()
        && !has_open_blocker(tx, agent_id)
}

/// Queued work of the agent waits for the route the owner approved.
pub(super) fn holds_approved_route(tx: &Tx, agent_id: &str) -> bool {
    awaits_retry(tx, agent_id) && scheduler::parked_decision(tx, agent_id) == Some(true)
}

/// Reconciles in its own savepoint. A refused admission undoes only that and leaves the route parked (`Ok(Err)`); a
/// storage or decode failure is an `Err` and aborts the caller's transaction.
fn reconcile(tx: &mut Tx, agent_id: &str) -> Result<Result<ParkedRoute, Rejection>, Rejection> {
    let outcome = tx
        .savepoint(|tx| scheduler::reconcile_parked_route(tx, agent_id).map_err(DaemonError::from))
        .map_err(|error| internal(agent_id, &error))?;
    match outcome {
        Ok(found) => Ok(Ok(found)),
        Err(DaemonError::Rejected(rejection)) if refuses_admission(&rejection) => {
            Ok(Err(rejection))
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

/// Tries a decided route again because what refused it may be gone; does nothing while a blocker is open.
pub(crate) fn retry_parked_route(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    if !awaits_retry(tx, agent_id) {
        return Ok(());
    }
    match reconcile(tx, agent_id)? {
        Ok(_) => waves::wake_if_idle(tx, agent_id),
        Err(refusal) => {
            tracing::info!(%agent_id, ?refusal, "a decided route is still refused; it stays parked");
            Ok(())
        }
    }
}

/// [`retry_parked_route`] for every agent whose decided route waits on `account_key`.
pub(crate) fn retry_on_account(tx: &mut Tx, account_key: &str) -> Result<(), Rejection> {
    for agent_id in scheduler::parked_on_account(tx, account_key) {
        retry_parked_route(tx, &agent_id)?;
    }
    Ok(())
}

/// The owner asks for the held route again: a refusal is their answer; `false` when nothing is held.
pub(crate) fn retry_now(tx: &mut Tx, agent_id: &str) -> Result<bool, Rejection> {
    if !awaits_retry(tx, agent_id) {
        return Ok(false);
    }
    reconcile(tx, agent_id)??;
    waves::wake_if_idle(tx, agent_id)?;
    Ok(true)
}

/// Tells the owner why the decided route of `agent_id` has not started; the queue and the approval stay as they are.
fn hold(
    tx: &mut Tx,
    agent_id: &str,
    closed: &v1::OwnerRequest,
    refusal: &Rejection,
) -> Result<(), Rejection> {
    let request_id = ref_id(&closed.r#ref);
    let paused = mission_of_agent(tx.state(), agent_id)
        .and_then(|mission_id| tx.get::<v1::Mission>(&mission_id))
        .is_some_and(|mission| pause_phase(mission) != v1::PausePhase::Live);
    let provider = refusal.issue().provider.as_ref();
    let reason = match provider.map(|provider| provider.reason_code.as_str()) {
        Some(reason) if !reason.is_empty() => reason,
        _ if paused => "the mission is paused. It starts when you resume the mission.",
        _ => "the agent still has unfinished work. It starts when that work ends.",
    };
    tracing::warn!(%agent_id, %request_id, code = ?refusal.code(), %reason, "a decided route cannot start; it stays parked");
    delivery::mark_route_held(tx, agent_id, reason)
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
    let found = match reconcile(tx, agent_id)? {
        Ok(found) => found,
        Err(refusal) => {
            hold(tx, agent_id, closed, &refusal)?;
            if !model_card {
                // A wake now would be open work that refuses the route again; the retry sends it.
                waves::push_system_notice(tx, agent_id, &notice.key, notice.text, None)?;
            }
            return Ok(());
        }
    };
    match found {
        ParkedRoute::Held => return Ok(()),
        // The decided route is the news; an answer to anything else still has to reach the agent.
        ParkedRoute::Settled if model_card => return Ok(()),
        ParkedRoute::Settled => {
            return waves::enqueue_system_wake(tx, agent_id, &notice.key, notice.text, None);
        }
        ParkedRoute::Absent => {}
    }
    let blocked = match tx.get::<v1::Agent>(agent_id).and_then(agent_state) {
        Some(AgentState::NeedsYou) => true,
        // `ask_parent` parks the asker in Waiting until its parent answers.
        Some(AgentState::Waiting) => model_card || matches!(closed.body, Some(Body::Escalation(_))),
        _ => false,
    };
    if !blocked {
        return Ok(());
    }
    set_agent_state(tx, agent_id, AgentState::Running)?;
    // The inbox holds the continuation through a pause; resume schedules it.
    waves::enqueue_system_wake(tx, agent_id, &notice.key, notice.text, None)?;
    // Queued work suppresses the wake and an idle agent has no turn end to promote it, so it starts here.
    delivery::promote_next_queued_send(tx, agent_id, true)?;
    tx.wake_outbox();
    Ok(())
}
