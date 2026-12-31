use akort_proto::v1;
use akort_proto::v1::{FailbackPolicy, IssueCode, RouteExecutionMode};

use crate::error::{Rejection, invalid, issue, not_found};
use crate::mission::{bump, enum_field, expect_revision, revision, target};
use crate::state::{DaemonState, ref_id};
use crate::storage::{Accepted, Decision, Tx};

/// `LOCAL_EXECUTION` keeps inference on the execution host; remote inference must name another host.
pub fn validate_route(
    route: &v1::RouteTarget,
    execution_env: &str,
) -> Result<RouteExecutionMode, crate::error::Rejection> {
    let mode: RouteExecutionMode = enum_field("route.execution_mode", route.execution_mode)?;
    if route.harness_key.is_empty() || route.pool_key.is_empty() {
        return Err(invalid());
    }
    let same_host = route.environment_id.is_empty() || route.environment_id == execution_env;
    match (mode, same_host) {
        (RouteExecutionMode::LocalExecution, true) => Ok(mode),
        (RouteExecutionMode::RemoteInferenceLocalExecution, false) => Ok(mode),
        _ => Err(invalid()),
    }
}

/// Why no agent may take a route whose models run on another host.
pub(super) const REMOTE_INFERENCE_REASON: &str = "models on a linked host cannot be used yet";

/// Refuses a remote inference route before anything is written: nothing would ever take its slot reservation.
pub(crate) fn refuse_remote_inference(route: &v1::RouteTarget) -> Result<(), Rejection> {
    if route.execution_mode != Some(RouteExecutionMode::RemoteInferenceLocalExecution as i32) {
        return Ok(());
    }
    tracing::warn!(
        code = "remote_inference_refused",
        environment_id = %route.environment_id,
        harness_key = %route.harness_key,
        model_key = %route.model_key,
        "a route to a linked host is refused"
    );
    Err(issue(IssueCode::GateBlocked).with_reason(REMOTE_INFERENCE_REASON))
}

pub fn resolve_policy(
    state: &DaemonState,
    mission_id: &str,
    role_key: &str,
    pool_key: &str,
) -> Option<v1::FallbackPolicy> {
    use v1::fallback_policy::Scope;
    let find = |wanted: &dyn Fn(&Scope) -> bool| {
        state
            .tables
            .policies
            .values()
            .find(|policy| policy.scope.as_ref().is_some_and(wanted))
            .cloned()
    };
    find(&|scope| matches!(scope, Scope::MissionId(id) if id == mission_id))
        .or_else(|| find(&|scope| matches!(scope, Scope::RoleKey(key) if key == role_key)))
        .or_else(|| {
            (!pool_key.is_empty())
                .then(|| find(&|scope| matches!(scope, Scope::PoolKey(key) if key == pool_key)))
                .flatten()
        })
}

pub struct RouteCandidate {
    pub ordinal: u64,
    pub route: v1::RouteTarget,
    pub trigger: v1::FallbackTrigger,
}

