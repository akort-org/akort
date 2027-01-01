use akort_proto::v1;
use akort_proto::v1::{ContextPolicy, IssueCode};
use prost::Message;

use super::accounts::{aimd_grow, resolve_route_account};
use super::dispatch_governance::{emit_model_approval_request, evaluate_dispatch_governance};
use super::failback::{move_to_primary, plan_primary, policy_primary};
use super::initial_route;
use super::pending_route::{
    apply_manual_route_switch, has_pending_route, keep_parked, parked_switch_card,
    settle_pending_route_blocked, settle_pending_route_completed, settle_pending_route_rejected,
};
use super::pin::turn_reconciled;
use super::policy::{refuse_remote_inference, resolve_policy, validate_route};
use super::review_family::{cross_family_ok, reviewer_author};
use super::unbound::restart_pending;
use crate::error::{issue, not_found};
use crate::mission::{blockers, mission_of_agent, refresh_mission, start_gate};
use crate::routing::governance::{self, ChainEntry, DispatchKind, GovernanceDecision};
use crate::state::{AgentMeta, PendingRouteSwitch};
use crate::storage::Tx;

/// Records the end of `(turn_id, turn_generation)` on `pin_generation`; stale attempts or pins are rejected.
#[doc(hidden)]
pub fn turn_boundary(
    tx: &mut Tx,
    agent_id: &str,
    turn_id: &str,
    turn_generation: u64,
    pin_generation: u64,
) -> Result<Option<v1::Pin>, crate::error::Rejection> {
    let next = settle_turn_boundary(tx, agent_id, turn_id, turn_generation, pin_generation)?;
    // After any route switch, so a nudge or wake Send is fenced to the refreshed pin like an owner Send.
    crate::mission::control::on_turn_end(tx, agent_id)?;
    crate::mission::waves::on_turn_settled(tx, agent_id)?;
    Ok(next)
}

/// The fences every turn end passes: the agent's current turn on its current pin, with ownership reconciled.
pub(super) fn turn_end_fence(
    tx: &Tx,
    agent_id: &str,
    turn_id: &str,
    turn_generation: u64,
    pin_generation: u64,
) -> Result<(AgentMeta, Option<v1::Pin>), crate::error::Rejection> {
    let meta = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .cloned()
        .ok_or_else(not_found)?;
    let existing_pin = tx.get::<v1::Pin>(agent_id).cloned();
    let generation = existing_pin.as_ref().map(|pin| pin.generation);
    if turn_id.is_empty()
        || meta.turn_id != turn_id
        || turn_generation == 0
        || meta.turn_generation != turn_generation
        || generation != Some(pin_generation)
    {
        return Err(issue(IssueCode::StaleTurn));
    }
    if !turn_reconciled(tx, agent_id)? {
        return Err(issue(IssueCode::OwnershipUncertain));
    }
    Ok((meta, existing_pin))
}

/// Whether an open turn can still pass [`turn_end_fence`] on this pin; a question changes the agent's state, not that.
pub(super) fn turn_ends_on_pin(tx: &Tx, agent_id: &str) -> bool {
    let meta = tx.internal_ref().agents.get(agent_id);
    meta.is_some_and(|meta| {
        !meta.turn_settled && !meta.turn_id.is_empty() && meta.turn_generation != 0
    }) && tx.get::<v1::Pin>(agent_id).is_some()
        && !start_gate::has_ended(tx, agent_id)
}

/// The governance input both requested switches and undecided cards are judged by, as things stand now.
fn judge_pending_route(
    tx: &mut Tx,
    agent_id: &str,
    route: &v1::RouteTarget,
    account_key: &str,
) -> Result<(GovernanceDecision, String), crate::error::Rejection> {
    let mission_id = mission_of_agent(tx.state(), agent_id).unwrap_or_default();
    let role_key = tx
        .get::<v1::Agent>(agent_id)
        .map(|agent| agent.role_key.clone())
        .unwrap_or_default();
    let standard_primary = resolve_policy(tx.state(), &mission_id, &role_key, &route.pool_key)
        .and_then(|policy| policy.primary)
        .map(|primary| primary.model_key);
    let pinned = tx.get::<v1::Pin>(agent_id).is_some();
    let decision = evaluate_dispatch_governance(
        tx,
        DispatchKind::SetAgentRoute,
        &mission_id,
        agent_id,
        &role_key,
        route,
        account_key,
        ChainEntry::Standard,
        standard_primary.as_deref(),
        pinned,
    )?;
    Ok((decision, standard_primary.unwrap_or_default()))
}

