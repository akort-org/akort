//! The one route decision of a spawn, made when the child is created and repeated while it waits for an account.

use akort_proto::v1;
use akort_proto::v1::RouteExecutionMode;

use crate::capacity::InFlight;
use crate::error::{Rejection, invalid, not_found};
use crate::routing::governance::{ApprovalTuple, ChainEntry, DispatchKind, GovernanceDecision};
use crate::scheduler::accounts::route_accounts;
use crate::scheduler::dispatch_governance::{
    emit_model_approval_request, evaluate_dispatch_governance,
};
use crate::scheduler::pending_route::{parked_dispatch_pending, store_pending_route};
use crate::scheduler::policy::{
    policy_id, policy_routes, refuse_remote_inference, resolve_policy, validate_route,
};
use crate::scheduler::provider_report::outage_threshold_secs;
use crate::scheduler::review_family::{cross_family_ok, cross_family_wait};
use crate::state::DaemonState;
use crate::storage::Tx;

/// What the choice depends on; the same for the spawn and for every retry.
pub(super) struct SpawnSource {
    pub mission_id: String,
    pub role_key: String,
    pub parent_id: String,
    /// Empty when the spawn named no pool.
    pub pool_hint: String,
    /// Whose model family a reviewer must avoid.
    pub author: Option<String>,
    pub exec_env: String,
}

impl SpawnSource {
    pub fn policy(&self, state: &DaemonState) -> Option<v1::FallbackPolicy> {
        resolve_policy(state, &self.mission_id, &self.role_key, &self.pool_hint)
    }
}

pub(super) struct ChosenRoute {
    pub ordinal: u64,
    pub route: v1::RouteTarget,
    pub account_key: String,
    failover_eligible: bool,
}

impl ChosenRoute {
    fn standard(route: v1::RouteTarget, account_key: String) -> Self {
        Self {
            ordinal: 0,
            route,
            account_key,
            failover_eligible: false,
        }
    }
}

pub(super) enum Outcome {
    Route(ChosenRoute),
    /// No account of any allowed route admits a launch now.
    NoAccount,
    /// A reviewer without a route outside its author's model family.
    FamilyWait(Rejection),
}

pub(super) struct SpawnChoice {
    policy: Option<v1::FallbackPolicy>,
    kind: DispatchKind,
    pub outcome: Outcome,
}

impl SpawnChoice {
    pub fn policy_id(&self) -> Option<String> {
        self.policy.as_ref().map(policy_id)
    }

    fn primary_model(&self) -> Option<&str> {
        let primary = self.policy.as_ref()?.primary.as_ref()?;
        Some(&primary.model_key)
    }
}

/// Tests the cross-family rule and keeps its first refusal.
struct FamilyRule<'a> {
    author: Option<&'a str>,
    blocked: Option<Rejection>,
}

impl FamilyRule<'_> {
    fn allows(&mut self, state: &DaemonState, route: &v1::RouteTarget) -> bool {
        match cross_family_ok(state, self.author, route) {
            Ok(()) => true,
            Err(rejection) => {
                self.blocked.get_or_insert(rejection);
                false
            }
        }
    }
}

/// Picks the child's route from its policy, its pool hint or its parent's route. Writes nothing.
pub(super) fn choose_spawn_route(
    tx: &Tx,
    in_flight: &InFlight,
    source: &SpawnSource,
) -> Result<SpawnChoice, Rejection> {
    let mut family = FamilyRule {
        author: source.author.as_deref(),
        blocked: None,
    };
    let policy = source.policy(tx.state());
    let (kind, chosen) = if let Some(policy) = &policy {
        let chosen = from_policy(tx, in_flight, source, policy, &mut family)?;
        (DispatchKind::FreshLaunch, chosen)
    } else if !source.pool_hint.is_empty() {
        let route = pool_route(tx, source)?;
        let chosen = on_first_account(tx, in_flight, route, &mut family)?;
        (DispatchKind::CallerPool, chosen)
    } else {
        let route = tx
            .get::<v1::Pin>(&source.parent_id)
            .and_then(|pin| pin.route.clone())
            .ok_or_else(invalid)?;
        validate_route(&route, &source.exec_env)?;
        refuse_remote_inference(&route)?;
        let chosen = on_first_account(tx, in_flight, route, &mut family)?;
        (DispatchKind::InheritedParent, chosen)
    };
    let outcome = match chosen {
        Some(chosen) => Outcome::Route(chosen),
        None => family
            .blocked
            .or_else(|| cross_family_wait(tx.state(), source.author.as_deref()))
            .map_or(Outcome::NoAccount, Outcome::FamilyWait),
    };
    Ok(SpawnChoice {
        policy,
        kind,
        outcome,
    })
}