/// Primary (ordinal 0) followed by the policy's chain entries in ordinal order.
pub fn policy_routes(state: &DaemonState, policy: &v1::FallbackPolicy) -> Vec<RouteCandidate> {
    let trigger = policy.trigger.unwrap_or_default();
    let mut routes = vec![RouteCandidate {
        ordinal: 0,
        route: policy.primary.clone().unwrap_or_default(),
        trigger,
    }];
    let chain_id = policy
        .chain
        .as_ref()
        .map(|chain| ref_id(&chain.r#ref))
        .unwrap_or_default();
    let prefix = format!("{chain_id}/");
    let mut entries: Vec<&v1::FallbackEntry> = state
        .tables
        .fallback_entries
        .range(prefix.clone()..)
        .take_while(|(key, _)| key.starts_with(&prefix))
        .map(|(_, entry)| entry)
        .collect();
    entries.sort_by_key(|entry| entry.ordinal);
    routes.extend(entries.into_iter().map(|entry| RouteCandidate {
        ordinal: entry.ordinal,
        route: entry.route.clone().unwrap_or_default(),
        trigger: entry.trigger_override.unwrap_or(trigger),
    }));
    routes
}

pub(super) fn policy_id(policy: &v1::FallbackPolicy) -> String {
    ref_id(&policy.r#ref)
}

pub(super) fn failback_mode(policy: &v1::FallbackPolicy) -> FailbackPolicy {
    policy
        .failback
        .and_then(|raw| FailbackPolicy::try_from(raw).ok())
        .unwrap_or(FailbackPolicy::FailbackNewAgentsImmediately)
}

fn validate_fallback_entries(
    entries: &[v1::FallbackEntry],
    env: &str,
) -> Result<(), crate::error::Rejection> {
    let mut seen_ordinals = std::collections::BTreeSet::new();
    let mut seen_routes = std::collections::BTreeSet::new();
    for entry in entries {
        let route = entry.route.as_ref().ok_or_else(invalid)?;
        validate_route(route, env)?;
        if entry.ordinal == 0 || !seen_ordinals.insert(entry.ordinal) {
            return Err(invalid());
        }
        let route_key = format!(
            "{}|{}|{}|{}",
            route.environment_id, route.harness_key, route.model_key, route.pool_key
        );
        if !seen_routes.insert(route_key) {
            return Err(invalid());
        }
        if let Some(trigger) = entry.trigger_override.as_ref() {
            akort_proto::validate_outage_failover_secs(trigger.on_provider_outage_after_secs)
                .map_err(|_| invalid())?;
        }
    }
    Ok(())
}

fn replace_fallback_entries(
    tx: &mut Tx,
    chain_id: &str,
    entries: Vec<v1::FallbackEntry>,
    previous_rev: u64,
) -> v1::FallbackChain {
    let prefix = format!("{chain_id}/");
    let stale: Vec<String> = tx
        .rows::<v1::FallbackEntry>()
        .keys()
        .filter(|key| key.starts_with(&prefix))
        .cloned()
        .collect();
    for key in stale {
        tx.remove::<v1::FallbackEntry>(&key);
    }
    let count = entries.len() as u64;
    for mut entry in entries {
        entry.r#ref = Some(tx.make_ref(
            "fallback_entries",
            &format!("{chain_id}/{:06}", entry.ordinal),
            1,
        ));
        tx.put(entry);
    }
    v1::FallbackChain {
        r#ref: Some(tx.make_ref("fallback_chains", chain_id, previous_rev + 1)),
        entry_count: count,
    }
}

#[doc(hidden)]
pub fn set_fallback_policy(tx: &mut Tx, request: &v1::SetFallbackPolicyRequest) -> Decision {
    let mut policy = request.policy.clone().ok_or_else(invalid)?;
    if policy.scope.is_none() {
        return Err(invalid());
    }
    let primary = policy.primary.clone().ok_or_else(invalid)?;
    validate_route(&primary, tx.env)?;
    let _: FailbackPolicy = enum_field(
        "failback",
        Some(
            policy
                .failback
                .unwrap_or(FailbackPolicy::FailbackNewAgentsImmediately as i32),
        ),
    )?;
    if let Some(trigger) = policy.trigger.as_ref() {
        akort_proto::validate_outage_failover_secs(trigger.on_provider_outage_after_secs)
            .map_err(|_| invalid())?;
    }
    let staged_entries = match &request.entries_ref {
        Some(entries_ref) => {
            let consumer = target(&request.meta)?.clone();
            let entries = crate::staging::read_rows::<v1::FallbackEntry>(
                tx,
                entries_ref,
                v1::StagePurpose::FallbackChain,
                &consumer,
            )?;
            validate_fallback_entries(&entries, tx.env)?;
            Some(entries)
        }
        None => None,
    };
    let id = ref_id(&policy.r#ref);
    let id = if id.is_empty() {
        tx.next_id("policy")
    } else {
        id
    };
    let current = tx
        .get::<v1::FallbackPolicy>(&id)
        .map(|existing| revision(&existing.r#ref))
        .unwrap_or(0);
    expect_revision(&request.meta, current)?;
    let existing_chain = tx
        .get::<v1::FallbackPolicy>(&id)
        .and_then(|existing| existing.chain.clone());
    let chain = match staged_entries {
        Some(entries) => {
            let chain_id = existing_chain
                .as_ref()
                .map(|chain| ref_id(&chain.r#ref))
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| format!("chain-{id}"));
            let prev_rev = existing_chain
                .as_ref()
                .map(|c| revision(&c.r#ref))
                .unwrap_or(0);
            replace_fallback_entries(tx, &chain_id, entries, prev_rev)
        }
        None => existing_chain.unwrap_or_else(|| v1::FallbackChain {
            r#ref: Some(tx.make_ref("fallback_chains", &format!("chain-{id}"), 1)),
            entry_count: 0,
        }),
    };
    policy.r#ref = Some(tx.make_ref("policies", &id, current + 1));
    policy.chain = Some(chain);
    policy.failback = Some(
        policy
            .failback
            .unwrap_or(FailbackPolicy::FailbackNewAgentsImmediately as i32),
    );
    let result = policy.r#ref.clone();
    tx.put(policy);
    Ok(Accepted::completed(current + 1, result))
}

#[doc(hidden)]
pub fn set_fallback_chain(
    tx: &mut Tx,
    policy_id: &str,
    entries: Vec<v1::FallbackEntry>,
) -> Result<v1::FallbackChain, crate::error::Rejection> {
    let mut policy = tx
        .get::<v1::FallbackPolicy>(policy_id)
        .cloned()
        .ok_or_else(not_found)?;
    validate_fallback_entries(&entries, tx.env)?;
    let chain_id = policy
        .chain
        .as_ref()
        .map(|chain| ref_id(&chain.r#ref))
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| format!("chain-{policy_id}"));
    let previous = policy
        .chain
        .as_ref()
        .map(|c| revision(&c.r#ref))
        .unwrap_or(0);
    let chain = replace_fallback_entries(tx, &chain_id, entries, previous);
    policy.chain = Some(chain.clone());
    bump(&mut policy.r#ref);
    tx.put(policy);
    Ok(chain)
}

#[cfg(test)]
mod tests;