/// Parks `pending` on the card `approval_id` and asks the owner.
pub(super) fn park_on_card(
    tx: &mut Tx,
    agent_id: &str,
    pending: PendingRouteSwitch,
    approval_id: &str,
    tuple: &governance::ApprovalTuple,
    primary_model: &str,
) -> Result<(), crate::error::Rejection> {
    keep_parked(tx, agent_id, pending)?;
    let mission_id = mission_of_agent(tx.state(), agent_id).unwrap_or_default();
    let role_key = tx
        .get::<v1::Agent>(agent_id)
        .map(|agent| agent.role_key.clone())
        .unwrap_or_default();
    emit_model_approval_request(
        tx,
        agent_id,
        &mission_id,
        &role_key,
        approval_id,
        tuple,
        primary_model,
    );
    refresh_mission(tx, &mission_id);
    Ok(())
}

/// At a turn's end an undecided card that no longer matches the live account or policy is asked again; nothing lands.
fn refresh_open_card(tx: &mut Tx, agent_id: &str) -> Result<(), crate::error::Rejection> {
    let Some((card_id, None)) = parked_switch_card(tx, agent_id)? else {
        return Ok(());
    };
    let agents = &tx.internal_ref().agents;
    let Some(pending) = agents.get(agent_id).and_then(|m| m.pending_route.clone()) else {
        return Ok(());
    };
    let route = v1::RouteTarget::decode(pending.route_bytes.as_slice())
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let account_key = pending.account_key.clone().unwrap_or_default();
    match judge_pending_route(tx, agent_id, &route, &account_key)? {
        (
            GovernanceDecision::NeedsOwnerApproval {
                approval_id, tuple, ..
            },
            primary,
        ) if approval_id != card_id => {
            park_on_card(tx, agent_id, pending, &approval_id, &tuple, &primary)
        }
        _ => Ok(()),
    }
}

