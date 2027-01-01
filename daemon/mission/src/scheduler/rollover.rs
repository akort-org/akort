//! Moving an agent to another account or model: the search writes nothing, then the pin, its Sends and its hold change together.

use akort_daemon_routing::families;
use akort_proto::v1;
use akort_proto::v1::{AccountLifecycleStatus as Status, AgentState, ErrorClass, RouteEventKind};

use super::accounts::route_accounts;
use super::credential;
use super::failback::policy_primary;
use super::initial_route::{admitted_failover_account, execution_env};
use super::overlay::set_overlay;
use super::pin::install_pin;
use super::policy::{policy_id, policy_routes, refuse_remote_inference, validate_route};
use super::provider_report::outage_threshold_secs;
use super::review_family::{cross_family_ok, cross_family_wait, reviewer_author};
use super::unbound::{Unbound, unbound_from_pin};
use super::waiting::account_label;
use crate::capacity::{InFlight, now_ms};
use crate::error::{Rejection, not_found};
use crate::harness::session_store::turn_fence;
use crate::mission::{continue_pending_sends, set_agent_state, waves};
use crate::routing::governance;
use crate::state::{HoldReason, account_status};
use crate::storage::Tx;

/// The first of the ranked `accounts` whose switch from `pin` to `route` the handoff gate admits: a gated warm account
/// never hides a lower-ranked eligible one.
pub(super) fn admitted_account(
    tx: &Tx,
    pin: &v1::Pin,
    route: &v1::RouteTarget,
    accounts: impl IntoIterator<Item = String>,
) -> Option<String> {
    use crate::handoff::{Route, default_policy, failover_gate};
    let from = Route::of_pin(pin);
    accounts.into_iter().find(|account| {
        let policy = default_policy(Some(from), Route::new(route, account));
        failover_gate(tx, pin, route, account, policy).is_ok()
    })
}

