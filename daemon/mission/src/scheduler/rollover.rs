//! Moving an agent to another account or model: the search writes nothing, then the pin, its Sends and its hold change together.

use akort_daemon_routing::families;
use akort_proto::v1;
use akort_proto::v1::{AgentState, ErrorClass, IssueCode, RouteEventKind};
use rusqlite::params;

use super::accounts::route_accounts;
use super::credential;
use super::failback::policy_primary;
use super::initial_route::{admitted_failover_account, execution_env};
use super::overlay::set_overlay;
use super::pin::install_pin;
use super::policy::{policy_id, policy_routes, refuse_remote_inference, validate_route};
use super::provider_report::outage_threshold_secs;
use super::review_family::{cross_family_ok, cross_family_wait, reviewer_author};
use super::waiting::account_label;
use crate::capacity::InFlight;
use crate::error::{Rejection, issue, not_found};
use crate::harness::session_store::turn_fence;
use crate::mission::{
    AgentOutboxPayload, OUTBOX_KIND_STEER, continue_pending_sends, set_agent_state, waves,
};
use crate::routing::governance;
use crate::state::HoldReason;
use crate::storage::{Tx, blob_payload};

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
fn try_rollover(
    tx: &mut Tx,
    agent_id: &str,
    cause: Option<ErrorClass>,
    reason: &str,
) -> Result<Option<v1::Pin>, Rejection> {
    let pin = tx.get::<v1::Pin>(agent_id).cloned().ok_or_else(not_found)?;
    let from = Departure {
        routes: vec![pin.route.clone().unwrap_or_default()],
        pin,
    };
    let leaving = from.pin.account_key.clone();
    match find_failover(tx, agent_id, &from, &leaving, cause)? {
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
        admitted_failover_account(tx, &in_flight, &from.pin, route, others)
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
        let on_outage = || outage_threshold_secs(policy, &candidate.trigger).is_some();
        let triggered = match cause {
            Some(ErrorClass::MacroQuotaExhausted) => candidate.trigger.on_macro_quota,
            Some(ErrorClass::ProviderOutage) => on_outage(),
            // A rejected login has no trigger of its own: an entry meant for any failover takes it.
            Some(ErrorClass::FatalConfig) => candidate.trigger.on_macro_quota || on_outage(),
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

/// [`fail_over`] for an agent without a hold: only its pin and its pending Sends change.
pub(super) fn move_with_sends(
    tx: &mut Tx,
    agent_id: &str,
    leaving: &str,
    cause: ErrorClass,
    reason: &str,
) -> Result<bool, Rejection> {
    if restart_pending(tx, agent_id)? {
        tracing::info!(%agent_id, account_id = %leaving, "no failover: an open restart belongs to the pin it was made for");
        return Ok(false);
    }
    let Some(from) = departure(tx, agent_id, leaving) else {
        tracing::info!(%agent_id, account_id = %leaving, "no failover: the agent never had a route");
        return Ok(false);
    };
    let Some(found) = find_failover(tx, agent_id, &from, leaving, Some(cause))? else {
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

/// An open restart, or a Steer that restarts the turn: each is bound to its pin and would be lost on another one.
fn restart_pending(tx: &Tx, agent_id: &str) -> Result<bool, Rejection> {
    if crate::handoff::restart_open(tx, agent_id)? {
        return Ok(true);
    }
    let unreadable = |error: rusqlite::Error| {
        tracing::error!(%agent_id, %error, "the agent's open steers cannot be read");
        issue(IssueCode::Unsupported)
    };
    let mut open = tx
        .sql
        .prepare_cached(
            "SELECT payload FROM outbox
             WHERE kind = ?1 AND target_kind = 'agents' AND target_id = ?2 AND state != 'done'",
        )
        .map_err(unreadable)?;
    let payloads: Vec<Option<Vec<u8>>> = open
        .query_map(params![OUTBOX_KIND_STEER, agent_id], |row| {
            blob_payload(row, 0)
        })
        .and_then(Iterator::collect)
        .map_err(unreadable)?;
    Ok(payloads.into_iter().flatten().any(|payload| {
        matches!(
            serde_json::from_slice::<AgentOutboxPayload>(&payload),
            Ok(AgentOutboxPayload::Steer { method, .. })
                if method == v1::SteerMethod::SafeRestart as i32
        )
    }))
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
