use akort_daemon_authz::review_binding;
use akort_daemon_routing::families;
use akort_proto::v1;
use akort_proto::v1::IssueCode;

use super::accounts::sourced_ranked_accounts;
use super::policy::policy_routes;
use crate::capacity::InFlight;
use crate::error::issue;
use crate::state::{DaemonState, ReviewBinding};
use crate::storage::Tx;

/// Whose route a reviewer must not share a family with: the subject's owner, or the spawning parent for an ownerless spec review.
pub(super) fn review_author(
    state: &DaemonState,
    binding: &ReviewBinding,
    parent_id: &str,
) -> Option<String> {
    let (subject, spec) = review_binding::binding_subject(binding);
    state
        .get::<v1::PlanNode>(subject)
        .map(|node| node.owner.clone())
        .filter(|owner| !owner.is_empty())
        .or_else(|| spec.then(|| parent_id.to_owned()))
}

/// The review author of a live bound reviewer agent; `None` for any other agent.
pub(super) fn reviewer_author(state: &DaemonState, agent_id: &str) -> Option<String> {
    let binding = state
        .internal
        .agents
        .get(agent_id)?
        .review_binding
        .as_ref()?;
    let parent_id = state
        .get::<v1::Agent>(agent_id)
        .and_then(|agent| agent.parent_id.clone())
        .unwrap_or_default();
    review_author(state, binding, &parent_id)
}

/// Cross-family rule for a route a reviewer would run on; `author == None` always passes.
pub(super) fn cross_family_ok(
    state: &DaemonState,
    author: Option<&str>,
    route: &v1::RouteTarget,
) -> Result<(), crate::error::Rejection> {
    author.map_or(Ok(()), |author| {
        families::check_cross_family(state, author, &route.harness_key, &route.model_key)
    })
}

/// The typed wait for a reviewer that has no admitting cross-family route; `None` when its author has no pinned route to differ from.
pub(super) fn cross_family_wait(
    state: &DaemonState,
    author: Option<&str>,
) -> Option<crate::error::Rejection> {
    let author = author.filter(|author| {
        state
            .get::<v1::Pin>(author)
            .is_some_and(|pin| pin.route.is_some())
    })?;
    Some(crate::error::gate_blocked(
        v1::Ref {
            kind: families::WAITING_ON_CROSS_FAMILY_QUOTA.to_owned(),
            id: author.to_owned(),
            ..Default::default()
        },
        1,
    ))
}

pub(super) fn waits_on_cross_family_quota(state: &DaemonState, agent_id: &str) -> bool {
    state
        .get::<v1::Agent>(agent_id)
        .and_then(|agent| agent.overlay.as_ref()?.error.as_ref())
        .is_some_and(|error| error.reason_code == families::WAITING_ON_CROSS_FAMILY_QUOTA)
}

/// A route the reviewer may run on (its pin or a policy entry) that an account now admits.
/// A green report on one account says nothing about the cross-family rule, so the wait overlay outlives it until this holds.
pub(super) fn cross_family_route_recovered(
    tx: &Tx,
    in_flight: &InFlight,
    agent_id: &str,
) -> Result<bool, crate::error::Rejection> {
    let state = tx.state();
    let author = reviewer_author(state, agent_id);
    let policy = state
        .internal
        .agents
        .get(agent_id)
        .and_then(|meta| meta.policy_id.as_ref())
        .and_then(|id| state.get::<v1::FallbackPolicy>(id));
    let pinned = state
        .get::<v1::Pin>(agent_id)
        .and_then(|pin| pin.route.clone());
    let chain = policy.map(|policy| policy_routes(state, policy));
    let routes = pinned
        .into_iter()
        .chain(chain.into_iter().flatten().map(|candidate| candidate.route));
    for route in routes {
        if cross_family_ok(state, author.as_deref(), &route).is_ok()
            && !sourced_ranked_accounts(tx, in_flight, &route.pool_key)?.is_empty()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A route with no admitting account: the typed cross-family wait for a reviewer, a plain `GATE_BLOCKED` otherwise.
pub(super) fn no_account(state: &DaemonState, agent_id: &str) -> crate::error::Rejection {
    cross_family_wait(state, reviewer_author(state, agent_id).as_deref())
        .unwrap_or_else(|| issue(IssueCode::GateBlocked))
}