/// Lands a next-turn switch whose turn has ended; one that is refused settles its own receipt.
pub(super) fn land_requested_switch(
    tx: &mut Tx,
    agent_id: &str,
) -> Result<(), crate::error::Rejection> {
    let existing_pin = tx.get::<v1::Pin>(agent_id).cloned();
    let pin_generation = existing_pin.as_ref().map_or(0, |pin| pin.generation);
    let winner = existing_pin.as_ref().and_then(|pin| pin.r#ref.clone());
    let pending = tx
        .internal()
        .agents
        .get_mut(agent_id)
        .and_then(|meta| meta.pending_route.take())
        .ok_or_else(not_found)?;
    if pending.requested_generation != pin_generation {
        return settle_pending_route_rejected(
            tx,
            agent_id,
            pending,
            IssueCode::RevisionConflict,
            pin_generation,
            winner,
        );
    }
    let route = v1::RouteTarget::decode(pending.route_bytes.as_slice())
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let exec_env = initial_route::execution_env(tx, agent_id);
    let resolved = validate_route(&route, &exec_env).and_then(|_| {
        let wanted = pending.account_key.as_deref();
        resolve_route_account(tx, agent_id, &route, wanted)
    });
    let account_key = match resolved {
        Ok(account_key) => account_key,
        Err(rejection) if rejection.code() == Some(IssueCode::Unsupported) => {
            return Err(rejection);
        }
        Err(rejection) => {
            let blockers = rejection.issue().blockers.clone();
            return settle_pending_route_blocked(
                tx,
                agent_id,
                pending,
                IssueCode::GateBlocked,
                pin_generation,
                winner,
                blockers,
            );
        }
    };
    let context_policy =
        ContextPolicy::try_from(pending.context_policy).unwrap_or(ContextPolicy::Keep);
    let kept = existing_pin
        .as_ref()
        .is_some_and(|pin| crate::handoff::keeps_pin(pin, &route, &account_key));
    if !kept {
        // Refused while the restart it needs cannot be enqueued: the switch stays pending for the next retry.
        crate::handoff::gate(
            tx,
            agent_id,
            existing_pin.as_ref().map(crate::handoff::Source::Installed),
            &route,
            &account_key,
            context_policy,
            false,
        )?;
    }
    let (decision, primary) = judge_pending_route(tx, agent_id, &route, &account_key)?;
    match (decision, existing_pin) {
        (GovernanceDecision::Reject(_), _) => settle_pending_route_blocked(
            tx,
            agent_id,
            pending,
            IssueCode::GateBlocked,
            pin_generation,
            winner,
            None,
        ),
        (
            GovernanceDecision::NeedsOwnerApproval {
                approval_id, tuple, ..
            },
            _,
        ) => {
            let pending = PendingRouteSwitch {
                account_key: Some(account_key),
                ..pending
            };
            park_on_card(tx, agent_id, pending, &approval_id, &tuple, &primary)
        }
        (GovernanceDecision::Admit { .. }, Some(pin)) if kept => {
            settle_pending_route_completed(tx, agent_id, pending, &pin)
        }
        (GovernanceDecision::Admit { .. }, existing_pin) => {
            let next = apply_manual_route_switch(
                tx,
                agent_id,
                route,
                &account_key,
                context_policy,
                existing_pin.as_ref(),
                "manual_switch_next_turn",
            )?;
            settle_pending_route_completed(tx, agent_id, pending, &next)
        }
    }
}

fn settle_turn_boundary(
    tx: &mut Tx,
    agent_id: &str,
    turn_id: &str,
    turn_generation: u64,
    pin_generation: u64,
) -> Result<Option<v1::Pin>, crate::error::Rejection> {
    let (meta, existing_pin) =
        turn_end_fence(tx, agent_id, turn_id, turn_generation, pin_generation)?;
    if !meta.turn_settled {
        if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
            meta.turn_settled = true;
        }
        if let Some(pin) = &existing_pin
            && let Some(account) = tx.internal().accounts.get_mut(&pin.account_key)
        {
            aimd_grow(account);
        }
    }
    if has_pending_route(tx, agent_id) {
        refresh_open_card(tx, agent_id)?;
        let settled = blockers::retry_parked_route(tx, agent_id)?;
        let next = tx.get::<v1::Pin>(agent_id).cloned();
        if next.as_ref().map(|pin| pin.generation) != Some(pin_generation) {
            return Ok(next);
        }
        if settled || has_pending_route(tx, agent_id) {
            return Ok(None);
        }
    }
    if !meta.failback_pending {
        return Ok(None);
    }
    let primary = policy_primary(tx.state(), agent_id);
    let author = reviewer_author(tx.state(), agent_id);
    if primary.is_some_and(|route| {
        refuse_remote_inference(&route).is_err()
            || cross_family_ok(tx.state(), author.as_deref(), &route).is_err()
    }) {
        // Never onto a linked host, and a reviewer never onto its author's family; it stays on the fallback.
        if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
            meta.failback_pending = false;
        }
        return Ok(None);
    }
    let plan = match plan_primary(tx, agent_id) {
        Ok(plan) => plan,
        Err(refusal) if refusal.code() == Some(IssueCode::Unsupported) => return Err(refusal),
        Err(refusal) => {
            // The turn has ended either way; `failback_pending` stays for the next settlement.
            tracing::warn!(%agent_id, ?refusal, "a failback has no account to land on; it stays pending");
            return Ok(None);
        }
    };
    if plan.gate(tx).is_err() || restart_pending(tx, agent_id)? {
        // The restart cannot be enqueued now, or a Steer restarts the agent on this pin; `failback_pending` stays for the next settlement.
        return Ok(None);
    }
    move_to_primary(tx, agent_id, plan, "failback_next_turn").map(Some)
}
