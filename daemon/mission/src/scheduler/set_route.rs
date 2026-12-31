use akort_proto::v1;
use akort_proto::v1::{AgentState, ContextPolicy, IssueCode, RouteApplyTiming, RouteEventKind};

use super::accounts::resolve_route_account;
use super::dispatch_governance::{emit_model_approval_request, evaluate_dispatch_governance};
use super::parked_route::asks_for_parked_route;
use super::pending_route::{
    apply_manual_route_switch, has_carded_route, has_parked_dispatch, on_route_landed,
    set_route_pending, store_pending_route, supersede_pending_route,
};
use super::pin::{install_pin, turn_reconciled};
use super::policy::{refuse_remote_inference, resolve_policy, validate_route};
use crate::error::{invalid, issue, not_found, revision_conflict};
use crate::mission::{blockers, enum_field, mission_of_agent, refresh_mission, set_agent_state};
use crate::routing::governance::{ChainEntry, DispatchKind, GovernanceDecision};
use crate::spawn_admission::reject_reason_rejection;
use crate::state::agent_state;
use crate::storage::{Accepted, Decision, Tx};

#[doc(hidden)]
pub fn set_agent_route(tx: &mut Tx, request: &v1::SetAgentRouteRequest) -> Decision {
    let agent = tx
        .get::<v1::Agent>(&request.agent_id)
        .cloned()
        .ok_or_else(not_found)?;
    let target_route = request.target_route.clone().ok_or_else(invalid)?;
    let exec_env = if agent.execution_environment_id.is_empty() {
        tx.env.to_owned()
    } else {
        agent.execution_environment_id.clone()
    };
    if target_route.model_key.is_empty() {
        return Err(invalid());
    }
    validate_route(&target_route, &exec_env)?;
    refuse_remote_inference(&target_route)?;
    let context_policy: ContextPolicy = enum_field("context_policy", request.context_policy)?;
    let apply_timing: RouteApplyTiming = enum_field("apply_timing", request.apply_timing)?;
    let existing_pin = tx.get::<v1::Pin>(&request.agent_id).cloned();
    let cur_gen = existing_pin.as_ref().map_or(0, |pin| pin.generation);
    if request.expected_generation != cur_gen {
        let mut rejection = revision_conflict(cur_gen);
        if let Some(winner) = existing_pin.as_ref().and_then(|pin| pin.r#ref.clone()) {
            rejection = rejection.with_winner(winner);
        }
        return Err(rejection);
    }
    let account_key = resolve_route_account(
        tx,
        &request.agent_id,
        &target_route,
        request.target_account_key.as_deref(),
    )?;
    // An explicit choice replaces the one a waiting spawn still had to make.
    if let Some(meta) = tx.internal().agents.get_mut(&request.agent_id) {
        meta.spawn_route = None;
    }
    let turn_settled = tx
        .internal_ref()
        .agents
        .get(&request.agent_id)
        .is_some_and(|meta| meta.turn_settled);
    // An open restart (e.g. enqueued by a deferred model switch) owns the current turn fence until its own turn settles.
    let restart_open = crate::handoff::restart_open(tx, &request.agent_id)?;
    let mid_turn =
        (agent_state(&agent) == Some(AgentState::Running) && !turn_settled) || restart_open;
    if asks_for_parked_route(tx, &request.agent_id, &target_route, &account_key)
        && blockers::retry_now(tx, &request.agent_id)?
    {
        let pin = tx.get::<v1::Pin>(&request.agent_id);
        let (generation, result) = pin.map_or((0, None), |pin| (pin.generation, pin.r#ref.clone()));
        return Ok(match has_carded_route(tx, &request.agent_id)? {
            // The approval no longer held, so the owner is asked again.
            true => Accepted::intent(generation, result),
            false => Accepted::completed(generation, result),
        });
    }
    if let Some(pin) = existing_pin
        .as_ref()
        .filter(|pin| crate::handoff::keeps_pin(pin, &target_route, &account_key))
    {
        // Asking for the pin a parked dispatch already has decides nothing: its card still stands.
        if !has_parked_dispatch(tx, &request.agent_id) {
            supersede_pending_route(tx, &request.agent_id, pin)?;
            on_route_landed(tx, &request.agent_id)?;
        }
        return Ok(Accepted::completed(pin.generation, pin.r#ref.clone()));
    }
    match apply_timing {
        RouteApplyTiming::NextTurn if mid_turn => {
            let pending = set_route_pending(
                tx,
                request,
                &target_route,
                request.target_account_key.clone(),
                context_policy,
                cur_gen,
            );
            store_pending_route(tx, &request.agent_id, pending)?;
            Ok(Accepted::intent(
                cur_gen,
                existing_pin.and_then(|pin| pin.r#ref),
            ))
        }
        RouteApplyTiming::Immediate if !turn_reconciled(tx, &request.agent_id)? => {
            Err(issue(IssueCode::OwnershipUncertain))
        }
        RouteApplyTiming::NextTurn | RouteApplyTiming::Immediate => {
            let mission_id = mission_of_agent(tx.state(), &request.agent_id).unwrap_or_default();
            let standard_primary = resolve_policy(
                tx.state(),
                &mission_id,
                &agent.role_key,
                &target_route.pool_key,
            )
            .and_then(|policy| policy.primary)
            .map(|route| route.model_key);
            match evaluate_dispatch_governance(
                tx,
                DispatchKind::SetAgentRoute,
                &mission_id,
                &request.agent_id,
                &agent.role_key,
                &target_route,
                &account_key,
                ChainEntry::Standard,
                standard_primary.as_deref(),
                false,
            )? {
                GovernanceDecision::Admit { .. } => {}
                GovernanceDecision::Reject(reason) => {
                    return Err(reject_reason_rejection(reason));
                }
                GovernanceDecision::NeedsOwnerApproval {
                    approval_id, tuple, ..
                } => {
                    let pending = set_route_pending(
                        tx,
                        request,
                        &target_route,
                        Some(account_key.clone()),
                        context_policy,
                        cur_gen,
                    );
                    store_pending_route(tx, &request.agent_id, pending)?;
                    emit_model_approval_request(
                        tx,
                        &request.agent_id,
                        &mission_id,
                        &agent.role_key,
                        &approval_id,
                        &tuple,
                        standard_primary.as_deref().unwrap_or_default(),
                    );
                    set_agent_state(tx, &request.agent_id, AgentState::NeedsYou)?;
                    refresh_mission(tx, &mission_id);
                    return Ok(Accepted::intent(
                        cur_gen,
                        existing_pin.and_then(|pin| pin.r#ref),
                    ));
                }
            }
            use crate::handoff::Source;
            let released = existing_pin
                .is_none()
                .then(|| crate::handoff::released_pin(tx, &request.agent_id, u64::MAX))
                .flatten();
            let reinstalling_released_route = released.as_ref().is_none_or(|pin| {
                let mut prior = pin.clone();
                if prior.account_key.is_empty()
                    && let Some(account) = tx
                        .rows::<v1::RouteEvent>()
                        .values()
                        .find(|event| {
                            event.agent_id == request.agent_id
                                && event.pin_generation == pin.generation
                                && !event.from_account_key.is_empty()
                        })
                        .map(|event| event.from_account_key.clone())
                {
                    prior.account_key = account;
                }
                crate::handoff::keeps_pin(&prior, &target_route, &account_key)
            });
            // Reinstalling the released route after an unpinned resume matches pin_initial_route so a waiting Send is not blocked or closed.
            let awaiting_repin = existing_pin.is_none()
                && context_policy != ContextPolicy::Fresh
                && reinstalling_released_route
                && tx
                    .internal_ref()
                    .agents
                    .get(&request.agent_id)
                    .is_some_and(|meta| meta.awaiting_repin);
            if awaiting_repin {
                if restart_open || (apply_timing == RouteApplyTiming::Immediate && !turn_settled) {
                    return Err(issue(IssueCode::OwnershipUncertain));
                }
                let next = install_pin(
                    tx,
                    &request.agent_id,
                    target_route,
                    &account_key,
                    RouteEventKind::ManualSwitch,
                    None,
                    "manual_switch",
                )?;
                supersede_pending_route(tx, &request.agent_id, &next)?;
                on_route_landed(tx, &request.agent_id)?;
                tx.wake_outbox();
                return Ok(Accepted::completed(next.generation, next.r#ref));
            }
            let source = existing_pin
                .as_ref()
                .map(Source::Installed)
                .or(released.as_ref().map(Source::Released));
            crate::handoff::gate(
                tx,
                &request.agent_id,
                source,
                &target_route,
                &account_key,
                context_policy,
                apply_timing == RouteApplyTiming::Immediate && !turn_settled,
            )?;
            let next = apply_manual_route_switch(
                tx,
                &request.agent_id,
                target_route,
                &account_key,
                context_policy,
                existing_pin.as_ref(),
                "manual_switch",
            )?;
            if existing_pin.is_none() {
                on_route_landed(tx, &request.agent_id)?;
            }
            Ok(Accepted::completed(next.generation, next.r#ref))
        }
    }
}
