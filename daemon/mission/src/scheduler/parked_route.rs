use akort_proto::v1;
use akort_proto::v1::{AgentState, ContextPolicy, IssueCode, RouteEventKind};
use prost::Message;

use super::accounts::{resolve_route_account, route_accounts};
use super::dispatch_governance::{dispatch_endpoint_fingerprint, evaluate_dispatch_governance};
use super::failback::policy_primary;
use super::pending_route::{
    apply_manual_route_switch, awaits_dispatch_approval, deny_fallback_state, has_parked_dispatch,
    ledger_state, parked_switch_card, settle_pending_route_blocked, settle_pending_route_completed,
    unbind_parked_switch_cards,
};
use super::pin::install_pin;
use super::policy::{refuse_remote_inference, resolve_policy, validate_route};
use super::review_family::{cross_family_ok, reviewer_author};
use super::turn_boundary::{land_requested_switch, park_on_card};
use super::waiting::account_wait_reason;
use crate::capacity::InFlight;
use crate::error::{issue, not_found};
use crate::mission::{mission_of_agent, refresh_mission, set_agent_state};
use crate::routing::governance::{self, ChainEntry, DispatchKind, GovernanceDecision};
use crate::spawn_admission::{governance_rejection, reject_reason_rejection};
use crate::state::PendingRouteSwitch;
use crate::storage::Tx;

fn resume_approved_pin(
    tx: &mut Tx,
    agent_id: &str,
    pending: &PendingRouteSwitch,
    agent: &v1::Agent,
) -> Result<(), crate::error::Rejection> {
    let target_route = v1::RouteTarget::decode(pending.route_bytes.as_slice())
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let existing_pin = tx.get::<v1::Pin>(agent_id).cloned();
    let account_key = match pending.account_key.clone().filter(|key| !key.is_empty()) {
        Some(key) => key,
        None => resolve_route_account(tx, agent_id, &target_route, None)?,
    };
    let was_settled = turn_settled(tx, agent_id);
    let next = match existing_pin {
        None => install_pin(
            tx,
            agent_id,
            target_route,
            &account_key,
            RouteEventKind::Pinned,
            None,
            "launch_approved",
        )?,
        Some(pin) if crate::handoff::keeps_pin(&pin, &target_route, &account_key) => pin,
        Some(pin) => {
            let context_policy =
                ContextPolicy::try_from(pending.context_policy).unwrap_or(ContextPolicy::Keep);
            let exec_env = if agent.execution_environment_id.is_empty() {
                tx.env.to_owned()
            } else {
                agent.execution_environment_id.clone()
            };
            validate_route(&target_route, &exec_env)?;
            crate::handoff::gate(
                tx,
                agent_id,
                Some(crate::handoff::Source::Installed(&pin)),
                &target_route,
                &account_key,
                context_policy,
                false,
            )?;
            apply_manual_route_switch(
                tx,
                agent_id,
                target_route,
                &account_key,
                context_policy,
                Some(&pin),
                "manual_switch_approved",
            )?
        }
    };
    settle_pending_route_completed(tx, agent_id, pending.clone(), &next)?;
    resume_parked_turn(tx, agent_id, was_settled)
}

pub(super) fn turn_settled(tx: &Tx, agent_id: &str) -> bool {
    tx.internal_ref()
        .agents
        .get(agent_id)
        .is_none_or(|meta| meta.turn_settled)
}

/// F553: `Running` only while a turn is actually in flight or enqueued; otherwise the agent idles in `Waiting`.
fn resume_parked_turn(
    tx: &mut Tx,
    agent_id: &str,
    was_settled: bool,
) -> Result<(), crate::error::Rejection> {
    let flushed = crate::mission::delivery::start_queued_work(tx, agent_id)?;
    let started = flushed || !was_settled || crate::handoff::restart_open(tx, agent_id)?;
    let state = if started {
        AgentState::Running
    } else {
        AgentState::Waiting
    };
    set_agent_state(tx, agent_id, state)?;
    tx.wake_outbox();
    Ok(())
}

