//! Picks a route for an agent that has none, and decides whether an owner Send may start without one.

use std::collections::BTreeSet;

use akort_proto::v1;
use akort_proto::v1::{AccountLifecycleStatus, AgentState, IssueCode};

use super::{mission_of_agent, refresh_mission, repin_route, set_agent_state};
use crate::error::{NO_ROUTE_REASON, ROUTES_BUSY_REASON, Rejection, issue};
use crate::routing::governance::{SCARCE_TIER_MODELS, load_policy};
use crate::scheduler;
use crate::state::{DaemonState, account_status, agent_state};
use crate::storage::Tx;

/// Whether a Send to an agent may be accepted, as far as its route goes.
pub(super) enum SendRoute {
    Pinned,
    /// Pinned by this call.
    Installed,
    /// Something already under way will pin the agent; the Send waits for it.
    Pending,
    /// Nothing can run it; the text tells the Owner why.
    Missing(&'static str),
}

pub(super) fn no_route(reason: &str) -> Rejection {
    issue(IssueCode::GateBlocked).with_reason(reason)
}

/// Pins an unpinned agent for a Send. Every exit but `Installed` leaves the ledger untouched.
pub(super) fn ensure_send_route(tx: &mut Tx, agent_id: &str) -> SendRoute {
    if tx.get::<v1::Pin>(agent_id).is_some() {
        return SendRoute::Pinned;
    }
    if route_pending(tx, agent_id) {
        return SendRoute::Pending;
    }
    let migrated = crate::harness::session_store::read_migrated_thread_meta(tx.sql(), agent_id);
    let (provider, model) = migrated
        .map(|meta| (meta.source_provider, meta.source_model))
        .unwrap_or_default();
    if !try_pin_migrated_route(tx, agent_id, provider.as_deref(), model.as_deref()) {
        return SendRoute::Missing(missing_reason(tx, agent_id));
    }
    SendRoute::Installed
}

/// The agent's route is not lost but on its way: a live turn, a re-pin after Stop, an open owner decision, or a spawn
/// the scheduler parked with its task.
fn route_pending(tx: &Tx, agent_id: &str) -> bool {
    let Some(agent) = tx.get::<v1::Agent>(agent_id) else {
        return false;
    };
    let state = agent_state(agent);
    if let Some(meta) = tx.internal_ref().agents.get(agent_id) {
        let live_turn = meta.active_attempt.is_some() && !meta.turn_settled;
        let stopped = state == Some(AgentState::Stopped) || meta.explicit_stop;
        if live_turn
            || meta.awaiting_repin
            || meta.pending_route.is_some()
            || stopped && repin_route(tx, agent_id).is_some()
        {
            return true;
        }
    }
    let model_decision_open = tx.rows::<v1::OwnerRequest>().values().any(|request| {
        request.source_id == agent_id
            && request.blocking
            && request.resolution.is_none()
            && matches!(
                request.body,
                Some(v1::owner_request::Body::ModelApproval(_))
            )
    });
    let parked_spawn = state == Some(AgentState::Queued)
        && tx.rows::<v1::QueueItem>().iter().any(|(id, item)| {
            item.thread_id == agent.thread_id
                && item.claim_id.is_none()
                && !item.held
                && !tx.internal_ref().queued_send_meta.contains_key(id)
        });
    model_decision_open || parked_spawn
}

/// A parked agent that just got its pin has nothing left to wait for; without this its Sends would only queue.
pub(super) fn unpark(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    let parked = tx
        .get::<v1::Agent>(agent_id)
        .is_some_and(|agent| agent_state(agent) == Some(AgentState::Queued))
        && tx
            .internal_ref()
            .agents
            .get(agent_id)
            .is_some_and(|meta| meta.turn_settled);
    if parked {
        set_agent_state(tx, agent_id, AgentState::Waiting)?;
        if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
            refresh_mission(tx, &mission_id);
        }
    }
    Ok(())
}