/// Tier 1 (another healthy account in the same pool) then Tier 2 (the policy chain in order); queues the agent when neither admits.
/// An agent still bound to its pin is left as it is.
#[doc(hidden)]
pub fn rollover(
    tx: &mut Tx,
    agent_id: &str,
    cause: Option<ErrorClass>,
    reason: &str,
) -> Result<Option<v1::Pin>, crate::error::Rejection> {
    let unbound = match unbound_from_pin(tx, agent_id)? {
        Ok(unbound) => unbound,
        Err(bound) => {
            tracing::info!(%agent_id, ?bound, %reason, "no rollover: the agent's work belongs to its current pin");
            return Ok(None);
        }
    };
    if let Some(next) = try_rollover(tx, agent_id, cause, reason, &unbound)? {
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
fn try_rollover(
    tx: &mut Tx,
    agent_id: &str,
    cause: Option<ErrorClass>,
    reason: &str,
    unbound: &Unbound,
) -> Result<Option<v1::Pin>, Rejection> {
    let pin = tx.get::<v1::Pin>(agent_id).cloned().ok_or_else(not_found)?;
    let from = Departure {
        routes: vec![pin.route.clone().unwrap_or_default()],
        pin,
    };
    let leaving = from.pin.account_key.clone();
    match find_failover(tx, agent_id, &from, &leaving, cause, unbound)? {
        Some(found) => install_failover(tx, agent_id, found, cause, reason).map(Some),
        None => Ok(None),
    }
}

/// Where a failover starts: the pin the handoff gate compares with, and the routes to keep if another account can.
struct Departure {
    pin: v1::Pin,
    routes: Vec<v1::RouteTarget>,
}

/// An agent that was stopped has no pin: it leaves from the one it last ran on, else from its policy's primary route.
fn departure(tx: &Tx, agent_id: &str, leaving: &str) -> Option<Departure> {
    if let Some(pin) = tx.get::<v1::Pin>(agent_id).cloned() {
        let routes = vec![pin.route.clone().unwrap_or_default()];
        return Some(Departure { pin, routes });
    }
    let released = crate::handoff::released_pin(tx, agent_id, u64::MAX);
    let primary = policy_primary(tx.state(), agent_id);
    let mut routes: Vec<v1::RouteTarget> = released
        .iter()
        .filter_map(|pin| pin.route.clone())
        .collect();
    routes.extend(primary.filter(|primary| !routes.contains(primary)));
    let route = routes.first().cloned()?;
    let pin = released.unwrap_or_else(|| v1::Pin {
        agent_id: agent_id.to_owned(),
        route: Some(route),
        account_key: leaving.to_owned(),
        ..Default::default()
    });
    Some(Departure { pin, routes })
}

/// A route and account that admit the agent, ready to install.
struct Failover {
    route: v1::RouteTarget,
    account: String,
    /// The policy and the ordinal of its chain entry; `None` when the agent keeps its route.
    fallback: Option<(String, u64)>,
}

/// Tier 1, then tier 2, without writing. Only an account that dispatch would admit now is returned.
fn find_failover(
    tx: &Tx,
    agent_id: &str,
    from: &Departure,
    leaving: &str,
    cause: Option<ErrorClass>,
    unbound: &Unbound,
) -> Result<Option<Failover>, Rejection> {
    let author = reviewer_author(tx.state(), agent_id);
    let in_flight = InFlight::read(tx, agent_id)?;
    let exec_env = execution_env(tx, agent_id);
    let same_family =
        |route: &v1::RouteTarget| cross_family_ok(tx.state(), author.as_deref(), route).is_err();
    let admitted = |route: &v1::RouteTarget| -> Result<Option<String>, Rejection> {
        if refuse_remote_inference(route).is_err() {
            return Ok(None);
        }
        if let Some(why) = governance::effort_refusal(tx.state(), route, &exec_env) {
            tracing::info!(%agent_id, model_key = %route.model_key, why, "a failover passes over a route");
            return Ok(None);
        }
        let ranked = route_accounts(tx, &in_flight, route, Some(leaving), Some(agent_id))?;
        let others = ranked.into_iter().filter(|account| account != leaving);
        admitted_failover_account(tx, &in_flight, &from.pin, route, others, unbound)
    };
    for route in &from.routes {
        if same_family(route) {
            continue;
        }
        if let Some(account) = admitted(route)? {
            return Ok(Some(Failover {
                route: route.clone(),
                account,
                fallback: None,
            }));
        }
    }
    let meta = tx.internal_ref().agents.get(agent_id);
    let route_ordinal = meta.map_or(0, |meta| meta.route_ordinal);
    let policy = meta
        .and_then(|meta| meta.policy_id.as_ref())
        .and_then(|id| tx.get::<v1::FallbackPolicy>(id));
    let Some(policy) = policy else {
        return Ok(None);
    };
    for candidate in policy_routes(tx.state(), policy) {
        if candidate.ordinal <= route_ordinal {
            continue;
        }
        let outage_secs = || outage_threshold_secs(policy, &candidate.trigger);
        let triggered = match cause {
            Some(ErrorClass::MacroQuotaExhausted) => candidate.trigger.on_macro_quota,
            Some(ErrorClass::ProviderOutage) => {
                outage_secs().is_some_and(|secs| out_for(tx, leaving, secs))
            }
            // A login or an account that works no more has no trigger of its own: an entry meant for any failover takes it.
            Some(ErrorClass::FatalConfig) => {
                candidate.trigger.on_macro_quota || outage_secs().is_some()
            }
            Some(_) => false,
            None => true,
        };
        if !triggered
            || same_family(&candidate.route)
            || validate_route(&candidate.route, &exec_env).is_err()
        {
            continue;
        }
        if let Some(account) = admitted(&candidate.route)? {
            return Ok(Some(Failover {
                route: candidate.route,
                account,
                fallback: Some((policy_id(policy), candidate.ordinal)),
            }));
        }
    }
    Ok(None)
}

/// Whether the recorded outage of `account` has lasted `secs`; without a recorded start it has not.
fn out_for(tx: &Tx, account: &str, secs: u64) -> bool {
    let meta = tx.internal_ref().accounts.get(account);
    let threshold_ms = i64::try_from(secs)
        .unwrap_or(i64::MAX)
        .saturating_mul(1_000);
    meta.and_then(|meta| meta.outage_since_ms)
        .is_some_and(|since| now_ms(tx).saturating_sub(since) >= threshold_ms)
}

fn install_failover(
    tx: &mut Tx,
    agent_id: &str,
    found: Failover,
    cause: Option<ErrorClass>,
    reason: &str,
) -> Result<v1::Pin, Rejection> {
    let tier = match found.fallback {
        Some(_) => "tier2_fallback_chain",
        None => "tier1_pool_rollover",
    };
    let next = install_pin(
        tx,
        agent_id,
        found.route,
        &found.account,
        RouteEventKind::Rollover,
        cause,
        &format!("{tier}:{reason}"),
    )?;
    if let Some((policy_key, ordinal)) = found.fallback {
        if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
            meta.route_ordinal = ordinal;
        }
        let active = tx
            .internal()
            .policy_active_ordinal
            .entry(policy_key)
            .or_insert(0);
        *active = (*active).max(ordinal);
    }
    Ok(next)
}

/// Moves the agent off `leaving` with everything it still has to deliver: the new pin, its pending Sends restamped to
/// it, and no hold, all in this transaction. `false`, and nothing written, when nobody admits it.
pub(super) fn fail_over(
    tx: &mut Tx,
    agent_id: &str,
    leaving: &str,
    cause: ErrorClass,
    reason: &str,
) -> Result<bool, Rejection> {
    if !move_with_sends(tx, agent_id, leaving, cause, reason)? {
        return Ok(false);
    }
    credential::leave_hold(tx, agent_id)?;
    tx.wake_outbox();
    Ok(true)
}

/// Whether the account takes no new work but keeps the agents pinned to it. A forced drain leaves no pin behind.
pub(super) fn drains(tx: &Tx, account: &str) -> bool {
    let account = tx.get::<v1::Account>(account);
    account.and_then(account_status) == Some(Status::AccountStatusDraining)
}

/// [`fail_over`] for an agent without a hold: only its pin and its pending Sends change.
pub(super) fn move_with_sends(
    tx: &mut Tx,
    agent_id: &str,
    leaving: &str,
    cause: ErrorClass,
    reason: &str,
) -> Result<bool, Rejection> {
    let pin = tx.get::<v1::Pin>(agent_id);
    if pin.is_some_and(|pin| pin.account_key == leaving) && drains(tx, leaving) {
        tracing::info!(code = "draining_account_kept", %agent_id, account_id = %leaving, "no failover: the account keeps its agents while it drains");
        return Ok(false);
    }
    let unbound = match unbound_from_pin(tx, agent_id)? {
        Ok(unbound) => unbound,
        Err(bound) => {
            tracing::info!(%agent_id, account_id = %leaving, ?bound, "no failover: the agent's work belongs to its current pin");
            return Ok(false);
        }
    };
    let Some(from) = departure(tx, agent_id, leaving) else {
        tracing::info!(%agent_id, account_id = %leaving, "no failover: the agent never had a route");
        return Ok(false);
    };
    let Some(found) = find_failover(tx, agent_id, &from, leaving, Some(cause), &unbound)? else {
        return Ok(false);
    };
    let fence = turn_fence(tx, agent_id);
    // Installing the pin retries whoever waits for the account it leaves; this agent must not be one of them.
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.hold
            .take_if(|hold| matches!(hold.reason, HoldReason::Credential { .. }));
    }
    install_failover(tx, agent_id, found, Some(cause), reason)?;
    continue_pending_sends(tx, agent_id, fence)?;
    Ok(true)
}

/// The one wake of an agent whose accepted turn was cut off and which may go on now; `why` says what changed.
pub(super) fn wake_interrupted(
    tx: &mut Tx,
    agent_id: &str,
    key: &str,
    why: &str,
) -> Result<(), Rejection> {
    let text = format!(
        "[system] {why} The interrupted turn's output may be incomplete. \
         Continue the task from the last step the transcript shows as completed; do not repeat actions that already succeeded."
    );
    waves::enqueue_system_wake(tx, agent_id, key, text, None)
}

/// Names an account in a notice to the agent.
pub(super) fn account_name(tx: &Tx, account: &str) -> String {
    account_label(tx, account).chars().take(128).collect()
}

/// The account the agent is pinned to now, as a notice names it.
pub(super) fn current_account_name(tx: &Tx, agent_id: &str) -> String {
    let pin = tx.get::<v1::Pin>(agent_id);
    pin.map_or_else(String::new, |pin| account_name(tx, &pin.account_key))
}