fn resume_denied_primary(
    tx: &mut Tx,
    agent_id: &str,
    pending: &PendingRouteSwitch,
    agent: &v1::Agent,
    mission_id: &str,
) -> Result<(), crate::error::Rejection> {
    let primary = resolve_policy(tx.state(), mission_id, &agent.role_key, "")
        .and_then(|policy| policy.primary)
        .or_else(|| policy_primary(tx.state(), agent_id));
    let Some(primary_route) = primary else {
        return deny_fallback_state(tx, agent_id);
    };
    let author = reviewer_author(tx.state(), agent_id);
    if cross_family_ok(tx.state(), author.as_deref(), &primary_route).is_err() {
        return deny_fallback_state(tx, agent_id);
    }
    if let Err(refusal) = refuse_remote_inference(&primary_route) {
        tracing::warn!(
            code = "denied_route_primary_refused",
            %agent_id,
            environment_id = %primary_route.environment_id,
            harness_key = %primary_route.harness_key,
            model_key = %primary_route.model_key,
            reason = ?refusal.issue(),
            "the policy's primary cannot replace a denied route; the agent keeps what it has"
        );
        return deny_fallback_state(tx, agent_id);
    }
    let in_flight = InFlight::read(tx, agent_id)?;
    let Some(account_key) = route_accounts(tx, &in_flight, &primary_route, None, None)?
        .into_iter()
        .find(|key| {
            tx.get::<v1::Account>(key)
                .is_some_and(|account| account.harness_key == primary_route.harness_key)
        })
    else {
        return deny_fallback_state(tx, agent_id);
    };
    let standard_primary = primary_route.model_key.clone();
    let was_settled = turn_settled(tx, agent_id);
    match evaluate_dispatch_governance(
        tx,
        DispatchKind::FreshLaunch,
        mission_id,
        agent_id,
        &agent.role_key,
        &primary_route,
        &account_key,
        ChainEntry::Standard,
        Some(&standard_primary),
        false,
    )? {
        GovernanceDecision::Admit { .. } => {}
        GovernanceDecision::Reject(_) | GovernanceDecision::NeedsOwnerApproval { .. } => {
            return deny_fallback_state(tx, agent_id);
        }
    }
    let existing_pin = tx.get::<v1::Pin>(agent_id).cloned();
    match existing_pin {
        None => {
            install_pin(
                tx,
                agent_id,
                primary_route,
                &account_key,
                RouteEventKind::Pinned,
                None,
                "denial_fallback_primary",
            )?;
        }
        Some(pin) if crate::handoff::keeps_pin(&pin, &primary_route, &account_key) => {}
        Some(pin) => {
            let context_policy =
                ContextPolicy::try_from(pending.context_policy).unwrap_or(ContextPolicy::Keep);
            let exec_env = if agent.execution_environment_id.is_empty() {
                tx.env.to_owned()
            } else {
                agent.execution_environment_id.clone()
            };
            validate_route(&primary_route, &exec_env)?;
            crate::handoff::gate(
                tx,
                agent_id,
                Some(crate::handoff::Source::Installed(&pin)),
                &primary_route,
                &account_key,
                context_policy,
                false,
            )?;
            apply_manual_route_switch(
                tx,
                agent_id,
                primary_route,
                &account_key,
                context_policy,
                Some(&pin),
                "denial_fallback_primary",
            )?;
        }
    }
    resume_parked_turn(tx, agent_id, was_settled)
}

/// Admits an approved parked route as things stand now: it lands, the owner is asked again because the approval was
/// spent or went stale, or the refusal says why the account cannot take it yet.
fn land_approved_route(
    tx: &mut Tx,
    agent_id: &str,
    pending: PendingRouteSwitch,
    agent: &v1::Agent,
    mission_id: &str,
) -> Result<(), crate::error::Rejection> {
    let route = v1::RouteTarget::decode(pending.route_bytes.as_slice())
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let account_key = pending.account_key.clone().unwrap_or_default();
    let standard_primary = resolve_policy(tx.state(), mission_id, &agent.role_key, &route.pool_key)
        .and_then(|policy| policy.primary)
        .map(|primary| primary.model_key);
    // Slots gate a new launch on the account, not the pin that already runs there.
    let on_account = tx
        .get::<v1::Pin>(agent_id)
        .is_some_and(|pin| pin.account_key == account_key);
    let kind = match (awaits_dispatch_approval(&pending), on_account) {
        (false, _) => DispatchKind::SetAgentRoute,
        (true, true) => DispatchKind::WarmReviewer,
        (true, false) => DispatchKind::FreshLaunch,
    };
    match evaluate_dispatch_governance(
        tx,
        kind,
        mission_id,
        agent_id,
        &agent.role_key,
        &route,
        &account_key,
        ChainEntry::Standard,
        standard_primary.as_deref(),
        on_account,
    )? {
        GovernanceDecision::Admit { .. } => resume_approved_pin(tx, agent_id, &pending, agent),
        GovernanceDecision::NeedsOwnerApproval {
            approval_id, tuple, ..
        } => {
            tracing::warn!(%agent_id, %approval_id, "the approval of a parked route no longer holds; the owner is asked again");
            let primary = standard_primary.as_deref().unwrap_or_default();
            park_on_card(tx, agent_id, pending, &approval_id, &tuple, primary)
        }
        GovernanceDecision::Reject(reason) => {
            let why = account_wait_reason(tx, &account_key, &route.model_key, &reason);
            Err(reject_reason_rejection(reason).with_reason(&why))
        }
    }
}

