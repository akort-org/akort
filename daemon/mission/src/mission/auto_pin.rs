//! Picks a route for an agent that has none, and decides whether an owner Send may start without one.

use std::collections::BTreeSet;

use akort_accounts::default_model_rank;
use akort_proto::v1;
use akort_proto::v1::{AccountLifecycleStatus, AgentState, IssueCode};

use super::{mission_of_agent, repin_after_stop, repin_route};
use crate::error::{ACCOUNT_HOME_REASON, NO_ROUTE_REASON, ROUTES_BUSY_REASON, Rejection, issue};
use crate::routing::accounts::{self, AccountError, usable::may_serve};
use crate::routing::governance::SCARCE_TIER_MODELS;
use crate::scheduler::initial_route::{self, Assessed, InitialPin, execution_env};
use crate::scheduler::{self, InFlight};
use crate::state::{DaemonState, account_status, agent_state};
use crate::storage::Tx;

/// Whether a Send to an agent may be accepted, as far as its route goes.
pub(crate) enum SendRoute {
    Pinned,
    /// Pinned by this call.
    Installed,
    /// Something already under way will pin the agent; the Send waits for it.
    Pending,
    /// Nothing can run it; the text tells the Owner why.
    Missing(String),
}

pub(super) fn no_route(reason: &str) -> Rejection {
    issue(IssueCode::GateBlocked).with_reason(reason)
}

/// Pins an unpinned agent for a Send. An agent with a `spawn_route` gets only that decision, which may also park or
/// fail it; for any other, every exit but `Installed` leaves the ledger untouched.
pub(super) fn ensure_send_route(tx: &mut Tx, agent_id: &str) -> Result<SendRoute, Rejection> {
    if tx.get::<v1::Pin>(agent_id).is_some() {
        return Ok(SendRoute::Pinned);
    }
    if has_spawn_route(tx, agent_id) {
        return scheduler::spawn::route_waiting_spawn(tx, agent_id);
    }
    if awaits_repin(tx, agent_id) {
        return retry_repin(tx, agent_id);
    }
    if route_pending(tx, agent_id) {
        return Ok(SendRoute::Pending);
    }
    let (provider, model) = migrated_route(tx, agent_id);
    if pin_best_route(tx, agent_id, provider.as_deref(), model.as_deref())? {
        return Ok(SendRoute::Installed);
    }
    Ok(SendRoute::Missing(missing_reason(tx, agent_id)?.to_owned()))
}

fn migrated_route(tx: &Tx, agent_id: &str) -> (Option<String>, Option<String>) {
    crate::harness::session_store::read_migrated_thread_meta(tx.sql(), agent_id)
        .map(|meta| (meta.source_provider, meta.source_model))
        .unwrap_or_default()
}

/// Why [`ensure_send_route`] would find no route for an unpinned agent now; `None` when it would.
#[doc(hidden)]
pub fn missing_route(tx: &Tx, agent_id: &str) -> Result<Option<String>, Rejection> {
    if has_spawn_route(tx, agent_id) {
        return scheduler::spawn::missing_spawn_route(tx, agent_id);
    }
    if awaits_repin(tx, agent_id) || route_pending(tx, agent_id) {
        return Ok(None);
    }
    let (provider, model) = migrated_route(tx, agent_id);
    match best_route(tx, agent_id, provider.as_deref(), model.as_deref())? {
        Some(_) => Ok(None),
        None => missing_reason(tx, agent_id).map(|why| Some(why.to_owned())),
    }
}

/// The spawn's own route decision is still open; nothing else may pin the agent.
pub(super) fn has_spawn_route(tx: &Tx, agent_id: &str) -> bool {
    let agents = &tx.internal_ref().agents;
    agents
        .get(agent_id)
        .is_some_and(|meta| meta.spawn_route.is_some())
}

fn awaits_repin(tx: &Tx, agent_id: &str) -> bool {
    let agents = &tx.internal_ref().agents;
    agents.get(agent_id).is_some_and(|meta| meta.awaiting_repin)
}

