//! The route of an agent without a pin: assessed read-only first, then installed.

use akort_proto::v1::{self, RouteEventKind};

use super::policy::{REMOTE_INFERENCE_REASON, refuse_remote_inference};
use super::unbound::Unbound;
use super::{
    InFlight, admitted_account, cross_family_ok, dispatch_endpoint_fingerprint,
    governance_rejection, install_pin, policy_id, resolve_policy, resolve_route_account,
    reviewer_author, route_accounts, validate_route,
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

/// The agent and chain position a new pin is judged for.
struct Candidate<'a> {
    agent_id: &'a str,
    mission_id: String,
    role_key: String,
    route: &'a v1::RouteTarget,
    kind: DispatchKind,
    chain_entry: ChainEntry,
}

impl<'a> Candidate<'a> {
    fn new(
        tx: &Tx,
        agent_id: &'a str,
        route: &'a v1::RouteTarget,
        kind: DispatchKind,
        chain_entry: ChainEntry,
    ) -> Self {
        let agent = tx.get::<v1::Agent>(agent_id);
        Self {
            agent_id,
            mission_id: mission_of_agent(tx.state(), agent_id).unwrap_or_default(),
            role_key: agent.map(|row| row.role_key.clone()).unwrap_or_default(),
            route,
            kind,
            chain_entry,
        }
    }

    /// Why model governance would refuse a new pin on `account_key` now, without writing; `Err` is a storage failure.
    fn refusal(
        &self,
        tx: &Tx,
        in_flight: &InFlight,
        account_key: &str,
    ) -> Result<Option<String>, Rejection> {
        let fingerprint = dispatch_endpoint_fingerprint(tx.state(), self.route, account_key);
        let input = GovernanceInput {
            kind: self.kind,
            requester: ApprovalRequester {
                mission_id: &self.mission_id,
                agent_id: self.agent_id,
            },
            role: &self.role_key,
            route: self.route,
            adapter_key: &self.route.harness_key,
            dispatch_account_key: account_key,
            endpoint_fingerprint: fingerprint.as_deref(),
            chain_entry: self.chain_entry,
            standard_primary_model: None,
        };
        let live = governance::DaemonLiveState {
            state: tx.state(),
            in_flight,
            now_ms: tx.now.timestamp_millis(),
        };
        match governance::would_admit(tx.sql, &input, &live) {
            Ok(true) => Ok(None),
            Ok(false) => Ok(Some(
                "model governance needs the owner or more quota".to_owned(),
            )),
            Err(error @ GovernanceError::Db(_)) => Err(governance_rejection(error)),
            Err(error) => Ok(Some(error.to_string())),
        }
    }
}

/// The first of the ranked `accounts` that both the handoff gate and model governance let `pin` fail over to on
/// `route`. Asks the owner nothing: an account that needs an approval is passed over like any other refused one. Every
/// automatic rollover searches here, and `_unbound` proves that its agent may leave the pin.
#[doc(hidden)]
pub fn admitted_failover_account(
    tx: &Tx,
    in_flight: &InFlight,
    pin: &v1::Pin,
    route: &v1::RouteTarget,
    accounts: impl IntoIterator<Item = String>,
    _unbound: &Unbound,
) -> Result<Option<String>, Rejection> {
    let failover = ChainEntry::FallbackOnly {
        failover_eligible: true,
    };
    let agent_id = pin.agent_id.as_str();
    let candidate = Candidate::new(tx, agent_id, route, DispatchKind::Failover, failover);
    for account_id in accounts {
        let Some(account_id) = admitted_account(tx, pin, route, [account_id.clone()]) else {
            tracing::info!(%agent_id, %account_id, "a failover passes over an account: the handoff gate refuses it");
            continue;
        };
        match candidate.refusal(tx, in_flight, &account_id)? {
            None => return Ok(Some(account_id)),
            Some(why) => {
                tracing::info!(%agent_id, %account_id, %why, "a failover passes over an account");
            }
        }
    }
    Ok(None)
}

/// Every check dispatch will make on `route` that can be made now, without writing; `Err` is a storage failure.
pub(crate) fn assess(
    tx: &Tx,
    in_flight: &InFlight,
    agent_id: &str,
    route: &v1::RouteTarget,
) -> Result<Assessed, Rejection> {
    let refused = |why: &str| Ok(Assessed::Refused(why.to_owned()));
    let exec_env = execution_env(tx, agent_id);
    if validate_route(route, &exec_env).is_err() {
        return refused("the route is not valid on this host");
    }
    if refuse_remote_inference(route).is_err() {
        return refused(REMOTE_INFERENCE_REASON);
    }
    if let Some(why) = governance::effort_refusal(tx.state(), route, &exec_env) {
        return refused(why);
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
    let standard = ChainEntry::Standard;
    let candidate = Candidate::new(tx, agent_id, route, DispatchKind::FreshLaunch, standard);
    let mut why = None;
    for account_key in route_accounts(tx, in_flight, route, None, None)? {
        let same_harness = tx
            .get::<v1::Account>(&account_key)
            .is_some_and(|account| account.harness_key == route.harness_key);
        if !same_harness {
            continue;
        }
        match candidate.refusal(tx, in_flight, &account_key)? {
            None => {
                return Ok(Assessed::Ready(InitialPin {
                    route: route.clone(),
                    account_key,
                }));
            }
            refused => why = refused,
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
    let InitialPin { route, account_key } = initial;
    let pin = install_pin(
        tx,
        agent_id,
        route.clone(),
        &account_key,
        RouteEventKind::Pinned,
        None,
        "initial_route",
    )?;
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
    validate_route(route, &execution_env(tx, agent_id))?;
    refuse_remote_inference(route)?;
    let account_key = resolve_route_account(tx, agent_id, route, None)?;
    let initial = InitialPin {
        route: route.clone(),
        account_key,
    };
    install(tx, agent_id, initial)
}