fn pool_route(tx: &Tx, source: &SpawnSource) -> Result<v1::RouteTarget, Rejection> {
    let pool = tx
        .get::<v1::Pool>(&source.pool_hint)
        .ok_or_else(not_found)?;
    let model_key = tx
        .rows::<v1::Model>()
        .values()
        .find(|model| model.harness_key == pool.harness_key)
        .map(|model| model.model_key.clone())
        .unwrap_or_default();
    Ok(v1::RouteTarget {
        environment_id: source.exec_env.clone(),
        harness_key: pool.harness_key.clone(),
        model_key,
        pool_key: source.pool_hint.clone(),
        effort_key: None,
        execution_mode: Some(RouteExecutionMode::LocalExecution as i32),
    })
}

fn on_first_account(
    tx: &Tx,
    in_flight: &InFlight,
    route: v1::RouteTarget,
    family: &mut FamilyRule<'_>,
) -> Result<Option<ChosenRoute>, Rejection> {
    if !family.allows(tx.state(), &route) {
        return Ok(None);
    }
    let account = route_accounts(tx, in_flight, &route, None, None)?
        .into_iter()
        .next();
    Ok(account.map(|account| ChosenRoute::standard(route, account)))
}

fn from_policy(
    tx: &Tx,
    in_flight: &InFlight,
    source: &SpawnSource,
    policy: &v1::FallbackPolicy,
    family: &mut FamilyRule<'_>,
) -> Result<Option<ChosenRoute>, Rejection> {
    let policy_key = policy_id(policy);
    let active = tx
        .internal_ref()
        .policy_active_ordinal
        .get(&policy_key)
        .copied()
        .unwrap_or(0);
    let mut earlier_unavailable = false;
    let mut considered = false;
    for candidate in policy_routes(tx.state(), policy) {
        if candidate.ordinal < active {
            continue;
        }
        let (ordinal, route) = (candidate.ordinal, candidate.route);
        if let Err(refusal) = validate_route(&route, &source.exec_env) {
            tracing::warn!(
                policy_id = %policy_key, ordinal, harness_key = %route.harness_key,
                model_key = %route.model_key, ?refusal,
                "a spawn passes over a policy route that is not valid on this host"
            );
            continue;
        }
        let triggered = candidate.trigger.on_macro_quota
            || outage_threshold_secs(policy, &candidate.trigger).is_some();
        if ordinal != 0 && ordinal != active && !triggered {
            continue;
        }
        if let Err(refusal) = refuse_remote_inference(&route) {
            // Moving on from the policy's own route would swap the model without anyone asking for it.
            if !considered {
                return Err(refusal);
            }
            tracing::warn!(
                policy_id = %policy_key, ordinal, model_key = %route.model_key,
                "a spawn passes over a fallback route on a linked host"
            );
            continue;
        }
        considered = true;
        // F533: a configured trigger alone is not a failover; an earlier entry must have had no account.
        let failover_eligible =
            ordinal > 0 && (ordinal == active || (triggered && earlier_unavailable));
        if !family.allows(tx.state(), &route) {
            earlier_unavailable = true;
            continue;
        }
        let ranked = route_accounts(tx, in_flight, &route, None, None)?;
        earlier_unavailable |= ranked.is_empty();
        if let Some(account_key) = ranked.into_iter().next() {
            return Ok(Some(ChosenRoute {
                ordinal,
                route,
                account_key,
                failover_eligible,
            }));
        }
    }
    Ok(None)
}

/// Model governance on the chosen route; records a pending approval when the owner has to decide.
pub(super) fn govern(
    tx: &mut Tx,
    agent_id: &str,
    source: &SpawnSource,
    choice: &SpawnChoice,
    chosen: &ChosenRoute,
) -> Result<GovernanceDecision, Rejection> {
    let chain_entry = if chosen.ordinal == 0 {
        ChainEntry::Standard
    } else {
        ChainEntry::FallbackOnly {
            failover_eligible: chosen.failover_eligible,
        }
    };
    evaluate_dispatch_governance(
        tx,
        choice.kind,
        &source.mission_id,
        agent_id,
        &source.role_key,
        &chosen.route,
        &chosen.account_key,
        chain_entry,
        choice.primary_model(),
        false,
    )
}

/// Parks the child on the owner's model card; the caller sets `NeedsYou`.
pub(super) fn park_on_model_card(
    tx: &mut Tx,
    agent_id: &str,
    source: &SpawnSource,
    choice: &SpawnChoice,
    chosen: &ChosenRoute,
    approval_id: &str,
    tuple: &ApprovalTuple,
) -> Result<(), Rejection> {
    let pending = parked_dispatch_pending(&chosen.route, &chosen.account_key, 0);
    store_pending_route(tx, agent_id, pending)?;
    emit_model_approval_request(
        tx,
        agent_id,
        &source.mission_id,
        &source.role_key,
        approval_id,
        tuple,
        choice.primary_model().unwrap_or_default(),
    );
    Ok(())
}