/// A usable account that is only out of launches, in backoff or cooling down needs time, not a new connection.
pub(super) fn missing_reason(tx: &Tx, agent_id: &str) -> &'static str {
    let state = tx.state();
    let exec_env = execution_env(tx, agent_id);
    let now_ms = tx.now.timestamp_millis();
    let pools: BTreeSet<String> = connected_harnesses(state)
        .iter()
        .flat_map(|harness| candidate_routes(tx, agent_id, &exec_env, harness, None))
        .map(|route| route.pool_key)
        .collect();
    let busy = state.internal.accounts.iter().any(|(key, meta)| {
        let Some(account) = state.get::<v1::Account>(key) else {
            return false;
        };
        let usable = match account_status(account) {
            Some(AccountLifecycleStatus::AccountStatusActive) => {
                scheduler::account_health_admits(account)
                    && !scheduler::account_admits(state, key, now_ms)
            }
            Some(AccountLifecycleStatus::AccountStatusCooldown) => true,
            _ => false,
        };
        usable && pools.contains(&meta.pool_key)
    });
    if busy {
        ROUTES_BUSY_REASON
    } else {
        NO_ROUTE_REASON
    }
}

/// A model that needs the Owner's word is never picked for them, however its key is prefixed.
fn needs_owner(tx: &Tx, role_key: &str, model_key: &str) -> bool {
    let tail = model_key.rsplit('/').next().unwrap_or(model_key);
    if SCARCE_TIER_MODELS
        .iter()
        .any(|scarce| scarce.eq_ignore_ascii_case(tail))
    {
        return true;
    }
    match load_policy(tx.sql, role_key, model_key) {
        Ok(policy) => policy.require_owner_approval,
        Err(error) => {
            tracing::warn!(%role_key, %model_key, %error, "model policy unreadable; not auto-picking it");
            true
        }
    }
}

fn execution_env(tx: &Tx, agent_id: &str) -> String {
    tx.get::<v1::Agent>(agent_id)
        .map(|agent| agent.execution_environment_id.clone())
        .filter(|env| !env.is_empty())
        .unwrap_or_else(|| tx.env.to_owned())
}

fn role_of(tx: &Tx, agent_id: &str) -> String {
    tx.get::<v1::Agent>(agent_id)
        .map(|agent| agent.role_key.clone())
        .filter(|role| !role.is_empty())
        .unwrap_or_else(|| "coordinator".to_owned())
}

/// Connected harnesses in catalogue order; ones the catalogue does not know come last, by key.
fn connected_harnesses(state: &DaemonState) -> Vec<String> {
    let entries = state.providers.entries();
    let mut keys: Vec<String> = state
        .rows::<v1::Harness>()
        .values()
        .filter(|h| h.connection == Some(v1::HarnessConnection::Connected as i32))
        .map(|h| h.harness_key.clone())
        .collect();
    keys.sort_by_key(|key| {
        let place = entries.iter().position(|e| e.meta.harness_key == key);
        (place.unwrap_or(entries.len()), key.clone())
    });
    keys
}

fn canonical_migrated_harness(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "claude" | "claudeagent" | "claude-agent" | "claude_agent" | "claude-code"
        | "claude_code" | "claudecliproxy" | "claude-cliproxy" | "claude_cliproxy"
        | "anthropic" => "claude",
        "codex" | "codex_2" | "codex-2" | "codex2" | "openai" => "codex",
        "antigravity" | "antigravity-acp" | "antigravity_acp" => "antigravity",
        "cursor" => "cursor",
        "grok" => "grok",
        "kiro" => "kiro",
        "pi" => "pi",
        "muse-code" | "muse_code" | "musecode" => "muse-code",
        "local-v1" | "local_v1" | "localv1" | "ollama" | "vllm" => "local-v1",
        _ if lower.starts_with("opencode") => "opencode",
        _ if lower.starts_with("claude") => "claude",
        _ if lower.starts_with("codex") => "codex",
        _ => return Some(trimmed.to_owned()),
    };
    Some(mapped.to_owned())
}

fn is_connected_harness(state: &DaemonState, harness_key: &str) -> bool {
    state
        .get::<v1::Harness>(harness_key)
        .is_some_and(|h| h.connection == Some(v1::HarnessConnection::Connected as i32))
}

