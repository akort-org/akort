use akort_daemon_routing::families;
use akort_proto::v1;
use akort_proto::v1::{AgentState, ErrorClass, RouteEventKind, RouteExecutionMode};

use super::accounts::route_accounts;
use super::overlay::set_overlay;
use super::pin::install_pin;
use super::policy::{policy_id, policy_routes, validate_route};
use super::provider_report::outage_threshold_secs;
use super::review_family::{cross_family_ok, cross_family_wait, reviewer_author};
use crate::capacity::InFlight;
use crate::error::not_found;
use crate::mission::set_agent_state;
use crate::storage::Tx;

/// The first of the ranked `accounts` whose switch from `pin` to `route` the handoff gate admits: a gated warm account
/// never hides a lower-ranked eligible one.
pub(super) fn admitted_account(
    tx: &Tx,
    pin: &v1::Pin,
    route: &v1::RouteTarget,
    accounts: impl IntoIterator<Item = String>,
) -> Option<String> {
    use crate::handoff::{Route, Source, default_policy, gate};
    let from = Route::of_pin(pin);
    accounts.into_iter().find(|account| {
        let policy = default_policy(Some(from), Route::new(route, account));
        gate(
            tx,
            &pin.agent_id,
            Some(Source::Installed(pin)),
            route,
            account,
            policy,
            false,
        )
        .is_ok()
    })
}

/// Tier 1 (another healthy account in the same pool) then Tier 2 (the policy chain in order); queues the agent when neither admits.
#[doc(hidden)]
pub fn rollover(
    tx: &mut Tx,
    agent_id: &str,
    cause: Option<ErrorClass>,
    reason: &str,
) -> Result<Option<v1::Pin>, crate::error::Rejection> {
    if let Some(next) = try_rollover(tx, agent_id, cause, reason)? {
        return Ok(Some(next));
    }
    set_agent_state(tx, agent_id, AgentState::Queued)?;
    if cross_family_wait(tx.state(), reviewer_author(tx.state(), agent_id).as_deref()).is_some() {
        // The queue write stays so the account cooldown commits; the overlay makes the wait readable on the agent row.
        set_overlay(
            tx,
            agent_id,
            &v1::ProviderError {
                class: Some(ErrorClass::MacroQuotaExhausted as i32),
                reason_code: families::WAITING_ON_CROSS_FAMILY_QUOTA.to_owned(),
                ..Default::default()
            },
        );
    }
    Ok(None)
}

/// [`rollover`] without the queue fallback: `None` leaves the agent untouched.
pub(super) fn try_rollover(
    tx: &mut Tx,
    agent_id: &str,
    cause: Option<ErrorClass>,
    reason: &str,
) -> Result<Option<v1::Pin>, crate::error::Rejection> {
    let pin = tx.get::<v1::Pin>(agent_id).cloned().ok_or_else(not_found)?;
    let route = pin.route.clone().unwrap_or_default();
    let current_account = pin.account_key.clone();
    let author = reviewer_author(tx.state(), agent_id);
    let in_flight = InFlight::read(tx, agent_id)?;
    let tier1 = cross_family_ok(tx.state(), author.as_deref(), &route)
        .is_ok()
        .then(|| {
            route_accounts(
                tx,
                &in_flight,
                &route,
                Some(&current_account),
                Some(agent_id),
            )
            .map(|ranked| {
                let ranked = ranked
                    .into_iter()
                    .filter(|account| *account != current_account);
                admitted_account(tx, &pin, &route, ranked)
            })
        })
        .transpose()?
        .flatten();
    if let Some(account) = tier1 {
        let next = install_pin(
            tx,
            agent_id,
            route,
            &account,
            RouteEventKind::Rollover,
            cause,
            &format!("tier1_pool_rollover:{reason}"),
        )?;
        return Ok(Some(next));
    }
    let meta = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .cloned()
        .unwrap_or_default();
    let policy = meta
        .policy_id
        .as_ref()
        .and_then(|id| tx.get::<v1::FallbackPolicy>(id).cloned());
    let exec_env = tx
        .get::<v1::Agent>(agent_id)
        .map(|agent| agent.execution_environment_id.clone())
        .unwrap_or_else(|| tx.env.to_owned());
    if let Some(policy) = policy {
        for candidate in policy_routes(tx.state(), &policy) {
            if candidate.ordinal <= meta.route_ordinal {
                continue;
            }
            let triggered = match cause {
                Some(ErrorClass::MacroQuotaExhausted) => candidate.trigger.on_macro_quota,
                Some(ErrorClass::ProviderOutage) => {
                    outage_threshold_secs(&policy, &candidate.trigger).is_some()
                }
                Some(_) => false,
                None => true,
            };
            if !triggered
                || cross_family_ok(tx.state(), author.as_deref(), &candidate.route).is_err()
            {
                continue;
            }
            let Ok(mode) = validate_route(&candidate.route, &exec_env) else {
                continue;
            };
            let ranked = route_accounts(
                tx,
                &in_flight,
                &candidate.route,
                Some(&current_account),
                Some(agent_id),
            )?;
            let Some(account) = admitted_account(tx, &pin, &candidate.route, ranked) else {
                continue;
            };
            let next = install_pin(
                tx,
                agent_id,
                candidate.route.clone(),
                &account,
                RouteEventKind::Rollover,
                cause,
                &format!("tier2_fallback_chain:{reason}"),
            )?;
            if mode == RouteExecutionMode::RemoteInferenceLocalExecution {
                crate::remote::enqueue_slot_reservation(tx, agent_id, &next);
            }
            if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
                meta.route_ordinal = candidate.ordinal;
            }
            let policy_key = policy_id(&policy);
            let active = tx
                .internal()
                .policy_active_ordinal
                .entry(policy_key)
                .or_insert(0);
            *active = (*active).max(candidate.ordinal);
            return Ok(Some(next));
        }
    }
    Ok(None)
}