/// A resumed agent goes back to its own route; its Sends wait while that route is refused, never move to another one.
fn retry_repin(tx: &mut Tx, agent_id: &str) -> Result<SendRoute, Rejection> {
    let refusals = [
        IssueCode::GateBlocked,
        IssueCode::InvalidArgument,
        IssueCode::NotFound,
    ];
    match repin_after_stop(tx, agent_id) {
        Ok(()) if tx.get::<v1::Pin>(agent_id).is_some() => Ok(SendRoute::Installed),
        Ok(()) => Ok(SendRoute::Pending),
        Err(rejection)
            if rejection
                .code()
                .is_some_and(|code| refusals.contains(&code)) =>
        {
            tracing::warn!(%agent_id, ?rejection, "the resumed agent's route is still refused; its Sends wait");
            Ok(SendRoute::Pending)
        }
        Err(rejection) => Err(rejection),
    }
}

/// Something live will pin the agent: its running turn, the resume after a Stop, or an open owner decision on a model.
fn route_pending(tx: &Tx, agent_id: &str) -> bool {
    let Some(agent) = tx.get::<v1::Agent>(agent_id) else {
        return false;
    };
    let Some(meta) = tx.internal_ref().agents.get(agent_id) else {
        return false;
    };
    let stopped = agent_state(agent) == Some(AgentState::Stopped) || meta.explicit_stop;
    let model_decision_open = || {
        tx.rows::<v1::OwnerRequest>().values().any(|request| {
            request.source_id == agent_id
                && request.blocking
                && request.resolution.is_none()
                && matches!(
                    request.body,
                    Some(v1::owner_request::Body::ModelApproval(_))
                )
        })
    };
    meta.active_attempt.is_some() && !meta.turn_settled
        || stopped && repin_route(tx, agent_id).is_some()
        || model_decision_open()
}

/// A usable account that is only busy needs time, one whose home no longer verifies needs reconnecting; neither is "no account".
pub(super) fn missing_reason(tx: &Tx, agent_id: &str) -> Result<&'static str, Rejection> {
    let state = tx.state();
    let in_flight = InFlight::read(tx, agent_id)?;
    let exec_env = execution_env(tx, agent_id);
    let now_ms = tx.now.timestamp_millis();
    let routes: Vec<v1::RouteTarget> = connected_harnesses(state)
        .iter()
        .flat_map(|harness| candidate_routes(tx, agent_id, &exec_env, harness, None))
        .collect();
    let mut home_refused = false;
    for (key, meta) in &state.internal.accounts {
        let Some(account) = state.get::<v1::Account>(key) else {
            continue;
        };
        let (usable, busy) = match account_status(account) {
            Some(AccountLifecycleStatus::AccountStatusActive) => (
                scheduler::account_health_admits(account),
                !scheduler::account_admits(state, &in_flight, key, now_ms),
            ),
            Some(AccountLifecycleStatus::AccountStatusCooldown) => (true, true),
            _ => (false, false),
        };
        let serves = || {
            routes
                .iter()
                .any(|route| route.pool_key == meta.pool_key && may_serve(state, key, route))
        };
        if !usable || !serves() {
            continue;
        }
        let source = accounts::get(tx.sql, key).map_err(scheduler::pool_error)?;
        // Neither time nor reconnecting makes a CLI able to use such an account.
        if source
            .as_ref()
            .and_then(accounts::unsupported_binding)
            .is_some()
        {
            continue;
        }
        if home_failed(tx, source.as_ref()) {
            home_refused = true;
        } else if busy {
            return Ok(ROUTES_BUSY_REASON);
        }
    }
    Ok(if home_refused {
        ACCOUNT_HOME_REASON
    } else {
        NO_ROUTE_REASON
    })
}