fn pools_of(state: &DaemonState, harness_key: &str) -> BTreeSet<String> {
    let mut pools = BTreeSet::new();
    for pool in state.rows::<v1::Pool>().values() {
        if pool.harness_key == harness_key && !pool.pool_key.is_empty() {
            pools.insert(pool.pool_key.clone());
        }
    }
    for (account_id, meta) in &state.internal.accounts {
        if !meta.pool_key.is_empty()
            && state
                .get::<v1::Account>(account_id)
                .is_some_and(|acct| acct.harness_key == harness_key)
        {
            pools.insert(meta.pool_key.clone());
        }
    }
    pools
}

/// The harness's routes, best first: the wanted model, then local before remote, then the provider's preferred
/// models. Models that need the Owner are left out, the wanted one too.
fn candidate_routes(
    tx: &Tx,
    agent_id: &str,
    exec_env: &str,
    harness_key: &str,
    wanted: Option<&str>,
) -> Vec<v1::RouteTarget> {
    let state = tx.state();
    let pools = pools_of(state, harness_key);
    if pools.is_empty() || !is_connected_harness(state, harness_key) {
        return Vec::new();
    }
    let role_key = role_of(tx, agent_id);
    let preferred = state
        .providers
        .by_harness(harness_key)
        .map_or(&[][..], |entry| entry.preferred_models);
    let wanted = wanted.map(str::trim).filter(|model| !model.is_empty());
    let wanted_tail = wanted.and_then(|model| model.rsplit_once('/').map(|(_, tail)| tail));
    let match_rank = |model_key: &str| match wanted {
        Some(wanted) if model_key == wanted => 0u8,
        Some(wanted)
            if model_key.eq_ignore_ascii_case(wanted)
                || wanted_tail.is_some_and(|tail| model_key.eq_ignore_ascii_case(tail)) =>
        {
            1
        }
        _ => 2,
    };

    let mut models: Vec<&v1::Model> = state
        .rows::<v1::Model>()
        .values()
        .filter(|model| model.harness_key == harness_key && !model.model_key.trim().is_empty())
        .filter(|model| crate::harness::catalog_sync::is_offered(model))
        .filter(|model| {
            let held = needs_owner(tx, &role_key, &model.model_key);
            if held && match_rank(&model.model_key) < 2 {
                tracing::warn!(%agent_id, model_key = %model.model_key,
                    "the thread's own model needs owner approval; auto-pin skips it");
            }
            !held
        })
        .collect();
    let is_local = |model: &v1::Model| {
        model.host_environment_id.is_empty() || model.host_environment_id == exec_env
    };
    models.sort_by_key(|model| {
        let place = preferred.iter().position(|key| *key == model.model_key);
        (
            match_rank(&model.model_key),
            !is_local(model),
            place.unwrap_or(preferred.len()),
            model.model_key.clone(),
            model.host_environment_id.clone(),
        )
    });

    let mut routes = Vec::new();
    for model in models {
        let (environment_id, mode) = if is_local(model) {
            (exec_env, v1::RouteExecutionMode::LocalExecution)
        } else {
            (
                model.host_environment_id.as_str(),
                v1::RouteExecutionMode::RemoteInferenceLocalExecution,
            )
        };
        for pool_key in &pools {
            routes.push(v1::RouteTarget {
                environment_id: environment_id.to_owned(),
                harness_key: harness_key.to_owned(),
                model_key: model.model_key.clone(),
                pool_key: pool_key.clone(),
                effort_key: None,
                execution_mode: Some(mode as i32),
            });
        }
    }
    routes
}

/// [`pin_best_route`] for work that starts now: the pin is charged to its account as a launch.
pub(crate) fn try_pin_migrated_route(
    tx: &mut Tx<'_>,
    agent_id: &str,
    preferred_provider: Option<&str>,
    preferred_model: Option<&str>,
) -> bool {
    let pinned = pin_best_route(tx, agent_id, preferred_provider, preferred_model);
    if pinned {
        scheduler::launches::debit(tx, agent_id);
    }
    pinned
}

