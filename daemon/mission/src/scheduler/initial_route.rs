//! The route of an agent without a pin: assessed read-only first, then installed.

use akort_proto::v1::{self, RouteEventKind, RouteExecutionMode};

use super::{
    InFlight, cross_family_ok, dispatch_endpoint_fingerprint, governance_rejection, install_pin,
    policy_id, resolve_policy, resolve_route_account, reviewer_author, route_accounts,
    validate_route,
};
use crate::error::{Rejection, invalid};
use crate::mission::mission_of_agent;
use crate::routing::governance::{
    self, ApprovalRequester, ChainEntry, DispatchKind, GovernanceError, GovernanceInput,
};
use crate::storage::Tx;

/// A route whose account admits it, ready to install.
pub(crate) struct InitialPin {
    route: v1::RouteTarget,
    account_key: String,
    mode: RouteExecutionMode,
}

pub(crate) enum Assessed {
    Ready(InitialPin),
    /// No account of its pool admits a launch now.
    NoAccount,
    /// Dispatch would refuse it, for this reason.
    Refused(String),
}

pub(crate) fn execution_env(tx: &Tx, agent_id: &str) -> String {
    tx.get::<v1::Agent>(agent_id)
        .map(|agent| agent.execution_environment_id.clone())
        .filter(|env| !env.is_empty())
        .unwrap_or_else(|| tx.env.to_owned())
}

/// Every check dispatch will make on `route` that can be made now, without writing; `Err` is a storage failure.
pub(crate) fn assess(
    tx: &Tx,
    in_flight: &InFlight,
    agent_id: &str,
    route: &v1::RouteTarget,
) -> Result<Assessed, Rejection> {
    let refused = |why: &str| Ok(Assessed::Refused(why.to_owned()));
    let Ok(mode) = validate_route(route, &execution_env(tx, agent_id)) else {
        return refused("the route is not valid on this host");
    };
    if !governance::effort_enforceable(route) {
        return refused("its reasoning effort cannot be enforced");
    }
    let foreign_pool = tx
        .get::<v1::Pool>(&route.pool_key)
        .is_some_and(|pool| pool.harness_key != route.harness_key);
    if foreign_pool {
        return refused("its pool belongs to another harness");
    }
    let author = reviewer_author(tx.state(), agent_id);
    if cross_family_ok(tx.state(), author.as_deref(), route).is_err() {
        return refused("a reviewer may not share its author's model family");
    }
    let role_key = tx
        .get::<v1::Agent>(agent_id)
        .map(|agent| agent.role_key.clone())
        .unwrap_or_default();
    let mission_id = mission_of_agent(tx.state(), agent_id).unwrap_or_default();
    let live = governance::DaemonLiveState {
        state: tx.state(),
        in_flight,
        now_ms: tx.now.timestamp_millis(),
    };
    let mut why = None;
    for account_key in route_accounts(tx, in_flight, route, None, None)? {
        let same_harness = tx
            .get::<v1::Account>(&account_key)
            .is_some_and(|account| account.harness_key == route.harness_key);
        if !same_harness {
            continue;
        }
        let fingerprint = dispatch_endpoint_fingerprint(tx.state(), route, &account_key);
        let input = GovernanceInput {
            kind: DispatchKind::FreshLaunch,
            requester: ApprovalRequester {
                mission_id: &mission_id,
                agent_id,
            },
            role: &role_key,
            route,
            adapter_key: &route.harness_key,
            dispatch_account_key: &account_key,
            endpoint_fingerprint: fingerprint.as_deref(),
            chain_entry: ChainEntry::Standard,
            standard_primary_model: None,
        };
        match governance::would_admit(tx.sql, &input, &live) {
            Ok(true) => {
                return Ok(Assessed::Ready(InitialPin {
                    route: route.clone(),
                    account_key,
                    mode,
                }));
            }
            Ok(false) => why = Some("model governance needs the owner or more quota".to_owned()),
            Err(error @ GovernanceError::Db(_)) => return Err(governance_rejection(error)),
            Err(error) => why = Some(error.to_string()),
        }
    }
    Ok(why.map_or(Assessed::NoAccount, Assessed::Refused))
}

/// Installs an assessed route; every error here is unexpected and must abort the caller's change.
pub(crate) fn install(
    tx: &mut Tx,
    agent_id: &str,
    initial: InitialPin,
) -> Result<v1::Pin, Rejection> {
    let InitialPin {
        route,
        account_key,
        mode,
    } = initial;
    let pin = install_pin(
        tx,
        agent_id,
        route.clone(),
        &account_key,
        RouteEventKind::Pinned,
        None,
        "initial_route",
    )?;
    if mode == RouteExecutionMode::RemoteInferenceLocalExecution {
        crate::remote::enqueue_slot_reservation(tx, agent_id, &pin);
    }
    let mission_id = mission_of_agent(tx.state(), agent_id).unwrap_or_default();
    let role_key = tx
        .get::<v1::Agent>(agent_id)
        .map(|agent| agent.role_key.clone())
        .unwrap_or_default();
    if let Some(policy) = resolve_policy(tx.state(), &mission_id, &role_key, &route.pool_key)
        && let Some(meta) = tx.internal().agents.get_mut(agent_id)
    {
        meta.policy_id = Some(policy_id(&policy));
    }
    Ok(pin)
}

/// Pins a route somebody named; dispatch decides governance, so an owner's own choice is not second-guessed here.
pub(crate) fn pin_initial_route(
    tx: &mut Tx,
    agent_id: &str,
    route: &v1::RouteTarget,
) -> Result<v1::Pin, Rejection> {
    if route.model_key.is_empty() {
        return Err(invalid());
    }
    let mode = validate_route(route, &execution_env(tx, agent_id))?;
    let account_key = resolve_route_account(tx, agent_id, route, None)?;
    let initial = InitialPin {
        route: route.clone(),
        account_key,
        mode,
    };
    install(tx, agent_id, initial)
}
