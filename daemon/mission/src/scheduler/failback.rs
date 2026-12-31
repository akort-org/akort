use akort_proto::v1;
use akort_proto::v1::{IssueCode, RouteEventKind};

use super::accounts::route_accounts;
use super::pin::{install_pin, turn_safe};
use super::policy::refuse_remote_inference;
use super::review_family::{cross_family_ok, no_account, reviewer_author};
use crate::capacity::InFlight;
use crate::error::{invalid, issue, not_found, revision_conflict};
use crate::mission::{required, target};
use crate::state::DaemonState;
use crate::storage::{Accepted, Decision, Tx};

pub(crate) fn policy_primary(state: &DaemonState, agent_id: &str) -> Option<v1::RouteTarget> {
    state
        .internal
        .agents
        .get(agent_id)
        .and_then(|meta| meta.policy_id.as_ref())
        .and_then(|id| state.get::<v1::FallbackPolicy>(id))
        .and_then(|policy| policy.primary.clone())
}

/// The agent policy's primary route, provided a reviewer agent may run on it.
fn failback_primary(
    state: &DaemonState,
    agent_id: &str,
) -> Result<v1::RouteTarget, crate::error::Rejection> {
    let primary = policy_primary(state, agent_id).ok_or_else(invalid)?;
    refuse_remote_inference(&primary)?;
    cross_family_ok(state, reviewer_author(state, agent_id).as_deref(), &primary)?;
    Ok(primary)
}

/// A failback's source pin and its primary target, resolved before anything is written.
pub(super) struct PrimaryMove {
    pin: v1::Pin,
    primary: v1::RouteTarget,
    account: String,
}

impl PrimaryMove {
    /// The handoff gate for this move: `Err` when its restart cannot be enqueued now.
    pub(super) fn gate(&self, tx: &Tx) -> Result<(), crate::error::Rejection> {
        use crate::handoff::{Route, Source, default_policy, gate};
        let from = Route::of_pin(&self.pin);
        let policy = default_policy(Some(from), Route::new(&self.primary, &self.account));
        gate(
            tx,
            &self.pin.agent_id,
            Some(Source::Installed(&self.pin)),
            &self.primary,
            &self.account,
            policy,
            false,
        )
    }
}

pub(super) fn plan_primary(
    tx: &Tx,
    agent_id: &str,
) -> Result<PrimaryMove, crate::error::Rejection> {
    let pin = tx.get::<v1::Pin>(agent_id).cloned().ok_or_else(not_found)?;
    let primary = failback_primary(tx.state(), agent_id)?;
    let in_flight = InFlight::read(tx, agent_id)?;
    let account = route_accounts(tx, &in_flight, &primary, None, None)?
        .into_iter()
        .next()
        .ok_or_else(|| no_account(tx.state(), agent_id))?;
    Ok(PrimaryMove {
        pin,
        primary,
        account,
    })
}

pub(super) fn move_to_primary(
    tx: &mut Tx,
    agent_id: &str,
    plan: PrimaryMove,
    reason: &str,
) -> Result<v1::Pin, crate::error::Rejection> {
    let PrimaryMove {
        pin,
        primary,
        account,
    } = plan;
    if let Some(lease) = pin.inference_slot_lease_id.clone() {
        crate::remote::enqueue_slot_release(tx, agent_id, &lease);
    }
    let next = install_pin(
        tx,
        agent_id,
        primary,
        &account,
        RouteEventKind::Failback,
        None,
        reason,
    )?;
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.route_ordinal = 0;
        meta.failback_pending = false;
    }
    Ok(next)
}

#[doc(hidden)]
pub fn failback(tx: &mut Tx, request: &v1::FailbackRequest) -> Decision {
    let agent_id = required(target(&request.meta)?.entity_id.as_ref())?;
    let pin = tx
        .get::<v1::Pin>(&agent_id)
        .cloned()
        .ok_or_else(not_found)?;
    if pin.generation != request.pin_generation {
        return Err(revision_conflict(pin.generation));
    }
    if !turn_safe(tx, &agent_id)? {
        return Err(issue(IssueCode::OwnershipUncertain));
    }
    let plan = plan_primary(tx, &agent_id)?;
    plan.gate(tx)?;
    let next = move_to_primary(tx, &agent_id, plan, "failback_manual")?;
    // The hold for the rejected login of the account it left would keep it from running.
    super::credential::retry_held(tx, &agent_id)?;
    if let Some(policy_id) = tx
        .internal_ref()
        .agents
        .get(&agent_id)
        .and_then(|meta| meta.policy_id.clone())
    {
        tx.internal().policy_active_ordinal.insert(policy_id, 0);
    }
    Ok(Accepted::completed(next.generation, next.r#ref))
}