/// Pins an unpinned agent on its migrated provider and model, else its role policy's primary, else the first
/// connected harness that admits it, local before remote. `false` when it was pinned already or nothing admits it.
pub(super) fn pin_best_route(
    tx: &mut Tx<'_>,
    agent_id: &str,
    preferred_provider: Option<&str>,
    preferred_model: Option<&str>,
) -> bool {
    if tx.get::<v1::Pin>(agent_id).is_some() {
        return false;
    }
    let exec_env = execution_env(tx, agent_id);
    let try_routes = |tx: &mut Tx<'_>, routes: Vec<v1::RouteTarget>| {
        routes
            .iter()
            .any(|route| scheduler::pin_initial_route(tx, agent_id, route).is_ok())
    };

    if let Some(harness_key) = preferred_provider.and_then(canonical_migrated_harness) {
        let mut routes = candidate_routes(tx, agent_id, &exec_env, &harness_key, preferred_model);
        routes.extend(undiscovered_route(
            tx,
            agent_id,
            &exec_env,
            &harness_key,
            preferred_model,
        ));
        if try_routes(tx, routes) {
            return true;
        }
    }

    let mission_id = mission_of_agent(tx.state(), agent_id).unwrap_or_default();
    let role_key = role_of(tx, agent_id);
    let policy = scheduler::resolve_policy(tx.state(), &mission_id, &role_key, "").or_else(|| {
        (role_key != "coordinator")
            .then(|| scheduler::resolve_policy(tx.state(), &mission_id, "coordinator", ""))
            .flatten()
    });
    if let Some(mut primary) = policy.and_then(|p| p.primary)
        && is_connected_harness(tx.state(), &primary.harness_key)
    {
        if primary.effort_key.as_deref() == Some("") {
            primary.effort_key = None;
        }
        if needs_owner(tx, &role_key, &primary.model_key) {
            tracing::warn!(%agent_id, model_key = %primary.model_key,
                "the role policy's model needs owner approval; auto-pin skips it");
        } else if try_routes(tx, vec![primary]) {
            return true;
        }
    }

    let routes: Vec<v1::RouteTarget> = connected_harnesses(tx.state())
        .iter()
        .flat_map(|harness| candidate_routes(tx, agent_id, &exec_env, harness, preferred_model))
        .collect();
    let (local, remote) = routes.into_iter().partition(|route| {
        route.execution_mode == Some(v1::RouteExecutionMode::LocalExecution as i32)
    });
    try_routes(tx, local) || try_routes(tx, remote)
}

/// A migrated thread's own model on its own harness, before discovery has listed any of that harness's models.
fn undiscovered_route(
    tx: &Tx,
    agent_id: &str,
    exec_env: &str,
    harness_key: &str,
    wanted: Option<&str>,
) -> Vec<v1::RouteTarget> {
    let state = tx.state();
    let listed = state
        .rows::<v1::Model>()
        .values()
        .any(|model| model.harness_key == harness_key);
    let Some(model_key) = wanted.map(str::trim).filter(|model| !model.is_empty()) else {
        return Vec::new();
    };
    if listed
        || !is_connected_harness(state, harness_key)
        || needs_owner(tx, &role_of(tx, agent_id), model_key)
    {
        return Vec::new();
    }
    pools_of(state, harness_key)
        .into_iter()
        .map(|pool_key| v1::RouteTarget {
            environment_id: exec_env.to_owned(),
            harness_key: harness_key.to_owned(),
            model_key: model_key.to_owned(),
            pool_key,
            effort_key: None,
            execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::canonical_migrated_harness;

    #[test]
    fn canonical_migrated_harness_maps_known_provider_aliases() {
        for (raw, expected) in [
            ("claudeAgent", "claude"),
            ("claudeCliproxy", "claude"),
            ("claude", "claude"),
            ("codex", "codex"),
            ("codex_2", "codex"),
            ("antigravity", "antigravity"),
            ("opencode", "opencode"),
            ("opencode-serve", "opencode"),
            ("custom-acp", "custom-acp"),
        ] {
            assert_eq!(
                canonical_migrated_harness(raw).as_deref(),
                Some(expected),
                "{raw}"
            );
        }
        assert_eq!(canonical_migrated_harness("   "), None);
    }
}