/// Whether dispatch refuses the account's enabled source over its home folder.
fn home_failed(tx: &Tx, source: Option<&accounts::AccountSource>) -> bool {
    let (Some(state_dir), Some(source)) = (
        scheduler::tx_state_dir(tx),
        source.filter(|row| row.enabled),
    ) else {
        return false;
    };
    matches!(
        accounts::verify_fresh_launch(tx.sql, state_dir, source),
        Err(AccountError::HomeContainment { .. } | AccountError::LiveHome { .. })
    )
}

/// A scarce model is never picked for the Owner, however its key is prefixed and whatever was approved before.
fn is_scarce(model_key: &str) -> bool {
    let tail = model_key.rsplit('/').next().unwrap_or(model_key);
    SCARCE_TIER_MODELS
        .iter()
        .any(|scarce| scarce.eq_ignore_ascii_case(tail))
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
/// models, then by tier and version. Models that need the Owner are left out, the wanted one too.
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
            let held = is_scarce(&model.model_key);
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
        (
            match_rank(&model.model_key),
            !is_local(model),
            default_model_rank(preferred, &model.model_key),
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

/// Pins an unpinned agent on its migrated provider and model, else its role policy's primary, else the first
/// connected harness that admits it, local before remote. `false` when it was pinned already or nothing admits it.
pub(crate) fn pin_best_route(
    tx: &mut Tx<'_>,
    agent_id: &str,
    preferred_provider: Option<&str>,
    preferred_model: Option<&str>,
) -> Result<bool, Rejection> {
    if tx.get::<v1::Pin>(agent_id).is_some() {
        return Ok(false);
    }
    match best_route(tx, agent_id, preferred_provider, preferred_model)? {
        Some(initial) => initial_route::install(tx, agent_id, initial).map(|_| true),
        None => Ok(false),
    }
}

fn best_route(
    tx: &Tx<'_>,
    agent_id: &str,
    preferred_provider: Option<&str>,
    preferred_model: Option<&str>,
) -> Result<Option<InitialPin>, Rejection> {
    let exec_env = execution_env(tx, agent_id);
    let in_flight = InFlight::read(tx, agent_id)?;
    let first_ready = |routes: Vec<v1::RouteTarget>| -> Result<Option<InitialPin>, Rejection> {
        for route in routes {
            match initial_route::assess(tx, &in_flight, agent_id, &route)? {
                Assessed::Ready(initial) => return Ok(Some(initial)),
                Assessed::NoAccount => {}
                Assessed::Refused(why) => tracing::warn!(
                    %agent_id, harness_key = %route.harness_key, model_key = %route.model_key, why,
                    "auto-pin skips a route dispatch would refuse"
                ),
            }
        }
        Ok(None)
    };

    if let Some(harness_key) = preferred_provider.and_then(canonical_migrated_harness) {
        let mut routes = candidate_routes(tx, agent_id, &exec_env, &harness_key, preferred_model);
        routes.extend(undiscovered_route(
            tx,
            &exec_env,
            &harness_key,
            preferred_model,
        ));
        if let Some(initial) = first_ready(routes)? {
            return Ok(Some(initial));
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
        if is_scarce(&primary.model_key) {
            tracing::warn!(%agent_id, model_key = %primary.model_key,
                "the role policy's model needs owner approval; auto-pin skips it");
        } else if let Some(initial) = first_ready(vec![primary])? {
            return Ok(Some(initial));
        }
    }

    let routes: Vec<v1::RouteTarget> = connected_harnesses(tx.state())
        .iter()
        .flat_map(|harness| candidate_routes(tx, agent_id, &exec_env, harness, preferred_model))
        .collect();
    let (local, remote): (Vec<_>, Vec<_>) = routes.into_iter().partition(|route| {
        route.execution_mode == Some(v1::RouteExecutionMode::LocalExecution as i32)
    });
    first_ready(local.into_iter().chain(remote).collect())
}

/// A migrated thread's own model on its own harness, before discovery has listed any of that harness's models.
fn undiscovered_route(
    tx: &Tx,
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
    if listed || !is_connected_harness(state, harness_key) || is_scarce(model_key) {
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