/// Whether the owner asks for exactly the route `agent_id` already has parked.
pub(super) fn asks_for_parked_route(
    tx: &Tx,
    agent_id: &str,
    route: &v1::RouteTarget,
    account_key: &str,
) -> bool {
    let agents = &tx.internal_ref().agents;
    let Some(pending) = agents.get(agent_id).and_then(|m| m.pending_route.as_ref()) else {
        return false;
    };
    let parked = v1::Pin {
        route: v1::RouteTarget::decode(pending.route_bytes.as_slice()).ok(),
        account_key: pending.account_key.clone().unwrap_or_default(),
        ..Default::default()
    };
    parked.route.is_some() && crate::handoff::keeps_pin(&parked, route, account_key)
}

/// A Stop or terminal agent keeps nothing parked once its last card is decided.
pub(crate) fn retire_parked_route(
    tx: &mut Tx,
    agent_id: &str,
) -> Result<(), crate::error::Rejection> {
    unbind_parked_switch_cards(tx, agent_id, None);
    let pending = tx
        .internal()
        .agents
        .get_mut(agent_id)
        .and_then(|meta| meta.pending_route.take());
    match pending {
        Some(pending) => reject_parked_route(tx, agent_id, pending),
        None => Ok(()),
    }
}

/// Applies the pending route: a carded one follows its card's decision, a requested switch its turn's end. Only
/// `mission::blockers` calls it, after the start gate.
pub(crate) fn settle_pending_route(
    tx: &mut Tx,
    agent_id: &str,
) -> Result<(), crate::error::Rejection> {
    let agent = tx
        .get::<v1::Agent>(agent_id)
        .cloned()
        .ok_or_else(not_found)?;
    // F571: the last blocker to close may be a superseded card; the parked switch follows its own card's decision.
    let (pending, approved, current) = match parked_switch_card(tx, agent_id)? {
        Some((card_id, None)) => {
            tracing::error!(%agent_id, %card_id, "a closed model approval card has no readable decision");
            return Err(issue(IssueCode::Unsupported));
        }
        Some((card_id, Some(decided))) => {
            let current = parked_route_for_approval(tx, agent_id, &card_id, decided)?.is_some();
            unbind_parked_switch_cards(tx, agent_id, None);
            let pending = tx
                .internal()
                .agents
                .get_mut(agent_id)
                .and_then(|meta| meta.pending_route.take());
            (pending.ok_or_else(not_found)?, decided, current)
        }
        None if has_parked_dispatch(tx, agent_id) => {
            tracing::error!(%agent_id, "a parked agent has no model approval card");
            return Err(issue(IssueCode::GateBlocked).with_reason(
                "its model approval request is missing. Choose a model for this agent.",
            ));
        }
        None => return land_requested_switch(tx, agent_id),
    };
    let mission_id = mission_of_agent(tx.state(), agent_id).unwrap_or_default();
    let current_pin = tx.get::<v1::Pin>(agent_id).cloned();
    let cur_gen = current_pin.as_ref().map_or(0, |pin| pin.generation);
    let stale =
        !current || (!pending.command_id.is_empty() && cur_gen != pending.requested_generation);
    // Disabling an account keeps its generation, so the approval holds again once it is enabled.
    let disabled = approved && {
        let account_key = pending.account_key.as_deref().unwrap_or_default();
        governance::account_generation(tx.sql, account_key)
            .map_err(governance_rejection)?
            .is_none()
    };
    let result = if stale && !disabled && !pending.command_id.is_empty() {
        // F562/F571: the pin or the carded endpoint moved while the switch waited on the owner; it never lands.
        settle_pending_route_blocked(
            tx,
            agent_id,
            pending,
            IssueCode::RevisionConflict,
            cur_gen,
            current_pin.and_then(|pin| pin.r#ref),
            None,
        )
        .and_then(|()| {
            if tx.get::<v1::Pin>(agent_id).is_some() {
                let was_settled = turn_settled(tx, agent_id);
                resume_parked_turn(tx, agent_id, was_settled)
            } else {
                deny_fallback_state(tx, agent_id)
            }
        })
    } else if approved {
        land_approved_route(tx, agent_id, pending, &agent, &mission_id)
    } else if !pending.command_id.is_empty() {
        reject_parked_route(tx, agent_id, pending).and_then(|()| {
            if tx.get::<v1::Pin>(agent_id).is_some() {
                let was_settled = turn_settled(tx, agent_id);
                resume_parked_turn(tx, agent_id, was_settled)
            } else {
                deny_fallback_state(tx, agent_id)
            }
        })
    } else {
        resume_denied_primary(tx, agent_id, &pending, &agent, &mission_id)
    };
    if !mission_id.is_empty() {
        refresh_mission(tx, &mission_id);
    }
    result
}

/// The agent's parked route when it is the one the owner card `approval_id` was raised for; what cannot be read is an
/// error, never a route that moved.
pub(super) fn parked_route_for_approval(
    tx: &Tx,
    agent_id: &str,
    approval_id: &str,
    approved: bool,
) -> Result<Option<PendingRouteSwitch>, crate::error::Rejection> {
    let unreadable = |what: &str| {
        tracing::error!(%agent_id, %approval_id, what, "a parked route cannot be read");
        issue(IssueCode::Unsupported)
    };
    let (Some(request), Some(agent)) = (
        tx.get::<v1::OwnerRequest>(approval_id),
        tx.get::<v1::Agent>(agent_id),
    ) else {
        return Ok(None);
    };
    let Some(v1::owner_request::Body::ModelApproval(body)) = request.body.as_ref() else {
        return Ok(None);
    };
    let agents = &tx.internal_ref().agents;
    let Some(pending) = agents.get(agent_id).and_then(|m| m.pending_route.clone()) else {
        return Ok(None);
    };
    let binding = body
        .binding
        .as_ref()
        .ok_or_else(|| unreadable("the card has no binding"))?;
    let role_key = &agent.role_key;
    if request.source_id != agent_id || binding.role_key != *role_key {
        return Ok(None);
    }
    // Another turn may spend a `once` approval while a second blocker keeps this route parked.
    if approved && ledger_state(tx.sql, approval_id)?.as_deref() == Some("used") {
        return Ok(None);
    }
    let route = v1::RouteTarget::decode(pending.route_bytes.as_slice())
        .map_err(|_| unreadable("its route does not decode"))?;
    let account = pending
        .account_key
        .as_deref()
        .ok_or_else(|| unreadable("it names no account"))?;
    // F566/F571: an approval binds live endpoint, account generation and policy revision; a denial retires even after they moved.
    let (fingerprint, account_generation, policy_revision) = if approved {
        let generation =
            governance::account_generation(tx.sql, account).map_err(governance_rejection)?;
        let Some(generation) = generation else {
            return Ok(None);
        };
        let policy = governance::load_policy(tx.sql, role_key, &route.model_key)
            .map_err(governance_rejection)?;
        (
            dispatch_endpoint_fingerprint(tx.state(), &route, account),
            generation,
            policy.policy_revision,
        )
    } else {
        (
            carded_endpoint_fingerprint(&binding.route_spec)
                .map_err(|_| unreadable("its card's route spec does not decode"))?,
            binding.account_generation,
            binding.policy_revision,
        )
    };
    let carded = governance::ApprovalTuple::from_binding(binding)
        .map_err(|_| unreadable("its card's binding is invalid"))?;
    // A Local /v1 route without an endpoint makes no tuple: that endpoint is gone, so it is not the carded one.
    let parked = match governance::ApprovalTuple::new(
        &route,
        &route.harness_key,
        account,
        fingerprint.as_deref(),
        account_generation,
        policy_revision,
    ) {
        Ok(parked) => parked,
        Err(_) if fingerprint.is_none() && route.harness_key == governance::LOCAL_V1_ADAPTER => {
            return Ok(None);
        }
        Err(_) => return Err(unreadable("its route makes no approval tuple")),
    };
    Ok((parked == carded).then_some(pending))
}

/// The Local /v1 endpoint fingerprint an owner card's `route_spec` was raised for; `None` for any other adapter.
fn carded_endpoint_fingerprint(route_spec: &str) -> Result<Option<String>, serde_json::Error> {
    let [adapter, _, _, _, fingerprint] = serde_json::from_str::<[String; 5]>(route_spec)?;
    Ok((adapter == governance::LOCAL_V1_ADAPTER).then_some(fingerprint))
}

/// Settles a parked `SetAgentRoute` receipt as `GateBlocked`; parked spawns carry no receipt.
fn reject_parked_route(
    tx: &mut Tx,
    agent_id: &str,
    pending: PendingRouteSwitch,
) -> Result<(), crate::error::Rejection> {
    let pin = tx.get::<v1::Pin>(agent_id);
    let generation = pin.map_or(0, |pin| pin.generation);
    let winner = pin.and_then(|pin| pin.r#ref.clone());
    settle_pending_route_blocked(
        tx,
        agent_id,
        pending,
        IssueCode::GateBlocked,
        generation,
        winner,
        None,
    )
}
