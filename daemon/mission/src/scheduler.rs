//! Routing and recovery decisions: sticky account pins, AIMD admission for burst 429s, Tier 1 pool
//! rollover, Tier 2 ordered fallback chains, failback modes, account lifecycle and recovery batches.

use akort_proto::v1;
use akort_proto::v1::{
    AccountDrainPolicy, AccountHealth, AccountLifecycleStatus as Status, AgentState, CacheImpact,
    ContextPolicy, ErrorClass, FailbackPolicy, HandoffReason, IssueCode, RecoveryOutcomeStatus,
    RouteApplyTiming, RouteEventKind, RouteExecutionMode,
};
use prost::Message;
use rusqlite::{OptionalExtension, params};

use crate::authz::CanonicalRole;
#[doc(hidden)]
pub use crate::capacity::tx_state_dir;
pub use crate::capacity::{
    DEFAULT_ACCOUNT_CAPACITY, InFlight, account_admits, account_dispatch_eligible, aimd_admits,
};
pub(crate) use crate::capacity::{account_health_admits, now_ms};
use crate::clock::{digest_hex, from_ts, ts};
use crate::error::{invalid, issue, not_found, revision_conflict};
use crate::harness::ROLE_CONFIG_META_PREFIX;
use crate::mcp::catalog::SLICE_CAP_MAX_FILES;
use crate::mcp::tools::spawn::{
    admit_route_ref, advertised_pools_for_spawn, governance_rejection, reject_reason_rejection,
};
use crate::mission::blockers;
use crate::mission::{
    bump, enum_field, expect_revision, mission_of_agent, pause_phase, refresh_mission, required,
    revision, set_agent_state, target,
};
use crate::plan_engine::review_gates;
use crate::routing::governance::{
    self, ApprovalRequester, ChainEntry, DispatchKind, GovernanceDecision, GovernanceInput,
};
use crate::staging::{STAGED_BATCH_KIND, read_sealed, target_key};
use crate::state::{
    AccountMeta, AgentMeta, DaemonState, PendingRouteSwitch, ReviewBinding, account_health,
    account_status, agent_state, ref_id,
};
use crate::storage::{Accepted, Decision, Tx, read_meta};

pub const MAX_RESUME_SELECTION: usize = 100;

/// The single reaction each classified provider error maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reaction {
    /// Same pin and session under `ReconnectingOverlay`; probes spend zero model tokens.
    Reconnecting,
    /// Burst 429: active pin retained, new launches on the account AIMD-throttled.
    ThrottleNewLaunches,
    /// Confirmed quota exhaustion: cool the account and roll over (Tier 1, then Tier 2).
    CooldownAndRollover,
    /// Reopen from the WAL checkpoint on the original pin without replaying committed tools.
    Reattach,
    /// Invalid credentials, model or route: the only class allowed to say "not accepted".
    NotAccepted,
}

pub fn react(class: ErrorClass) -> Reaction {
    match class {
        ErrorClass::TransientNetwork | ErrorClass::ProviderOutage => Reaction::Reconnecting,
        ErrorClass::MicroRateLimit => Reaction::ThrottleNewLaunches,
        ErrorClass::MacroQuotaExhausted => Reaction::CooldownAndRollover,
        ErrorClass::SessionLost => Reaction::Reattach,
        ErrorClass::FatalConfig => Reaction::NotAccepted,
    }
}

/// What a provider error report did; duplicate reports of an already-advanced pin are `Stale`.
#[derive(Debug, Clone, PartialEq)]
pub enum ErrorOutcome {
    Stale,
    Applied {
        reaction: Reaction,
        pin: Option<Box<v1::Pin>>,
    },
}

pub fn aimd_halve(meta: &mut AccountMeta) {
    meta.aimd_window = (meta.aimd_window / 2).max(1);
}

pub fn aimd_grow(meta: &mut AccountMeta) {
    meta.aimd_window = (meta.aimd_window + 1).min(meta.aimd_capacity.max(1));
}

fn account_health_rank(account: &v1::Account) -> u8 {
    match account_health(account) {
        Some(AccountHealth::Healthy) => 0,
        Some(AccountHealth::Unknown) => 1,
        _ => 2,
    }
}

fn used_fraction(state: &DaemonState, account_key: &str) -> f64 {
    state
        .tables
        .quotas
        .values()
        .filter(|quota| quota.account_key == account_key)
        .map(|quota| quota.used_fraction)
        .fold(0.0, f64::max)
}

fn pin_count(state: &DaemonState, account_key: &str) -> usize {
    state
        .tables
        .pins
        .values()
        .filter(|pin| pin.account_key == account_key)
        .count()
}

/// Eligible accounts of a pool ranked by verified health, unreserved headroom, workload, then stable key.
pub fn ranked_accounts(
    state: &DaemonState,
    in_flight: &InFlight,
    pool_key: &str,
    now_ms: i64,
) -> Vec<String> {
    let mut eligible: Vec<(String, u8, f64, usize)> = state
        .internal
        .accounts
        .iter()
        .filter(|(key, meta)| {
            meta.pool_key == pool_key && account_admits(state, in_flight, key, now_ms)
        })
        .map(|(key, _)| {
            let health_rank = state.get::<v1::Account>(key).map_or(2, account_health_rank);
            (
                key.clone(),
                health_rank,
                used_fraction(state, key),
                pin_count(state, key),
            )
        })
        .collect();
    eligible.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal))
            .then(a.3.cmp(&b.3))
            .then(a.0.cmp(&b.0))
    });
    eligible.into_iter().map(|(key, _, _, _)| key).collect()
}

pub(crate) fn pool_error(error: crate::routing::accounts::AccountError) -> crate::error::Rejection {
    use crate::routing::accounts::AccountError;
    tracing::warn!(%error, "account pool read failed during routing");
    match error {
        // A failed read is never the route's fault, so no caller may take it for a refusal.
        AccountError::Sql(_) | AccountError::Daemon(_) | AccountError::Session(_) => {
            issue(IssueCode::Unsupported)
        }
        _ => invalid(),
    }
}

/// Every owner-added source of `provider`, routable or not: a disabled or moving one must never fall back to legacy.
fn managed_account_ids(
    sql: &rusqlite::Connection,
    provider: &str,
) -> Result<std::collections::HashSet<String>, crate::error::Rejection> {
    use crate::routing::accounts;
    Ok(accounts::list(sql, provider)
        .map_err(pool_error)?
        .into_iter()
        .filter(accounts::is_managed_source)
        .map(|source| source.account_id)
        .collect())
}

/// [`admitting_accounts`] without those known not to serve the route's model; those that listed it come first.
fn route_accounts(
    tx: &Tx,
    in_flight: &InFlight,
    route: &v1::RouteTarget,
    leaving: Option<&str>,
    agent_id: Option<&str>,
) -> Result<Vec<String>, crate::error::Rejection> {
    let mut accounts = admitting_accounts(tx, in_flight, route, leaving, agent_id)?;
    accounts.retain(|key| crate::routing::accounts::usable::may_serve(tx.state(), key, route));
    accounts
        .sort_by_key(|key| !crate::routing::accounts::usable::listed_model(tx.state(), key, route));
    Ok(accounts)
}

/// Admitting accounts of `route`'s pool in dispatch order. With owner-added sources for its provider, eligible
/// sources come first in `account_sources` pick order (F503-verified, CLIProxy cooldowns skipped), then legacy accounts.
fn admitting_accounts(
    tx: &Tx,
    in_flight: &InFlight,
    route: &v1::RouteTarget,
    leaving: Option<&str>,
    agent_id: Option<&str>,
) -> Result<Vec<String>, crate::error::Rejection> {
    use crate::routing::accounts::{self, AccountError, PoolDecision};
    let now = now_ms(tx);
    let ranked = ranked_accounts(tx.state(), in_flight, &route.pool_key, now);
    let provider = accounts::provider_for_harness(&route.harness_key);
    let managed = managed_account_ids(tx.sql, provider)?;
    if managed.is_empty() {
        return Ok(ranked);
    }
    let state_dir = tx_state_dir(tx);
    let now_secs = tx.now.timestamp();
    let verdicts = std::cell::RefCell::new(std::collections::HashMap::<String, bool>::new());
    let eligible = |source: &accounts::AccountSource| {
        if let Some(&known) = verdicts.borrow().get(&source.account_id) {
            return known;
        }
        let verdict = accounts::is_managed_source(source)
            && leaving != Some(source.account_id.as_str())
            && tx
                .internal_ref()
                .accounts
                .get(&source.account_id)
                .is_some_and(|meta| meta.pool_key == route.pool_key)
            && account_admits(tx.state(), in_flight, &source.account_id, now)
            && !state_dir
                .is_some_and(|dir| accounts::is_source_in_cliproxy_cooldown(dir, source, now_secs))
            && state_dir.is_none_or(|dir| {
                match accounts::verify_fresh_launch(tx.sql, dir, source) {
                    Ok(_) => true,
                    Err(error) => {
                        tracing::warn!(account_id = %source.account_id, %error, "account failed fresh-launch verification");
                        false
                    }
                }
            });
        verdicts
            .borrow_mut()
            .insert(source.account_id.clone(), verdict);
        verdict
    };
    let mut ordered: Vec<String> = Vec::new();
    loop {
        let decision = accounts::pick(
            tx.sql,
            provider,
            leaving,
            |source| !ordered.contains(&source.account_id) && eligible(source),
            None,
        );
        match decision {
            Ok(PoolDecision::Assign { account } | PoolDecision::Stay { account }) => {
                ordered.push(account.account_id)
            }
            Ok(ref fresh @ PoolDecision::FreshSession { ref account, .. }) => {
                let launchable = match (state_dir, agent_id) {
                    (Some(dir), Some(agent)) => match accounts::verify_failover_launch(
                        tx.sql,
                        dir,
                        agent,
                        &route.harness_key,
                        fresh,
                    ) {
                        Ok(_) => true,
                        Err(error) => {
                            tracing::warn!(account_id = %account.account_id, %error, "account failed failover-launch verification");
                            false
                        }
                    },
                    _ => true,
                };
                if launchable {
                    ordered.push(account.account_id.clone());
                } else {
                    verdicts
                        .borrow_mut()
                        .insert(account.account_id.clone(), false);
                }
            }
            Err(AccountError::Exhausted(_)) => break,
            Err(error) => return Err(pool_error(error)),
        }
    }
    ordered.extend(ranked.into_iter().filter(|key| !managed.contains(key)));
    Ok(ordered)
}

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

fn policy_id(policy: &v1::FallbackPolicy) -> String {
    ref_id(&policy.r#ref)
}

fn failback_mode(policy: &v1::FallbackPolicy) -> FailbackPolicy {
    policy
        .failback
        .and_then(|raw| FailbackPolicy::try_from(raw).ok())
        .unwrap_or(FailbackPolicy::FailbackNewAgentsImmediately)
}

#[allow(clippy::too_many_arguments)]
fn new_route_event(
    tx: &mut Tx,
    agent_id: &str,
    generation: u64,
    kind: RouteEventKind,
    from: Option<&v1::Pin>,
    to: Option<(&v1::RouteTarget, &str)>,
    cause: Option<ErrorClass>,
    reason: &str,
) {
    let id = tx.next_id("route-event");
    let event = v1::RouteEvent {
        r#ref: Some(tx.make_ref("route_events", &id, 1)),
        agent_id: agent_id.to_owned(),
        pin_generation: generation,
        kind: Some(kind as i32),
        from_route: from.and_then(|pin| pin.route.clone()),
        to_route: to.map(|(route, _)| route.clone()),
        from_account_key: from.map(|pin| pin.account_key.clone()).unwrap_or_default(),
        to_account_key: to
            .map(|(_, account)| account.to_owned())
            .unwrap_or_default(),
        cause: cause.map(|class| class as i32),
        reason_code: reason.to_owned(),
        occurred_at: Some(ts(tx.now)),
    };
    tx.put(event);
}

pub(crate) fn emit_handoff_transcript(
    tx: &mut Tx,
    agent_id: &str,
    from_pin: Option<&v1::Pin>,
    to_pin: &v1::Pin,
    reason: HandoffReason,
    context_policy: ContextPolicy,
) -> Result<(), crate::error::Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(());
    };
    let committed = crate::handoff::commit(tx, from_pin, to_pin, context_policy)?;
    let from_route = from_pin.and_then(|pin| pin.route.as_ref());
    let to_route = to_pin.route.as_ref();
    let same_harness_and_model = match (from_route, to_route) {
        (Some(a), Some(b)) => a.harness_key == b.harness_key && a.model_key == b.model_key,
        _ => false,
    };
    let same_account = from_pin.is_some_and(|pin| pin.account_key == to_pin.account_key);
    let cache_impact = match context_policy {
        ContextPolicy::Fresh => CacheImpact::Cold,
        _ if !same_harness_and_model => CacheImpact::Cold,
        ContextPolicy::Keep if same_account => CacheImpact::Warm,
        _ => CacheImpact::Partial,
    };
    let max_ordinal = tx
        .transcripts()
        .max_ordinal(&agent.thread_id)
        .map_err(crate::transcript::unreadable)?;
    let turn_id = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .map(|meta| meta.turn_id.clone())
        .unwrap_or_default();
    let id = tx.next_id("transcript");
    let item = v1::TranscriptItem {
        r#ref: Some(tx.make_ref("transcript", &id, 1)),
        thread_id: agent.thread_id,
        turn_id,
        wave_id: agent.wave_id.unwrap_or_default(),
        ordinal: max_ordinal + 1,
        occurred_at: Some(ts(tx.now)),
        body: Some(v1::transcript_item::Body::Handoff(v1::HandoffNotice {
            from_route: from_pin.and_then(|pin| pin.route.clone()),
            to_route: to_pin.route.clone(),
            reason: Some(reason as i32),
            summary_stats: None,
            cache_impact: Some(cache_impact as i32),
            from_account_key: from_pin
                .map(|pin| pin.account_key.clone())
                .unwrap_or_default(),
            to_account_key: to_pin.account_key.clone(),
            context_policy: Some(context_policy as i32),
            pin_generation: to_pin.generation,
            artifact_ref: committed.artifact_ref,
        })),
        attachments: Vec::new(),
        citations: Vec::new(),
    };
    tx.put(item);
    Ok(())
}

/// Installs the agent's single active pin at a freshly allocated generation.
/// The only allocator: a generation is never reused, even after its pin was released.
#[doc(hidden)]
pub fn install_pin(
    tx: &mut Tx,
    agent_id: &str,
    route: v1::RouteTarget,
    account_key: &str,
    kind: RouteEventKind,
    cause: Option<ErrorClass>,
    reason: &str,
) -> Result<v1::Pin, crate::error::Rejection> {
    let generation = crate::mcp::auth::next_pin_generation(tx, agent_id, 1)?;
    let previous = tx.get::<v1::Pin>(agent_id).cloned();
    let pin = v1::Pin {
        r#ref: Some(tx.make_ref("pins", agent_id, generation)),
        agent_id: agent_id.to_owned(),
        route: Some(route.clone()),
        account_key: account_key.to_owned(),
        generation,
        checkpoint_ref: previous.as_ref().and_then(|p| p.checkpoint_ref.clone()),
        inference_slot_lease_id: None,
    };
    tx.put(pin.clone());
    if previous.is_none() {
        if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
            meta.awaiting_repin = false;
        }
        crate::mission::continue_pending_sends(
            tx,
            agent_id,
            crate::harness::session_store::TurnFence {
                pin_gen: 0,
                ..crate::harness::session_store::turn_fence(tx, agent_id)
            },
        )?;
    }
    new_route_event(
        tx,
        agent_id,
        generation,
        kind,
        previous.as_ref(),
        Some((&route, account_key)),
        cause,
        reason,
    );
    if let Some(mut agent) = tx.get::<v1::Agent>(agent_id).cloned() {
        agent.pin_ref = pin.r#ref.clone();
        if agent.overlay.as_ref().is_some_and(|overlay| {
            overlay.error.as_ref().is_some_and(|error| {
                error.reason_code == review_gates::WAITING_ON_CROSS_FAMILY_QUOTA
            })
        }) {
            agent.overlay = None;
        }
        bump(&mut agent.r#ref);
        tx.put(agent);
    }
    let auto_policy = crate::handoff::default_policy(
        previous.as_ref().map(crate::handoff::Route::of_pin),
        crate::handoff::Route::of_pin(&pin),
    );
    match kind {
        RouteEventKind::Rollover => {
            let handoff_reason = match cause {
                Some(ErrorClass::MacroQuotaExhausted) | None => HandoffReason::Quota,
                Some(_) => HandoffReason::Outage,
            };
            emit_handoff_transcript(
                tx,
                agent_id,
                previous.as_ref(),
                &pin,
                handoff_reason,
                auto_policy,
            )?;
        }
        RouteEventKind::Failback => {
            emit_handoff_transcript(
                tx,
                agent_id,
                previous.as_ref(),
                &pin,
                HandoffReason::Failback,
                auto_policy,
            )?;
        }
        _ => {}
    }
    Ok(pin)
}

/// Whose route a reviewer must not share a family with: the subject's owner, or the spawning parent for an ownerless spec review.
fn review_author(state: &DaemonState, binding: &ReviewBinding, parent_id: &str) -> Option<String> {
    let (subject, spec) = review_gates::binding_subject(binding);
    state
        .get::<v1::PlanNode>(subject)
        .map(|node| node.owner.clone())
        .filter(|owner| !owner.is_empty())
        .or_else(|| spec.then(|| parent_id.to_owned()))
}

/// The review author of a live bound reviewer agent; `None` for any other agent.
fn reviewer_author(state: &DaemonState, agent_id: &str) -> Option<String> {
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
fn cross_family_ok(
    state: &DaemonState,
    author: Option<&str>,
    route: &v1::RouteTarget,
) -> Result<(), crate::error::Rejection> {
    author.map_or(Ok(()), |author| {
        review_gates::check_cross_family(state, author, &route.harness_key, &route.model_key)
    })
}

/// The typed wait for a reviewer that has no admitting cross-family route; `None` when its author has no pinned route to differ from.
fn cross_family_wait(state: &DaemonState, author: Option<&str>) -> Option<crate::error::Rejection> {
    let author = author.filter(|author| {
        state
            .get::<v1::Pin>(author)
            .is_some_and(|pin| pin.route.is_some())
    })?;
    Some(crate::error::gate_blocked(
        v1::Ref {
            kind: review_gates::WAITING_ON_CROSS_FAMILY_QUOTA.to_owned(),
            id: author.to_owned(),
            ..Default::default()
        },
        1,
    ))
}

fn waits_on_cross_family_quota(state: &DaemonState, agent_id: &str) -> bool {
    state
        .get::<v1::Agent>(agent_id)
        .and_then(|agent| agent.overlay.as_ref()?.error.as_ref())
        .is_some_and(|error| error.reason_code == review_gates::WAITING_ON_CROSS_FAMILY_QUOTA)
}

/// A route the reviewer may run on (its pin or a policy entry) that an account now admits.
/// A green report on one account says nothing about the cross-family rule, so the wait overlay outlives it until this holds.
fn cross_family_route_recovered(
    state: &DaemonState,
    in_flight: &InFlight,
    agent_id: &str,
    now_ms: i64,
) -> bool {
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
    pinned
        .into_iter()
        .chain(chain.into_iter().flatten().map(|candidate| candidate.route))
        .any(|route| {
            cross_family_ok(state, author.as_deref(), &route).is_ok()
                && !ranked_accounts(state, in_flight, &route.pool_key, now_ms).is_empty()
        })
}

/// A route with no admitting account: the typed cross-family wait for a reviewer, a plain `GATE_BLOCKED` otherwise.
fn no_account(state: &DaemonState, agent_id: &str) -> crate::error::Rejection {
    cross_family_wait(state, reviewer_author(state, agent_id).as_deref())
        .unwrap_or_else(|| issue(IssueCode::GateBlocked))
}

fn resolve_route_account(
    tx: &Tx,
    agent_id: &str,
    target_route: &v1::RouteTarget,
    target_account_key: Option<&str>,
) -> Result<String, crate::error::Rejection> {
    cross_family_ok(
        tx.state(),
        reviewer_author(tx.state(), agent_id).as_deref(),
        target_route,
    )?;
    let in_flight = InFlight::read(tx, agent_id)?;
    if tx
        .get::<v1::Pool>(&target_route.pool_key)
        .is_some_and(|pool| pool.harness_key != target_route.harness_key)
    {
        return Err(invalid());
    }
    match target_account_key.filter(|key| !key.is_empty()) {
        Some(key) => {
            let account = tx.get::<v1::Account>(key).ok_or_else(not_found)?;
            let in_pool = tx
                .internal_ref()
                .accounts
                .get(key)
                .is_some_and(|meta| meta.pool_key == target_route.pool_key);
            if !in_pool || account.harness_key != target_route.harness_key {
                return Err(invalid());
            }
            if !route_accounts(tx, &in_flight, target_route, None, None)?
                .iter()
                .any(|admitted| admitted == key)
            {
                return Err(no_account(tx.state(), agent_id));
            }
            Ok(key.to_owned())
        }
        None => route_accounts(tx, &in_flight, target_route, None, None)?
            .into_iter()
            .find(|key| {
                tx.get::<v1::Account>(key)
                    .is_some_and(|a| a.harness_key == target_route.harness_key)
            })
            .ok_or_else(|| no_account(tx.state(), agent_id)),
    }
}

fn pending_route_target(tx: &Tx, agent_id: &str, pending: &PendingRouteSwitch) -> v1::Target {
    if !pending.target_bytes.is_empty()
        && let Ok(decoded) = v1::Target::decode(pending.target_bytes.as_slice())
    {
        return decoded;
    }
    v1::Target {
        environment_id: tx.env.to_owned(),
        entity_id: Some(agent_id.to_owned()),
        ..Default::default()
    }
}

/// The device whose receipt the switch settles; `None` for a switch no command asked for.
fn pending_route_device(
    pending: &PendingRouteSwitch,
) -> Result<Option<String>, crate::error::Rejection> {
    if pending.command_id.is_empty() || pending.actor.is_empty() {
        return Ok(None);
    }
    if pending.device_id.is_empty() {
        tracing::error!(command_id = %pending.command_id, actor = %pending.actor, "pending route names no device; its receipt cannot be settled");
        return Err(issue(IssueCode::InvalidArgument));
    }
    Ok(Some(pending.device_id.clone()))
}

fn settle_pending_route_completed(
    tx: &mut Tx,
    agent_id: &str,
    pending: PendingRouteSwitch,
    next: &v1::Pin,
) -> Result<(), crate::error::Rejection> {
    let Some(device_id) = pending_route_device(&pending)? else {
        return Ok(());
    };
    let target = pending_route_target(tx, agent_id, &pending);
    tx.settle_receipt(
        pending.actor,
        device_id,
        v1::Receipt {
            client_request_id: pending.command_id,
            target: Some(target),
            phase: Some(v1::ReceiptPhase::Completed as i32),
            revision: next.generation,
            result: next.r#ref.clone(),
            ..Default::default()
        },
    );
    Ok(())
}

fn settle_pending_route_rejected(
    tx: &mut Tx,
    agent_id: &str,
    pending: PendingRouteSwitch,
    code: IssueCode,
    current_revision: u64,
    winner: Option<v1::Ref>,
) -> Result<(), crate::error::Rejection> {
    settle_pending_route_blocked(tx, agent_id, pending, code, current_revision, winner, None)
}

fn settle_pending_route_blocked(
    tx: &mut Tx,
    agent_id: &str,
    pending: PendingRouteSwitch,
    code: IssueCode,
    current_revision: u64,
    winner: Option<v1::Ref>,
    blockers: Option<v1::Ref>,
) -> Result<(), crate::error::Rejection> {
    let Some(device_id) = pending_route_device(&pending)? else {
        return Ok(());
    };
    let target = pending_route_target(tx, agent_id, &pending);
    tx.settle_receipt(
        pending.actor,
        device_id,
        v1::Receipt {
            client_request_id: pending.command_id,
            target: Some(target),
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            revision: current_revision,
            issue: Some(v1::Issue {
                code: Some(code as i32),
                current_revision: (code == IssueCode::RevisionConflict).then_some(current_revision),
                winner,
                blocker_count: blockers.as_ref().map(|_| 1),
                blockers,
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_manual_route_switch(
    tx: &mut Tx,
    agent_id: &str,
    target_route: v1::RouteTarget,
    account_key: &str,
    context_policy: ContextPolicy,
    mode: RouteExecutionMode,
    existing_pin: Option<&v1::Pin>,
    reason: &str,
) -> Result<v1::Pin, crate::error::Rejection> {
    if let Some(lease) = existing_pin.and_then(|pin| pin.inference_slot_lease_id.clone()) {
        crate::remote::enqueue_slot_release(tx, agent_id, &lease);
    }
    let next = install_pin(
        tx,
        agent_id,
        target_route,
        account_key,
        RouteEventKind::ManualSwitch,
        None,
        reason,
    )?;
    if mode == RouteExecutionMode::RemoteInferenceLocalExecution {
        crate::remote::enqueue_slot_reservation(tx, agent_id, &next);
    }
    emit_handoff_transcript(
        tx,
        agent_id,
        existing_pin,
        &next,
        HandoffReason::Manual,
        context_policy,
    )?;
    supersede_pending_route(tx, agent_id, &next)?;
    Ok(next)
}

/// A committed manual route decision overrides a queued next-turn one and any pending failback.
fn supersede_pending_route(
    tx: &mut Tx,
    agent_id: &str,
    pin: &v1::Pin,
) -> Result<(), crate::error::Rejection> {
    let superseded = tx.internal().agents.get_mut(agent_id).and_then(|meta| {
        meta.failback_pending = false;
        meta.pending_route.take()
    });
    if let Some(pending) = superseded {
        settle_pending_route_rejected(
            tx,
            agent_id,
            pending,
            IssueCode::RevisionConflict,
            pin.generation,
            pin.r#ref.clone(),
        )?;
    }
    Ok(())
}

pub(crate) use initial_route::pin_initial_route;

#[doc(hidden)]
pub fn set_agent_route(tx: &mut Tx, request: &v1::SetAgentRouteRequest) -> Decision {
    let agent = tx
        .get::<v1::Agent>(&request.agent_id)
        .cloned()
        .ok_or_else(not_found)?;
    let target_route = request.target_route.clone().ok_or_else(invalid)?;
    let exec_env = if agent.execution_environment_id.is_empty() {
        tx.env.to_owned()
    } else {
        agent.execution_environment_id.clone()
    };
    if target_route.model_key.is_empty() {
        return Err(invalid());
    }
    let mode = validate_route(&target_route, &exec_env)?;
    let context_policy: ContextPolicy = enum_field("context_policy", request.context_policy)?;
    let apply_timing: RouteApplyTiming = enum_field("apply_timing", request.apply_timing)?;
    let existing_pin = tx.get::<v1::Pin>(&request.agent_id).cloned();
    let cur_gen = existing_pin.as_ref().map_or(0, |pin| pin.generation);
    if request.expected_generation != cur_gen {
        let mut rejection = revision_conflict(cur_gen);
        if let Some(winner) = existing_pin.as_ref().and_then(|pin| pin.r#ref.clone()) {
            rejection = rejection.with_winner(winner);
        }
        return Err(rejection);
    }
    let account_key = resolve_route_account(
        tx,
        &request.agent_id,
        &target_route,
        request.target_account_key.as_deref(),
    )?;
    let turn_settled = tx
        .internal_ref()
        .agents
        .get(&request.agent_id)
        .is_some_and(|meta| meta.turn_settled);
    // An open restart (e.g. enqueued by a deferred model switch) owns the current turn fence until its own turn settles.
    let restart_open = crate::handoff::restart_open(tx, &request.agent_id)?;
    let mid_turn =
        (agent_state(&agent) == Some(AgentState::Running) && !turn_settled) || restart_open;
    if asks_for_parked_route(tx, &request.agent_id, &target_route, &account_key)
        && blockers::retry_now(tx, &request.agent_id)?
    {
        let pin = tx.get::<v1::Pin>(&request.agent_id);
        let (generation, result) = pin.map_or((0, None), |pin| (pin.generation, pin.r#ref.clone()));
        return Ok(match parked_decision_open(tx, &request.agent_id) {
            true => Accepted::intent(generation, result),
            false => Accepted::completed(generation, result),
        });
    }
    if let Some(pin) = existing_pin
        .as_ref()
        .filter(|pin| crate::handoff::keeps_pin(pin, &target_route, &account_key))
    {
        // Asking for the pin a parked dispatch already has decides nothing: its card still stands.
        if !agent_parked(tx, &request.agent_id) {
            supersede_pending_route(tx, &request.agent_id, pin)?;
        }
        return Ok(Accepted::completed(pin.generation, pin.r#ref.clone()));
    }
    match apply_timing {
        RouteApplyTiming::NextTurn if mid_turn => {
            let pending = set_route_pending(
                tx,
                request,
                &target_route,
                request.target_account_key.clone(),
                context_policy,
                cur_gen,
            );
            store_pending_route(tx, &request.agent_id, pending)?;
            Ok(Accepted::intent(
                cur_gen,
                existing_pin.and_then(|pin| pin.r#ref),
            ))
        }
        RouteApplyTiming::Immediate if !turn_reconciled(tx, &request.agent_id)? => {
            Err(issue(IssueCode::OwnershipUncertain))
        }
        RouteApplyTiming::NextTurn | RouteApplyTiming::Immediate => {
            let mission_id = mission_of_agent(tx.state(), &request.agent_id).unwrap_or_default();
            let standard_primary = resolve_policy(
                tx.state(),
                &mission_id,
                &agent.role_key,
                &target_route.pool_key,
            )
            .and_then(|policy| policy.primary)
            .map(|route| route.model_key);
            match evaluate_dispatch_governance(
                tx,
                DispatchKind::SetAgentRoute,
                &mission_id,
                &request.agent_id,
                &agent.role_key,
                &target_route,
                &account_key,
                ChainEntry::Standard,
                standard_primary.as_deref(),
                false,
            )? {
                GovernanceDecision::Admit { .. } => {}
                GovernanceDecision::Reject(reason) => {
                    return Err(reject_reason_rejection(reason));
                }
                GovernanceDecision::NeedsOwnerApproval {
                    approval_id, tuple, ..
                } => {
                    let pending = set_route_pending(
                        tx,
                        request,
                        &target_route,
                        Some(account_key.clone()),
                        context_policy,
                        cur_gen,
                    );
                    store_pending_route(tx, &request.agent_id, pending)?;
                    emit_model_approval_request(
                        tx,
                        &request.agent_id,
                        &mission_id,
                        &agent.role_key,
                        &approval_id,
                        &tuple,
                        standard_primary.as_deref().unwrap_or_default(),
                    );
                    set_agent_state(tx, &request.agent_id, AgentState::NeedsYou)?;
                    refresh_mission(tx, &mission_id);
                    return Ok(Accepted::intent(
                        cur_gen,
                        existing_pin.and_then(|pin| pin.r#ref),
                    ));
                }
            }
            use crate::handoff::Source;
            let released = existing_pin
                .is_none()
                .then(|| crate::handoff::released_pin(tx, &request.agent_id, u64::MAX))
                .flatten();
            let reinstalling_released_route = released.as_ref().is_none_or(|pin| {
                let mut prior = pin.clone();
                if prior.account_key.is_empty()
                    && let Some(account) = tx
                        .rows::<v1::RouteEvent>()
                        .values()
                        .find(|event| {
                            event.agent_id == request.agent_id
                                && event.pin_generation == pin.generation
                                && !event.from_account_key.is_empty()
                        })
                        .map(|event| event.from_account_key.clone())
                {
                    prior.account_key = account;
                }
                crate::handoff::keeps_pin(&prior, &target_route, &account_key)
            });
            // Reinstalling the released route after an unpinned resume matches pin_initial_route so a waiting Send is not blocked or closed.
            let awaiting_repin = existing_pin.is_none()
                && context_policy != ContextPolicy::Fresh
                && reinstalling_released_route
                && tx
                    .internal_ref()
                    .agents
                    .get(&request.agent_id)
                    .is_some_and(|meta| meta.awaiting_repin);
            if awaiting_repin {
                if restart_open || (apply_timing == RouteApplyTiming::Immediate && !turn_settled) {
                    return Err(issue(IssueCode::OwnershipUncertain));
                }
                let next = install_pin(
                    tx,
                    &request.agent_id,
                    target_route,
                    &account_key,
                    RouteEventKind::ManualSwitch,
                    None,
                    "manual_switch",
                )?;
                if mode == RouteExecutionMode::RemoteInferenceLocalExecution {
                    crate::remote::enqueue_slot_reservation(tx, &request.agent_id, &next);
                }
                supersede_pending_route(tx, &request.agent_id, &next)?;
                on_route_landed(tx, &request.agent_id)?;
                tx.wake_outbox();
                return Ok(Accepted::completed(next.generation, next.r#ref));
            }
            let source = existing_pin
                .as_ref()
                .map(Source::Installed)
                .or(released.as_ref().map(Source::Released));
            crate::handoff::gate(
                tx,
                &request.agent_id,
                source,
                &target_route,
                &account_key,
                context_policy,
                apply_timing == RouteApplyTiming::Immediate && !turn_settled,
            )?;
            let next = apply_manual_route_switch(
                tx,
                &request.agent_id,
                target_route,
                &account_key,
                context_policy,
                mode,
                existing_pin.as_ref(),
                "manual_switch",
            )?;
            if existing_pin.is_none() {
                on_route_landed(tx, &request.agent_id)?;
            }
            Ok(Accepted::completed(next.generation, next.r#ref))
        }
    }
}

/// F554: a pending switch carrying the `SetAgentRoute` request's own receipt identity, settled when it resolves.
fn set_route_pending(
    tx: &Tx,
    request: &v1::SetAgentRouteRequest,
    target_route: &v1::RouteTarget,
    account_key: Option<String>,
    context_policy: ContextPolicy,
    requested_generation: u64,
) -> PendingRouteSwitch {
    let meta = request.meta.as_ref();
    PendingRouteSwitch {
        route_bytes: target_route.encode_to_vec(),
        account_key,
        context_policy: context_policy as i32,
        requested_generation,
        command_id: tx
            .request_id
            .map(str::to_owned)
            .or_else(|| meta.map(|m| m.client_request_id.clone()))
            .unwrap_or_default(),
        actor: tx.actor.to_owned(),
        device_id: (!tx.device.is_empty())
            .then(|| tx.device.to_owned())
            .or_else(|| meta.map(|m| m.device_id.clone()))
            .unwrap_or_default(),
        target_bytes: meta
            .and_then(|m| m.target.as_ref())
            .map(Message::encode_to_vec)
            .unwrap_or_default(),
    }
}

/// A spawn or reviewer reuse parked on an owner card; it has no `SetAgentRoute` receipt to settle.
fn parked_dispatch_pending(
    target_route: &v1::RouteTarget,
    account_key: &str,
    requested_generation: u64,
) -> PendingRouteSwitch {
    PendingRouteSwitch {
        route_bytes: target_route.encode_to_vec(),
        account_key: Some(account_key.to_owned()),
        context_policy: ContextPolicy::Keep as i32,
        requested_generation,
        command_id: String::new(),
        actor: String::new(),
        device_id: String::new(),
        target_bytes: Vec::new(),
    }
}

/// The route of a parked spawn or reviewer reuse, not a requested switch: a switch leaves the admitted pin to run queued work.
fn awaits_dispatch_approval(pending: &PendingRouteSwitch) -> bool {
    pending.command_id.is_empty()
}

/// A parked spawn or reviewer reuse: nothing queued may run before the owner decides, though a reused reviewer is pinned.
pub(crate) fn parked_on_owner_card(meta: &AgentMeta) -> bool {
    let pending = meta.pending_route.as_ref();
    pending.is_some_and(awaits_dispatch_approval)
}

pub(crate) fn agent_parked(tx: &Tx, agent_id: &str) -> bool {
    let agents = &tx.internal_ref().agents;
    agents.get(agent_id).is_some_and(parked_on_owner_card)
}

/// Refuses to start queued work of a parked agent, naming the owner card it waits on.
pub(crate) fn refuse_while_parked(tx: &Tx, agent_id: &str) -> Result<(), crate::error::Rejection> {
    if !agent_parked(tx, agent_id) {
        return Ok(());
    }
    let card = parked_switch_card(tx, agent_id).map(|(card_id, _)| card_id);
    let model = card
        .as_deref()
        .and_then(|card_id| tx.get::<v1::OwnerRequest>(card_id))
        .and_then(|request| match request.body.as_ref() {
            Some(v1::owner_request::Body::ModelApproval(body)) => body.binding.as_ref(),
            _ => None,
        })
        .map(|binding| binding.selected_model.as_str());
    if parked_decision(tx, agent_id).is_some() {
        return Err(issue(IssueCode::GateBlocked).with_reason(
            "You decided this agent's model, but its route cannot start yet. Its queued messages start after it does.",
        ));
    }
    let reason = match (card.as_deref(), model) {
        (Some(card_id), Some(model)) => format!(
            "This agent waits for your decision on {model} (model approval {card_id}). Its queued messages start after you decide."
        ),
        _ => {
            tracing::error!(%agent_id, "a parked agent has no model approval card");
            "This agent waits for a model approval, but its request is missing.".to_owned()
        }
    };
    Err(issue(IssueCode::GateBlocked).with_reason(&reason))
}

/// Puts a parked dispatch back after a turn end that could not decide it; only the owner or an admitted route releases it.
fn keep_parked(
    tx: &mut Tx,
    agent_id: &str,
    pending: PendingRouteSwitch,
) -> Result<(), crate::error::Rejection> {
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.pending_route = Some(pending);
    }
    set_agent_state(tx, agent_id, AgentState::NeedsYou)?;
    if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
        refresh_mission(tx, &mission_id);
    }
    Ok(())
}

/// `OwnerRequest.route_ref` kind binding a model-approval card to the parked switch it was raised for (id = `command_id`).
const PARKED_SWITCH_REF_KIND: &str = "parked_switch";

/// Unbinds every model card of `agent_id` from the parked switch, except `keep`; unbound cards address the Owner.
fn unbind_parked_switch_cards(tx: &mut Tx, agent_id: &str, keep: Option<&str>) {
    let bound: Vec<v1::OwnerRequest> = tx
        .rows::<v1::OwnerRequest>()
        .values()
        .filter(|request| {
            request.source_id == agent_id
                && request
                    .route_ref
                    .as_ref()
                    .is_some_and(|r| r.kind == PARKED_SWITCH_REF_KIND)
                && keep.is_none_or(|keep| ref_id(&request.r#ref) != keep)
        })
        .cloned()
        .collect();
    for mut request in bound {
        request.route_ref = Some(tx.make_ref("environments", tx.env, 1));
        bump(&mut request.r#ref);
        tx.put(request);
    }
}

fn ledger_state(sql: &rusqlite::Connection, approval_id: &str) -> Option<String> {
    use rusqlite::OptionalExtension as _;
    sql.prepare_cached("SELECT state FROM model_approval_bindings WHERE approval_id = ?1")
        .and_then(|mut statement| {
            statement
                .query_row(rusqlite::params![approval_id], |row| row.get(0))
                .optional()
        })
        .unwrap_or_else(|error| {
            tracing::error!(%approval_id, %error, "model approval state cannot be read");
            None
        })
}

fn ledger_decision_for_card(sql: &rusqlite::Connection, approval_id: &str) -> Option<bool> {
    match ledger_state(sql, approval_id)?.as_str() {
        "approved" | "used" => Some(true),
        "denied" => Some(false),
        _ => None,
    }
}

/// The model card the agent's parked switch was raised for, with its recorded decision (`None` while still open).
fn parked_switch_card(tx: &Tx, agent_id: &str) -> Option<(String, Option<bool>)> {
    let command_id = &tx
        .internal_ref()
        .agents
        .get(agent_id)?
        .pending_route
        .as_ref()?
        .command_id;
    tx.rows::<v1::OwnerRequest>().values().find_map(|request| {
        let bound = request.source_id == agent_id
            && matches!(
                request.body,
                Some(v1::owner_request::Body::ModelApproval(_))
            )
            && request
                .route_ref
                .as_ref()
                .is_some_and(|r| r.kind == PARKED_SWITCH_REF_KIND && r.id == *command_id);
        bound.then(|| {
            let card_id = ref_id(&request.r#ref);
            // F572: verify the bound card's decision in the SQLite approval ledger, never trusting generic AnswerRequest alone.
            let decision = request
                .resolution
                .as_ref()
                .and_then(|_| ledger_decision_for_card(tx.sql, &card_id));
            (card_id, decision)
        })
    })
}

fn store_pending_route(
    tx: &mut Tx,
    agent_id: &str,
    pending: PendingRouteSwitch,
) -> Result<(), crate::error::Rejection> {
    // Replacing a pinned agent's parked dispatch would let its queued work run on the route still awaiting approval.
    if !awaits_dispatch_approval(&pending) && tx.get::<v1::Pin>(agent_id).is_some() {
        refuse_while_parked(tx, agent_id)?;
    }
    unbind_parked_switch_cards(tx, agent_id, None);
    let replaced = tx
        .internal()
        .agents
        .entry(agent_id.to_owned())
        .or_default()
        .pending_route
        .replace(pending);
    if let Some(previous) = replaced {
        let generation = tx.get::<v1::Pin>(agent_id).map_or(0, |pin| pin.generation);
        let winner = tx
            .get::<v1::Pin>(agent_id)
            .and_then(|pin| pin.r#ref.clone());
        settle_pending_route_rejected(
            tx,
            agent_id,
            previous,
            IssueCode::RevisionConflict,
            generation,
            winner,
        )?;
    }
    Ok(())
}

/// A first or re-installed route landed on an idle agent: a parked spawn's own task starts before anything the Owner
/// queued behind it, otherwise the queue's next item does. The caller has finished its own writes.
pub(crate) fn on_route_landed(tx: &mut Tx, agent_id: &str) -> Result<(), crate::error::Rejection> {
    let queued = tx
        .get::<v1::Agent>(agent_id)
        .is_some_and(|agent| match agent_state(agent) {
            Some(AgentState::Queued) => true,
            // A route the owner picked in place of one that was held: nothing asks for a decision any more.
            Some(AgentState::NeedsYou) => !blockers::has_open_blocker(tx, agent_id),
            _ => false,
        });
    if !queued || !turn_settled(tx, agent_id) {
        crate::mission::delivery::promote_next_queued_send(tx, agent_id, true)?;
        return Ok(());
    }
    set_agent_state(tx, agent_id, AgentState::Waiting)?;
    crate::mission::delivery::start_parked_task(tx, agent_id)?;
    if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
        refresh_mission(tx, &mission_id);
    }
    tx.wake_outbox();
    Ok(())
}

fn deny_fallback_state(tx: &mut Tx, agent_id: &str) -> Result<(), crate::error::Rejection> {
    let has_pin = tx.get::<v1::Pin>(agent_id).is_some();
    if has_pin {
        let settled = tx
            .internal_ref()
            .agents
            .get(agent_id)
            .is_none_or(|meta| meta.turn_settled);
        let state = if settled {
            AgentState::Waiting
        } else {
            AgentState::Running
        };
        set_agent_state(tx, agent_id, state)?;
    } else {
        set_agent_state(tx, agent_id, AgentState::Queued)?;
    }
    Ok(())
}

fn resume_approved_pin(
    tx: &mut Tx,
    agent_id: &str,
    pending: &PendingRouteSwitch,
    agent: &v1::Agent,
) -> Result<(), crate::error::Rejection> {
    let target_route = v1::RouteTarget::decode(pending.route_bytes.as_slice())
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let existing_pin = tx.get::<v1::Pin>(agent_id).cloned();
    let account_key = match pending.account_key.clone().filter(|key| !key.is_empty()) {
        Some(key) => key,
        None => resolve_route_account(tx, agent_id, &target_route, None)?,
    };
    let was_settled = turn_settled(tx, agent_id);
    let next = match existing_pin {
        None => install_pin(
            tx,
            agent_id,
            target_route,
            &account_key,
            RouteEventKind::Pinned,
            None,
            "launch_approved",
        )?,
        Some(pin) if crate::handoff::keeps_pin(&pin, &target_route, &account_key) => pin,
        Some(pin) => {
            let context_policy =
                ContextPolicy::try_from(pending.context_policy).unwrap_or(ContextPolicy::Keep);
            let exec_env = if agent.execution_environment_id.is_empty() {
                tx.env.to_owned()
            } else {
                agent.execution_environment_id.clone()
            };
            let mode = validate_route(&target_route, &exec_env)?;
            crate::handoff::gate(
                tx,
                agent_id,
                Some(crate::handoff::Source::Installed(&pin)),
                &target_route,
                &account_key,
                context_policy,
                false,
            )?;
            apply_manual_route_switch(
                tx,
                agent_id,
                target_route,
                &account_key,
                context_policy,
                mode,
                Some(&pin),
                "manual_switch_approved",
            )?
        }
    };
    settle_pending_route_completed(tx, agent_id, pending.clone(), &next)?;
    resume_parked_turn(tx, agent_id, was_settled)
}

fn turn_settled(tx: &Tx, agent_id: &str) -> bool {
    tx.internal_ref()
        .agents
        .get(agent_id)
        .is_none_or(|meta| meta.turn_settled)
}

/// F553: `Running` only while a turn is actually in flight or enqueued; otherwise the agent idles in `Waiting`.
fn resume_parked_turn(
    tx: &mut Tx,
    agent_id: &str,
    was_settled: bool,
) -> Result<(), crate::error::Rejection> {
    let flushed = crate::mission::delivery::start_parked_task(tx, agent_id)?;
    let started = flushed || !was_settled || crate::handoff::restart_open(tx, agent_id)?;
    let state = if started {
        AgentState::Running
    } else {
        AgentState::Waiting
    };
    set_agent_state(tx, agent_id, state)?;
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.turn_settled = !started;
    }
    tx.wake_outbox();
    Ok(())
}

fn resume_denied_primary(
    tx: &mut Tx,
    agent_id: &str,
    pending: &PendingRouteSwitch,
    agent: &v1::Agent,
    mission_id: &str,
) -> Result<(), crate::error::Rejection> {
    let primary = resolve_policy(tx.state(), mission_id, &agent.role_key, "")
        .and_then(|policy| policy.primary)
        .or_else(|| policy_primary(tx.state(), agent_id));
    let Some(primary_route) = primary else {
        return deny_fallback_state(tx, agent_id);
    };
    let author = reviewer_author(tx.state(), agent_id);
    if cross_family_ok(tx.state(), author.as_deref(), &primary_route).is_err() {
        return deny_fallback_state(tx, agent_id);
    }
    let in_flight = InFlight::read(tx, agent_id)?;
    let Some(account_key) = route_accounts(tx, &in_flight, &primary_route, None, None)?
        .into_iter()
        .find(|key| {
            tx.get::<v1::Account>(key)
                .is_some_and(|account| account.harness_key == primary_route.harness_key)
        })
    else {
        return deny_fallback_state(tx, agent_id);
    };
    let standard_primary = primary_route.model_key.clone();
    let was_settled = turn_settled(tx, agent_id);
    match evaluate_dispatch_governance(
        tx,
        DispatchKind::FreshLaunch,
        mission_id,
        agent_id,
        &agent.role_key,
        &primary_route,
        &account_key,
        ChainEntry::Standard,
        Some(&standard_primary),
        false,
    )? {
        GovernanceDecision::Admit { .. } => {}
        GovernanceDecision::Reject(_) | GovernanceDecision::NeedsOwnerApproval { .. } => {
            return deny_fallback_state(tx, agent_id);
        }
    }
    let existing_pin = tx.get::<v1::Pin>(agent_id).cloned();
    match existing_pin {
        None => {
            install_pin(
                tx,
                agent_id,
                primary_route,
                &account_key,
                RouteEventKind::Pinned,
                None,
                "denial_fallback_primary",
            )?;
        }
        Some(pin) if crate::handoff::keeps_pin(&pin, &primary_route, &account_key) => {}
        Some(pin) => {
            let context_policy =
                ContextPolicy::try_from(pending.context_policy).unwrap_or(ContextPolicy::Keep);
            let exec_env = if agent.execution_environment_id.is_empty() {
                tx.env.to_owned()
            } else {
                agent.execution_environment_id.clone()
            };
            let mode = validate_route(&primary_route, &exec_env)?;
            crate::handoff::gate(
                tx,
                agent_id,
                Some(crate::handoff::Source::Installed(&pin)),
                &primary_route,
                &account_key,
                context_policy,
                false,
            )?;
            apply_manual_route_switch(
                tx,
                agent_id,
                primary_route,
                &account_key,
                context_policy,
                mode,
                Some(&pin),
                "denial_fallback_primary",
            )?;
        }
    }
    resume_parked_turn(tx, agent_id, was_settled)
}

/// Admits an approved parked route as things stand now: it lands, the owner is asked again because the approval was
/// spent or went stale, or the refusal says why the account cannot take it yet.
fn land_approved_route(
    tx: &mut Tx,
    agent_id: &str,
    pending: PendingRouteSwitch,
    agent: &v1::Agent,
    mission_id: &str,
) -> Result<(), crate::error::Rejection> {
    let route = v1::RouteTarget::decode(pending.route_bytes.as_slice())
        .map_err(|_| issue(IssueCode::Unsupported))?;
    let account_key = pending.account_key.clone().unwrap_or_default();
    let standard_primary = resolve_policy(tx.state(), mission_id, &agent.role_key, &route.pool_key)
        .and_then(|policy| policy.primary)
        .map(|primary| primary.model_key);
    // Slots gate a new launch on the account, not the pin that already runs there.
    let on_account = tx
        .get::<v1::Pin>(agent_id)
        .is_some_and(|pin| pin.account_key == account_key);
    let kind = match (awaits_dispatch_approval(&pending), on_account) {
        (false, _) => DispatchKind::SetAgentRoute,
        (true, true) => DispatchKind::WarmReviewer,
        (true, false) => DispatchKind::FreshLaunch,
    };
    match evaluate_dispatch_governance(
        tx,
        kind,
        mission_id,
        agent_id,
        &agent.role_key,
        &route,
        &account_key,
        ChainEntry::Standard,
        standard_primary.as_deref(),
        on_account,
    )? {
        GovernanceDecision::Admit { .. } => resume_approved_pin(tx, agent_id, &pending, agent),
        GovernanceDecision::NeedsOwnerApproval {
            approval_id, tuple, ..
        } => {
            tracing::warn!(%agent_id, %approval_id, "the approval of a parked route no longer holds; the owner is asked again");
            keep_parked(tx, agent_id, pending)?;
            emit_model_approval_request(
                tx,
                agent_id,
                mission_id,
                &agent.role_key,
                &approval_id,
                &tuple,
                standard_primary.as_deref().unwrap_or_default(),
            );
            Ok(())
        }
        GovernanceDecision::Reject(reason) => {
            let why = account_wait_reason(tx, &account_key, &route.model_key, &reason);
            Err(reject_reason_rejection(reason).with_reason(&why))
        }
    }
}

/// Why an approved route waits for its account, and the owner action that retries it at once.
fn account_wait_reason(
    tx: &Tx,
    account_key: &str,
    model: &str,
    reason: &governance::RejectReason,
) -> String {
    use governance::RejectReason as R;
    let label = tx
        .get::<v1::Account>(account_key)
        .map(|account| account.label.clone())
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| account_key.to_owned());
    let state = match reason {
        R::HardCap => "has no quota left",
        R::AccountIneligible => "is disabled, busy or rate limited",
        R::EndpointChanged => "has no usable endpoint",
        R::AccountNotRegistered | R::FallbackOnly => "is not available",
    };
    format!(
        "account {label} {state}. When it is available again, choose {model} on {label} for this agent to start it."
    )
}

/// The recorded decision on the agent's parked route, `None` while its card is open or no card holds it.
pub(crate) fn parked_decision(tx: &Tx, agent_id: &str) -> Option<bool> {
    parked_switch_card(tx, agent_id)?.1
}

/// A route is parked on a card the owner has yet to decide.
fn parked_decision_open(tx: &Tx, agent_id: &str) -> bool {
    parked_switch_card(tx, agent_id).is_some_and(|(_, decision)| decision.is_none())
}

/// The agents whose parked route waits on `account_key`.
pub(crate) fn parked_on_account(tx: &Tx, account_key: &str) -> Vec<String> {
    let agents = &tx.internal_ref().agents;
    let waits = |meta: &AgentMeta| {
        let pending = meta.pending_route.as_ref();
        pending.is_some_and(|pending| pending.account_key.as_deref() == Some(account_key))
    };
    let parked = agents.iter().filter(|(_, meta)| waits(meta));
    parked.map(|(agent_id, _)| agent_id.clone()).collect()
}

/// Whether the owner asks for exactly the route `agent_id` already has parked.
fn asks_for_parked_route(
    tx: &Tx,
    agent_id: &str,
    route: &v1::RouteTarget,
    account_key: &str,
) -> bool {
    let agents = &tx.internal_ref().agents;
    let Some(pending) = agents.get(agent_id).and_then(|m| m.pending_route.as_ref()) else {
        return false;
    };
    let parked = v1::Pin {
        route: v1::RouteTarget::decode(pending.route_bytes.as_slice()).ok(),
        account_key: pending.account_key.clone().unwrap_or_default(),
        ..Default::default()
    };
    parked.route.is_some() && crate::handoff::keeps_pin(&parked, route, account_key)
}

/// What [`reconcile_parked_route`] found.
pub(crate) enum ParkedRoute {
    /// No route is parked.
    Absent,
    /// The parked route followed its card's decision.
    Settled,
    /// The agent is gone or stopped: nothing may start.
    Held,
}

/// Applies the decision on the agent's parked route once no blocker is open; `mission::blockers` is its only caller.
pub(crate) fn reconcile_parked_route(
    tx: &mut Tx,
    agent_id: &str,
) -> Result<ParkedRoute, crate::error::Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(ParkedRoute::Held);
    };
    let stopped = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .is_some_and(|meta| meta.explicit_stop)
        || matches!(
            agent_state(&agent),
            Some(AgentState::Stopped | AgentState::Done | AgentState::Failed)
        );
    if stopped {
        // F552: a decision never reopens a stopped spawn; it only retires the parked route.
        unbind_parked_switch_cards(tx, agent_id, None);
        let pending = tx
            .internal()
            .agents
            .get_mut(agent_id)
            .and_then(|meta| meta.pending_route.take());
        if let Some(pending) = pending {
            reject_parked_route(tx, agent_id, pending)?;
        }
        if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
            refresh_mission(tx, &mission_id);
        }
        return Ok(ParkedRoute::Held);
    }
    // F571: the last blocker to close may be a superseded card; the parked switch follows its own card's decision.
    let parked = match parked_switch_card(tx, agent_id) {
        Some((card_id, None)) => {
            tracing::error!(%agent_id, %card_id, "a closed model approval card has no readable decision");
            return Err(issue(IssueCode::Unsupported));
        }
        Some((card_id, Some(decided))) => {
            let current = parked_route_for_approval(tx, agent_id, &card_id, decided).is_some();
            unbind_parked_switch_cards(tx, agent_id, None);
            tx.internal()
                .agents
                .get_mut(agent_id)
                .and_then(|meta| meta.pending_route.take())
                .map(|pending| (pending, decided, current))
        }
        None => None,
    };
    if let Some((pending, approved, current)) = parked {
        let mission_id = mission_of_agent(tx.state(), agent_id).unwrap_or_default();
        let current_pin = tx.get::<v1::Pin>(agent_id).cloned();
        let cur_gen = current_pin.as_ref().map_or(0, |pin| pin.generation);
        let stale =
            !current || (!pending.command_id.is_empty() && cur_gen != pending.requested_generation);
        // Disabling an account keeps its generation, so the approval holds again once it is enabled.
        let disabled = approved && {
            let account_key = pending.account_key.as_deref().unwrap_or_default();
            governance::account_generation(tx.sql, account_key)
                .map_err(governance_rejection)?
                .is_none()
        };
        let result = if stale && !disabled && !pending.command_id.is_empty() {
            // F562/F571: the pin or the carded endpoint moved while the switch waited on the owner; it never lands.
            settle_pending_route_blocked(
                tx,
                agent_id,
                pending,
                IssueCode::RevisionConflict,
                cur_gen,
                current_pin.and_then(|pin| pin.r#ref),
                None,
            )
            .and_then(|()| {
                if tx.get::<v1::Pin>(agent_id).is_some() {
                    let was_settled = turn_settled(tx, agent_id);
                    resume_parked_turn(tx, agent_id, was_settled)
                } else {
                    deny_fallback_state(tx, agent_id)
                }
            })
        } else if approved {
            land_approved_route(tx, agent_id, pending, &agent, &mission_id)
        } else if !pending.command_id.is_empty() {
            reject_parked_route(tx, agent_id, pending).and_then(|()| {
                if tx.get::<v1::Pin>(agent_id).is_some() {
                    let was_settled = turn_settled(tx, agent_id);
                    resume_parked_turn(tx, agent_id, was_settled)
                } else {
                    deny_fallback_state(tx, agent_id)
                }
            })
        } else {
            resume_denied_primary(tx, agent_id, &pending, &agent, &mission_id)
        };
        if !mission_id.is_empty() {
            refresh_mission(tx, &mission_id);
        }
        return result.map(|()| ParkedRoute::Settled);
    }
    Ok(ParkedRoute::Absent)
}

/// The agent's parked route when it is the one the owner card `approval_id` was raised for.
fn parked_route_for_approval(
    tx: &Tx,
    agent_id: &str,
    approval_id: &str,
    approved: bool,
) -> Option<PendingRouteSwitch> {
    let request = tx.get::<v1::OwnerRequest>(approval_id)?;
    if request.source_id != agent_id {
        return None;
    }
    let Some(v1::owner_request::Body::ModelApproval(body)) = request.body.as_ref() else {
        return None;
    };
    // Another turn may spend a `once` approval while a second blocker keeps this route parked.
    if approved && ledger_state(tx.sql, approval_id).as_deref() == Some("used") {
        return None;
    }
    let binding = body.binding.as_ref()?;
    let role_key = &tx.get::<v1::Agent>(agent_id)?.role_key;
    if binding.role_key != *role_key {
        return None;
    }
    let pending = tx
        .internal_ref()
        .agents
        .get(agent_id)?
        .pending_route
        .clone()?;
    let route = v1::RouteTarget::decode(pending.route_bytes.as_slice()).ok()?;
    let account = pending.account_key.as_deref()?;
    // F566/F571: an approval binds live endpoint, account generation and policy revision; a denial retires even after they moved.
    let (fingerprint, account_generation, policy_revision) = match approved {
        true => (
            dispatch_endpoint_fingerprint(tx.state(), &route, account),
            governance::account_generation(tx.sql, account)
                .ok()
                .flatten()?,
            governance::load_policy(tx.sql, role_key, &route.model_key)
                .ok()?
                .policy_revision,
        ),
        false => (
            carded_endpoint_fingerprint(&binding.route_spec),
            binding.account_generation,
            binding.policy_revision,
        ),
    };
    let parked = governance::ApprovalTuple::new(
        &route,
        &route.harness_key,
        account,
        fingerprint.as_deref(),
        account_generation,
        policy_revision,
    )
    .ok()?;
    let carded = governance::ApprovalTuple::from_binding(binding).ok()?;
    (parked == carded).then_some(pending)
}

/// The Local /v1 endpoint fingerprint an owner card's `route_spec` was raised for; `None` for any other adapter.
fn carded_endpoint_fingerprint(route_spec: &str) -> Option<String> {
    let [adapter, _, _, _, fingerprint] = serde_json::from_str::<[String; 5]>(route_spec).ok()?;
    (adapter == governance::LOCAL_V1_ADAPTER).then_some(fingerprint)
}

/// Settles a parked `SetAgentRoute` receipt as `GateBlocked`; parked spawns carry no receipt.
fn reject_parked_route(
    tx: &mut Tx,
    agent_id: &str,
    pending: PendingRouteSwitch,
) -> Result<(), crate::error::Rejection> {
    let pin = tx.get::<v1::Pin>(agent_id);
    let generation = pin.map_or(0, |pin| pin.generation);
    let winner = pin.and_then(|pin| pin.r#ref.clone());
    settle_pending_route_blocked(
        tx,
        agent_id,
        pending,
        IssueCode::GateBlocked,
        generation,
        winner,
        None,
    )
}

pub(crate) fn release_pin(
    tx: &mut Tx,
    agent_id: &str,
    kind: RouteEventKind,
    reason: &str,
) -> Result<(), crate::error::Rejection> {
    let Some(pin) = tx.remove::<v1::Pin>(agent_id) else {
        return Ok(());
    };
    if let Some(pending) = tx.internal().agents.get_mut(agent_id).and_then(|meta| {
        // A Stop decides no owner card: a resumed agent is still parked on it.
        meta.pending_route
            .take_if(|pending| !awaits_dispatch_approval(pending))
    }) {
        settle_pending_route_rejected(
            tx,
            agent_id,
            pending,
            IssueCode::GateBlocked,
            pin.generation,
            None,
        )?;
    }
    new_route_event(
        tx,
        agent_id,
        pin.generation,
        kind,
        Some(&pin),
        None,
        None,
        reason,
    );
    complete_pending_disconnect(tx, &pin.account_key)?;
    Ok(())
}

/// Explicit account slots plus unresolved remote reservations recorded against this account.
fn in_flight_reservations(tx: &Tx, account_key: &str) -> u64 {
    let explicit = tx
        .internal_ref()
        .accounts
        .get(account_key)
        .map(|meta| u64::from(meta.in_flight_reservations))
        .unwrap_or(0);
    let pending_remote = tx
        .internal_ref()
        .inference_reservations
        .values()
        .filter(|reservation| reservation.account_key == account_key)
        .count() as u64;
    explicit + pending_remote
}

#[doc(hidden)]
pub fn reserve_account_slot(
    tx: &mut Tx,
    account_key: &str,
) -> Result<u32, crate::error::Rejection> {
    let account = tx
        .get::<v1::Account>(account_key)
        .cloned()
        .ok_or_else(not_found)?;
    if account_status(&account) != Some(Status::AccountStatusActive) {
        return Err(issue(IssueCode::GateBlocked));
    }
    let meta = tx
        .internal()
        .accounts
        .entry(account_key.to_owned())
        .or_default();
    meta.in_flight_reservations += 1;
    Ok(meta.in_flight_reservations)
}

#[doc(hidden)]
pub fn release_account_reservation(
    tx: &mut Tx,
    account_key: &str,
) -> Result<u32, crate::error::Rejection> {
    let remaining = {
        let meta = tx
            .internal()
            .accounts
            .get_mut(account_key)
            .ok_or_else(not_found)?;
        meta.in_flight_reservations = meta.in_flight_reservations.saturating_sub(1);
        meta.in_flight_reservations
    };
    complete_pending_disconnect(tx, account_key)?;
    Ok(remaining)
}

#[doc(hidden)]
pub fn complete_pending_disconnect(
    tx: &mut Tx,
    account_key: &str,
) -> Result<(), crate::error::Rejection> {
    let Some(mut account) = tx.get::<v1::Account>(account_key).cloned() else {
        return Ok(());
    };
    let pending = account
        .pending_status
        .and_then(|raw| Status::try_from(raw).ok());
    if pending == Some(Status::AccountStatusDisconnected)
        && pin_count(tx.state(), account_key) == 0
        && in_flight_reservations(tx, account_key) == 0
    {
        account.status = Some(Status::AccountStatusDisconnected as i32);
        account.pending_status = None;
        bump(&mut account.r#ref);
        tx.put(account);
    }
    Ok(())
}

#[doc(hidden)]
pub fn turn_reconciled(tx: &Tx, agent_id: &str) -> Result<bool, crate::error::Rejection> {
    if tx
        .get::<v1::Agent>(agent_id)
        .is_some_and(|agent| agent.overlay.is_some())
    {
        return Ok(false);
    }
    let unsettled_effects: i64 = tx
        .sql
        .query_row(
            "SELECT COUNT(*) FROM effect_ledger WHERE target_kind = 'agents' AND target_id = ?1 AND state = 'claimed'",
            params![agent_id],
            |row| row.get(0),
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if unsettled_effects > 0 {
        return Ok(false);
    }
    let reattach_prefix = format!("reattach:{agent_id}:");
    let pending_reattach: i64 = tx
        .sql
        .query_row(
            "SELECT COUNT(*) FROM outbox WHERE kind = 'reattach' AND state != 'done' AND substr(intent_key, 1, length(?1)) = ?1",
            params![reattach_prefix],
            |row| row.get(0),
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if pending_reattach > 0 {
        return Ok(false);
    }
    let generation = tx.get::<v1::Pin>(agent_id).map(|pin| pin.generation);
    let pending_slot = tx
        .internal_ref()
        .inference_reservations
        .values()
        .any(|r| r.agent_id == agent_id && Some(r.pin_generation) == generation);
    Ok(!pending_slot)
}

/// Advances `turn_generation` on continuation while preserving `turn_id` for effect-ledger idempotency.
#[doc(hidden)]
pub fn continue_turn(tx: &mut Tx, agent_id: &str) {
    let fallback_turn = tx.internal_ref().agents.get(agent_id).and_then(|meta| {
        meta.turn_id
            .is_empty()
            .then(|| format!("turn-{agent_id}-1"))
    });
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        if let Some(turn_id) = fallback_turn {
            meta.turn_id = turn_id;
        }
        meta.turn_generation += 1;
        meta.turn_settled = false;
    }
}

/// A manual migration point: the turn ended affirmatively and nothing it started is still open.
fn turn_safe(tx: &Tx, agent_id: &str) -> Result<bool, crate::error::Rejection> {
    let settled = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .is_some_and(|meta| meta.turn_settled);
    Ok(settled && turn_reconciled(tx, agent_id)?)
}

/// `akort.implement` slice cap: 1..=4 owned files; larger work goes to `akort.fanout` or split lanes.
pub fn implement_slice_fits(owned_files: usize) -> bool {
    (1..=SLICE_CAP_MAX_FILES).contains(&owned_files)
}

/// Maximum concurrent non-terminal (`running`, `waiting`, `needs_you`, `queued`) agents in one mission.
/// Terminal (`done`, `failed`, `stopped`) agents release their slot; reusing a warm review slot does not consume one.
pub const MAX_ACTIVE_AGENTS_PER_MISSION: u64 = 64;

pub(crate) fn mission_active_agent_count(state: &DaemonState, mission_id: &str) -> u64 {
    let counts = state.agent_counts(mission_id);
    counts.running + counts.waiting + counts.needs_you + counts.queued
}

/// `delegate_custom` children: non-canonical keys only (else INVALID_ARGUMENT), with a `role.config.*` row (else NOT_FOUND).
pub(crate) fn require_configured_custom_role(
    sql: &rusqlite::Connection,
    role_key: &str,
) -> Result<(), crate::error::Rejection> {
    if role_key.is_empty() || CanonicalRole::parse(role_key).is_some() {
        return Err(invalid());
    }
    read_meta(sql, &format!("{ROLE_CONFIG_META_PREFIX}{role_key}"))
        .map_err(|_| issue(IssueCode::Unsupported))?
        .map(|_| ())
        .ok_or_else(not_found)
}

/// Whether a spawn must pass the sibling `DesignGate`: implement always, fanout when UI-scoped or unlisted.
pub(crate) fn spawn_triggers_design_gate(request: &v1::SpawnRequest) -> bool {
    match request
        .action
        .and_then(|raw| v1::SpawnAction::try_from(raw).ok())
    {
        Some(v1::SpawnAction::Implement) => true,
        Some(v1::SpawnAction::Fanout) => {
            request.owned_files.is_empty()
                || request
                    .owned_files
                    .iter()
                    .any(|path| crate::design::gate::is_ui_scope(path))
        }
        _ => false,
    }
}

fn dispatch_endpoint_fingerprint(
    state: &DaemonState,
    route: &v1::RouteTarget,
    account_key: &str,
) -> Option<String> {
    if route.harness_key != governance::LOCAL_V1_ADAPTER {
        return None;
    }
    state
        .internal
        .accounts
        .get(account_key)
        .and_then(|meta| meta.endpoint.as_ref())
        .or_else(|| state.internal.route_endpoints.get(account_key))
        .map(governance::endpoint_fingerprint)
}

#[allow(clippy::too_many_arguments)]
fn evaluate_dispatch_governance(
    tx: &mut Tx,
    kind: DispatchKind,
    mission_id: &str,
    requester_agent_id: &str,
    role_key: &str,
    route: &v1::RouteTarget,
    account_key: &str,
    chain_entry: ChainEntry,
    standard_primary_model: Option<&str>,
    existing_pin: bool,
) -> Result<GovernanceDecision, crate::error::Rejection> {
    let now = now_ms(tx);
    governance::ensure_legacy_account_source(tx.sql, tx.state(), account_key, now)
        .map_err(governance_rejection)?;
    let fingerprint = dispatch_endpoint_fingerprint(tx.state(), route, account_key);
    let input = GovernanceInput {
        kind,
        requester: ApprovalRequester {
            mission_id,
            agent_id: requester_agent_id,
        },
        role: role_key,
        route,
        adapter_key: &route.harness_key,
        dispatch_account_key: account_key,
        endpoint_fingerprint: fingerprint.as_deref(),
        chain_entry,
        standard_primary_model,
    };
    if existing_pin {
        let live = governance::DispatchLiveState {
            state: tx.state(),
            now_ms: now,
        };
        governance::evaluate(tx.sql, &input, &live, now).map_err(governance_rejection)
    } else {
        let in_flight = InFlight::read(tx, requester_agent_id)?;
        let live = governance::DaemonLiveState {
            state: tx.state(),
            in_flight: &in_flight,
            now_ms: now,
        };
        governance::evaluate(tx.sql, &input, &live, now).map_err(governance_rejection)
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_model_approval_request(
    tx: &mut Tx,
    agent_id: &str,
    mission_id: &str,
    role_key: &str,
    approval_id: &str,
    tuple: &governance::ApprovalTuple,
    primary_model: &str,
) {
    let binding = v1::ModelApprovalBinding {
        route_spec: tuple.route_spec().to_owned(),
        selected_model: tuple.selected_model().to_owned(),
        reasoning_effort: tuple.reasoning_effort().to_owned(),
        account_id: tuple.account_id().to_owned(),
        account_generation: tuple.account_generation(),
        policy_revision: tuple.policy_revision(),
        role_key: role_key.to_owned(),
    };
    unbind_parked_switch_cards(tx, agent_id, Some(approval_id));
    // F571: the card owns the switch parked with it, so only its own decision ever applies that switch.
    let route_ref = match tx
        .internal_ref()
        .agents
        .get(agent_id)
        .and_then(|meta| meta.pending_route.as_ref())
    {
        Some(pending) => tx.make_ref(PARKED_SWITCH_REF_KIND, &pending.command_id, 1),
        None => tx.make_ref("environments", tx.env, 1),
    };
    tx.put(v1::OwnerRequest {
        r#ref: Some(tx.make_ref("requests", approval_id, 1)),
        source_id: agent_id.to_owned(),
        origin: Some(v1::RequestOrigin::OwnerEscalation as i32),
        route_ref: Some(route_ref),
        blocking: true,
        created_at: Some(ts(tx.now)),
        body: Some(v1::owner_request::Body::ModelApproval(
            v1::ModelApprovalBody {
                role_key: role_key.to_owned(),
                primary_model: primary_model.to_owned(),
                binding: Some(binding),
            },
        )),
        resolution: None,
        source_mission_id: Some(mission_id.to_owned()),
        source_mission_title: None,
        source_agent_title: None,
        source_agent_role: Some(role_key.to_owned()),
    });
}

#[doc(hidden)]
pub fn spawn(tx: &mut Tx, request: &v1::SpawnRequest) -> Decision {
    let target = target(&request.meta)?.clone();
    if request.action == Some(v1::SpawnAction::Implement as i32)
        && !implement_slice_fits(request.owned_files.len())
    {
        return Err(issue(IssueCode::SliceTooLarge).with_count(request.owned_files.len() as u64));
    }
    if request.action == Some(v1::SpawnAction::DelegateCustom as i32) {
        require_configured_custom_role(tx.sql, &request.role_key)?;
    }
    let task = spawn_task(tx, request, &target)?;
    let mut parent = tx
        .get::<v1::Agent>(&request.parent_id)
        .cloned()
        .ok_or_else(not_found)?;
    let parent_mission = mission_of_agent(tx.state(), &request.parent_id).ok_or_else(not_found)?;
    let mission_id = match target.mission_id.as_deref().filter(|id| !id.is_empty()) {
        Some(explicit) => {
            if tx.get::<v1::Mission>(explicit).is_none() {
                return Err(not_found());
            }
            if explicit != parent_mission {
                return Err(invalid());
            }
            explicit.to_owned()
        }
        None => parent_mission,
    };
    let mission = tx
        .get::<v1::Mission>(&mission_id)
        .cloned()
        .ok_or_else(not_found)?;
    if pause_phase(&mission) != v1::PausePhase::Live || mission.archived {
        return Err(issue(IssueCode::GateBlocked));
    }
    let owner = tx
        .internal_ref()
        .missions
        .get(&mission_id)
        .map(|meta| meta.owner_environment_id.clone())
        .unwrap_or_else(|| tx.env.to_owned());
    if owner != tx.env {
        return Err(issue(IssueCode::OwnershipUncertain));
    }
    if request.role_key.is_empty() {
        return Err(invalid());
    }
    let stages = request
        .stages_ref
        .clone()
        .filter(|r| !r.id.is_empty())
        .or_else(|| parent.stage_ref.clone())
        .unwrap_or_else(|| tx.make_ref("stages", "guided", 1));
    crate::mission::waves::validate_placement(tx, request)?;
    if spawn_triggers_design_gate(request) {
        crate::design::gate::check_design_gate_for_implement(tx, &mission_id, request)?;
    }
    let is_agent = tx.get::<v1::Agent>(tx.actor).is_some()
        || tx.device == crate::authz::agent_device_id(tx.actor);
    let pool_hint = if is_agent {
        let advertised = advertised_pools_for_spawn(
            tx.state(),
            true,
            &mission_id,
            &request.role_key,
            &request.parent_id,
        );
        admit_route_ref(request.route_ref.as_ref(), &advertised)?;
        String::new()
    } else {
        if let Some(route_ref) = request.route_ref.as_ref()
            && (!matches!(route_ref.kind.as_str(), "pool" | "pools")
                || route_ref.id.is_empty()
                || route_ref.id.trim() != route_ref.id)
        {
            return Err(invalid());
        }
        request
            .route_ref
            .as_ref()
            .filter(|r| matches!(r.kind.as_str(), "pool" | "pools"))
            .map(|r| r.id.clone())
            .unwrap_or_default()
    };
    let review = resolve_review(tx, request, &mission_id)?;
    let task = match &review {
        Some((binding, _)) => task.with_review_binding(binding)?,
        None => task,
    };
    let author = review
        .as_ref()
        .and_then(|(binding, _)| review_author(tx.state(), binding, &request.parent_id));
    if let Some((binding, Some(reviewer_id))) = review.clone() {
        let warm_cross_family = tx
            .get::<v1::Pin>(&reviewer_id)
            .and_then(|pin| pin.route.as_ref())
            .is_none_or(|route| cross_family_ok(tx.state(), author.as_deref(), route).is_ok());
        if warm_cross_family {
            return reuse_reviewer(tx, &reviewer_id, binding, task);
        }
    }
    let active_in_mission = mission_active_agent_count(tx.state(), &mission_id);
    if active_in_mission >= MAX_ACTIVE_AGENTS_PER_MISSION {
        return Err(issue(IssueCode::GateBlocked).with_count(active_in_mission));
    }
    let review_binding = review.map(|(binding, _)| binding);
    let mut family_blocked: Option<crate::error::Rejection> = None;
    let mut cross_family = |state: &DaemonState, route: &v1::RouteTarget| {
        cross_family_ok(state, author.as_deref(), route)
            .map_err(|rejection| family_blocked.get_or_insert(rejection).clone())
            .is_ok()
    };
    let policy = resolve_policy(tx.state(), &mission_id, &request.role_key, &pool_hint);
    let exec_env = tx.env.to_owned();
    let in_flight = InFlight::read(tx, "")?;
    let mut chosen: Option<(u64, bool, v1::RouteTarget, String)> = None;
    if let Some(policy) = &policy {
        let active = tx
            .internal_ref()
            .policy_active_ordinal
            .get(&policy_id(policy))
            .copied()
            .unwrap_or(0);
        let mut earlier_unavailable = false;
        for candidate in policy_routes(tx.state(), policy) {
            if candidate.ordinal < active || validate_route(&candidate.route, &exec_env).is_err() {
                continue;
            }
            let triggered = candidate.trigger.on_macro_quota
                || outage_threshold_secs(policy, &candidate.trigger).is_some();
            let switch_allowed = candidate.ordinal == 0 || candidate.ordinal == active || triggered;
            // F533: a configured trigger alone is not a failover; an earlier entry must have had no account.
            let failover_eligible = candidate.ordinal > 0
                && (candidate.ordinal == active || (triggered && earlier_unavailable));
            if !switch_allowed {
                continue;
            }
            if !cross_family(tx.state(), &candidate.route) {
                earlier_unavailable = true;
                continue;
            }
            let ranked = route_accounts(tx, &in_flight, &candidate.route, None, None)?;
            earlier_unavailable |= ranked.is_empty();
            if let Some(account) = ranked.first() {
                chosen = Some((
                    candidate.ordinal,
                    failover_eligible,
                    candidate.route.clone(),
                    account.clone(),
                ));
                break;
            }
        }
    } else if !pool_hint.is_empty() {
        let pool = tx
            .get::<v1::Pool>(&pool_hint)
            .cloned()
            .ok_or_else(not_found)?;
        let model_key = tx
            .rows::<v1::Model>()
            .values()
            .find(|m| m.harness_key == pool.harness_key)
            .map(|m| m.model_key.clone())
            .unwrap_or_default();
        let route = v1::RouteTarget {
            environment_id: exec_env.clone(),
            harness_key: pool.harness_key.clone(),
            model_key,
            pool_key: pool_hint.clone(),
            effort_key: None,
            execution_mode: Some(RouteExecutionMode::LocalExecution as i32),
        };
        if cross_family(tx.state(), &route)
            && let Some(account) = route_accounts(tx, &in_flight, &route, None, None)?
                .into_iter()
                .next()
        {
            chosen = Some((0, false, route, account));
        }
    } else if let Some(parent_route) = tx
        .get::<v1::Pin>(&request.parent_id)
        .and_then(|pin| pin.route.clone())
    {
        validate_route(&parent_route, &exec_env)?;
        if cross_family(tx.state(), &parent_route)
            && let Some(account) = route_accounts(tx, &in_flight, &parent_route, None, None)?
                .into_iter()
                .next()
        {
            chosen = Some((0, false, parent_route, account));
        }
    } else {
        return Err(invalid());
    }
    if chosen.is_none()
        && let Some(rejection) =
            family_blocked.or_else(|| cross_family_wait(tx.state(), author.as_deref()))
    {
        return Err(rejection);
    }

    let agent_id = tx.next_id("agent");
    let primary_model = policy
        .as_ref()
        .and_then(|policy| policy.primary.as_ref())
        .map(|route| route.model_key.as_str());
    let dispatch_kind = if policy.is_some() {
        DispatchKind::FreshLaunch
    } else if !pool_hint.is_empty() {
        DispatchKind::CallerPool
    } else {
        DispatchKind::InheritedParent
    };
    let mut needs_owner: Option<(String, governance::ApprovalTuple)> = None;
    if let Some((ordinal, failover_eligible, route, account)) = &chosen {
        let chain_entry = if *ordinal == 0 {
            ChainEntry::Standard
        } else {
            ChainEntry::FallbackOnly {
                failover_eligible: *failover_eligible,
            }
        };
        match evaluate_dispatch_governance(
            tx,
            dispatch_kind,
            &mission_id,
            &agent_id,
            &request.role_key,
            route,
            account,
            chain_entry,
            primary_model,
            false,
        )? {
            GovernanceDecision::Admit { .. } => {}
            GovernanceDecision::Reject(reason) => return Err(reject_reason_rejection(reason)),
            GovernanceDecision::NeedsOwnerApproval {
                approval_id, tuple, ..
            } => {
                needs_owner = Some((approval_id, tuple));
            }
        }
    }
    let state = if needs_owner.is_some() {
        AgentState::NeedsYou
    } else if chosen.is_some() {
        AgentState::Running
    } else {
        AgentState::Queued
    };
    let agent = v1::Agent {
        r#ref: Some(tx.make_ref("agents", &agent_id, 1)),
        parent_id: Some(request.parent_id.clone()),
        thread_id: format!("thread-{agent_id}"),
        title: request.role_key.clone(),
        role_key: request.role_key.clone(),
        state: Some(state as i32),
        overlay: None,
        pin_ref: None,
        stage_ref: Some(stages),
        child_count: 0,
        wave_id: request.wave_id.clone(),
        execution_environment_id: exec_env,
    };
    let result = agent.r#ref.clone();
    let child_target = agent_target(tx.env, &agent_id, &agent.thread_id);
    tx.internal().agent_ordinal += 1;
    let ordinal = tx.internal_ref().agent_ordinal;
    tx.internal().agents.insert(
        agent_id.clone(),
        AgentMeta {
            mission_id: mission_id.clone(),
            turn_id: format!("turn-{agent_id}-1"),
            policy_id: policy.as_ref().map(policy_id),
            route_ordinal: chosen.as_ref().map(|c| c.0).unwrap_or_default(),
            ordinal,
            turn_settled: chosen.is_none() || needs_owner.is_some(),
            owned_files: request.owned_files.clone(),
            ..Default::default()
        },
    );
    tx.put(agent);
    if let Some(w) = &request.wave_id {
        crate::mission::waves::on_member_spawned(tx, w, &agent_id)?;
    }
    let round = review_binding.as_ref().map_or(1, |binding| binding.round);
    if let Some(binding) = review_binding {
        bind_review_slot(tx, &agent_id, binding)?;
    }
    parent.child_count += 1;
    bump(&mut parent.r#ref);
    tx.put(parent);
    if let Some((approval_id, tuple)) = needs_owner {
        if let Some((_, _, route, account)) = &chosen {
            store_pending_route(tx, &agent_id, parked_dispatch_pending(route, account, 0))?;
        }
        emit_model_approval_request(
            tx,
            &agent_id,
            &mission_id,
            &request.role_key,
            &approval_id,
            &tuple,
            primary_model.unwrap_or_default(),
        );
        deliver_task(tx, &agent_id, &child_target, round, task)?;
    } else {
        if let Some((_, _, route, account)) = chosen {
            install_pin(
                tx,
                &agent_id,
                route,
                &account,
                RouteEventKind::Pinned,
                None,
                "launch",
            )?;
        }
        deliver_task(tx, &agent_id, &child_target, round, task)?;
    }
    refresh_mission(tx, &mission_id);
    Ok(Accepted::intent(1, result))
}

/// The child's initial task: a pre-staged `task_ref` (CAS-rebound on delivery) or inline `task_text`.
enum SpawnTask {
    None,
    Staged {
        task: v1::Ref,
        bound_key: String,
        /// Review binding text queued after the sealed body, which cannot carry the footer.
        binding_notice: Option<String>,
    },
    Inline(String),
}

/// Inline task cap; larger bodies must be pre-staged and passed as `task_ref`.
pub const MAX_SPAWN_TASK_TEXT: usize = 32 * 1024;

impl SpawnTask {
    /// Appends the resolved review slot/round so the reviewer knows what to submit; a sealed staged body gets a separate notice message.
    fn with_review_binding(self, binding: &ReviewBinding) -> Result<Self, crate::error::Rejection> {
        let footer = review_binding_footer(binding);
        let text = match self {
            Self::None => footer.trim_start().to_owned(),
            Self::Inline(text) => text + &footer,
            Self::Staged {
                task, bound_key, ..
            } => {
                return Ok(Self::Staged {
                    task,
                    bound_key,
                    binding_notice: Some(footer.trim_start().to_owned()),
                });
            }
        };
        if text.len() > MAX_SPAWN_TASK_TEXT {
            return Err(invalid());
        }
        Ok(Self::Inline(text))
    }
}

fn review_binding_footer(binding: &ReviewBinding) -> String {
    let subject = if binding.plan_id.is_empty() {
        format!("lane_id={}, head_sha={}", binding.lane_id, binding.head_sha)
    } else {
        format!("plan_id={}", binding.plan_id)
    };
    format!(
        "\n\nReview binding: {subject}, review_slot_id={}, review_round={}",
        binding.review_slot_id, binding.round
    )
}

fn spawn_task(
    tx: &Tx,
    request: &v1::SpawnRequest,
    spawn_target: &v1::Target,
) -> Result<SpawnTask, crate::error::Rejection> {
    let task = request.task_ref.clone().filter(|r| !r.id.is_empty());
    let text = request.task_text.clone().filter(|text| !text.is_empty());
    match (task, text) {
        (Some(_), Some(_)) => Err(invalid()),
        (None, Some(text)) if text.len() > MAX_SPAWN_TASK_TEXT => Err(invalid()),
        (None, Some(text)) => Ok(SpawnTask::Inline(text)),
        (Some(task), None) => {
            let bound_key = validate_task_ref(tx, &task, spawn_target)?;
            Ok(SpawnTask::Staged {
                task,
                bound_key,
                binding_notice: None,
            })
        }
        (None, None) => Ok(SpawnTask::None),
    }
}

/// Stages (inline) or rebinds (staged) the task onto `child` and queues it there, inside the spawn tx.
fn deliver_task(
    tx: &mut Tx,
    agent_id: &str,
    child: &v1::Target,
    round: u32,
    task: SpawnTask,
) -> Result<(), crate::error::Rejection> {
    match task {
        SpawnTask::None => Ok(()),
        SpawnTask::Staged {
            task,
            bound_key,
            binding_notice,
        } => {
            rebind_task(tx, &task.id, &bound_key, child)?;
            crate::mission::park_spawn_task(tx, child, task)?;
            match binding_notice {
                Some(notice) => stage_and_queue_text(
                    tx,
                    child,
                    format!("spawn-task-{agent_id}-r{round}-binding"),
                    notice,
                ),
                None => Ok(()),
            }
        }
        SpawnTask::Inline(text) => {
            stage_and_queue_text(tx, child, format!("spawn-task-{agent_id}-r{round}"), text)
        }
    }
}

fn stage_and_queue_text(
    tx: &mut Tx,
    child: &v1::Target,
    batch_id: String,
    text: String,
) -> Result<(), crate::error::Rejection> {
    crate::staging::stage_batch(
        tx,
        &v1::StageBatchRequest {
            meta: Some(v1::CommandMeta {
                target: Some(child.clone()),
                ..Default::default()
            }),
            batch_id: batch_id.clone(),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            digest: crate::staging::digest(text.as_bytes()),
            chunk: text.into_bytes(),
            final_chunk: true,
        },
    )?;
    let message = tx.make_ref(STAGED_BATCH_KIND, &batch_id, 1);
    crate::mission::park_spawn_task(tx, child, message)
}

fn agent_target(env: &str, agent_id: &str, thread_id: &str) -> v1::Target {
    v1::Target {
        environment_id: env.to_owned(),
        thread_id: Some(thread_id.to_owned()),
        entity_id: Some(agent_id.to_owned()),
        ..Default::default()
    }
}

/// Review spawns bind `(lane|plan, head_sha, slot, round)`; `Some(agent_id)` names a live same-slot reviewer to reuse.
fn resolve_review(
    tx: &Tx,
    request: &v1::SpawnRequest,
    mission_id: &str,
) -> Result<Option<(ReviewBinding, Option<String>)>, crate::error::Rejection> {
    let spec = match request
        .action
        .and_then(|raw| v1::SpawnAction::try_from(raw).ok())
    {
        Some(v1::SpawnAction::RequestReview) => false,
        Some(v1::SpawnAction::RequestSpecReview) => true,
        _ => return Ok(None),
    };
    if request.lane_id.is_empty() || (!spec && request.head_sha.is_empty()) {
        return Err(invalid());
    }
    let subject = tx
        .get::<v1::PlanNode>(&request.lane_id)
        .ok_or_else(not_found)?;
    if !crate::authz::coordinator_scopes_node(
        tx.state(),
        &request.parent_id,
        mission_id,
        &request.lane_id,
    ) {
        return Err(issue(IssueCode::PermissionDenied));
    }
    let lane_slot = (!spec)
        .then(|| subject.review_slot_id.clone())
        .flatten()
        .filter(|slot| !slot.is_empty());
    let slot = Some(request.review_slot_id.clone())
        .filter(|slot| !slot.is_empty())
        .or(lane_slot)
        .unwrap_or_else(|| {
            let kind = if spec { "spec-review" } else { "review" };
            format!("{kind}:{}:{}", request.parent_id, request.lane_id)
        });
    // The holder keeps its binding until superseded, so rounds never repeat within a slot.
    let holder = crate::authz::review_slot_holder(tx.state(), &request.parent_id, &slot);
    let last_round = holder.map_or(0, |(_, binding)| binding.round);
    let live_holder = holder
        .map(|(id, _)| id)
        .filter(|id| {
            tx.get::<v1::Agent>(id).is_some_and(|agent| {
                agent.role_key == request.role_key
                    && !matches!(
                        agent_state(agent),
                        Some(AgentState::Done | AgentState::Failed | AgentState::Stopped)
                    )
            })
        })
        .map(str::to_owned);
    let (plan_id, lane_id) = if spec {
        (request.lane_id.clone(), String::new())
    } else {
        (String::new(), request.lane_id.clone())
    };
    let binding = ReviewBinding {
        lane_id,
        head_sha: request.head_sha.clone(),
        review_slot_id: slot,
        round: last_round + 1,
        tail_items: request.tail_items.clone(),
        plan_id,
        structural_revision: subject.structural_revision,
        review_generation: subject.review_generation,
        admitted_review_id: None,
    };
    Ok(Some((binding, live_holder)))
}

/// Re-dispatches a review round to the slot's live reviewer instead of spawning a second one.
fn reuse_reviewer(
    tx: &mut Tx,
    reviewer_id: &str,
    binding: ReviewBinding,
    task: SpawnTask,
) -> Decision {
    let reviewer = tx
        .get::<v1::Agent>(reviewer_id)
        .cloned()
        .ok_or_else(not_found)?;
    if let Some((route, account_key)) = tx.get::<v1::Pin>(reviewer_id).and_then(|pin| {
        pin.route
            .clone()
            .map(|route| (route, pin.account_key.clone()))
    }) {
        let mission_id = mission_of_agent(tx.state(), reviewer_id).unwrap_or_default();
        let standard_primary =
            resolve_policy(tx.state(), &mission_id, &reviewer.role_key, &route.pool_key)
                .and_then(|policy| policy.primary)
                .map(|primary| primary.model_key);
        match evaluate_dispatch_governance(
            tx,
            DispatchKind::WarmReviewer,
            &mission_id,
            reviewer_id,
            &reviewer.role_key,
            &route,
            &account_key,
            ChainEntry::Standard,
            standard_primary.as_deref(),
            true,
        )? {
            GovernanceDecision::Admit { .. } => {}
            GovernanceDecision::Reject(reason) => {
                return Err(reject_reason_rejection(reason));
            }
            GovernanceDecision::NeedsOwnerApproval {
                approval_id, tuple, ..
            } => {
                let cur_gen = tx
                    .get::<v1::Pin>(reviewer_id)
                    .map_or(0, |pin| pin.generation);
                store_pending_route(
                    tx,
                    reviewer_id,
                    parked_dispatch_pending(&route, &account_key, cur_gen),
                )?;
                let round = binding.round;
                bind_review_slot(tx, reviewer_id, binding)?;
                let child = agent_target(tx.env, reviewer_id, &reviewer.thread_id);
                deliver_task(tx, reviewer_id, &child, round, task)?;
                emit_model_approval_request(
                    tx,
                    reviewer_id,
                    &mission_id,
                    &reviewer.role_key,
                    &approval_id,
                    &tuple,
                    standard_primary.as_deref().unwrap_or_default(),
                );
                set_agent_state(tx, reviewer_id, AgentState::NeedsYou)?;
                refresh_mission(tx, &mission_id);
                return Ok(Accepted::intent(1, reviewer.r#ref));
            }
        }
    }
    let round = binding.round;
    bind_review_slot(tx, reviewer_id, binding)?;
    let child = agent_target(tx.env, reviewer_id, &reviewer.thread_id);
    deliver_task(tx, reviewer_id, &child, round, task)?;
    Ok(Accepted::intent(1, reviewer.r#ref))
}

/// Binds `reviewer_id` to the slot and clears every other binding on it, so a replaced reviewer cannot submit.
fn bind_review_slot(
    tx: &mut Tx,
    reviewer_id: &str,
    binding: ReviewBinding,
) -> Result<(), crate::error::Rejection> {
    let parent_id = tx
        .get::<v1::Agent>(reviewer_id)
        .and_then(|agent| agent.parent_id.clone())
        .unwrap_or_default();
    let superseded: Vec<String> = tx
        .rows::<v1::Agent>()
        .iter()
        .filter(|(id, agent)| {
            id.as_str() != reviewer_id && agent.parent_id.as_deref() == Some(parent_id.as_str())
        })
        .map(|(id, _)| id.clone())
        .collect();
    let agents = &mut tx.internal().agents;
    for id in superseded {
        if let Some(meta) = agents.get_mut(&id)
            && meta
                .review_binding
                .as_ref()
                .is_some_and(|prior| prior.review_slot_id == binding.review_slot_id)
        {
            meta.review_binding = None;
        }
    }
    agents
        .get_mut(reviewer_id)
        .ok_or_else(not_found)?
        .review_binding = Some(binding);
    Ok(())
}

/// A staged task must be the caller's own `MessageBody`, unbound or bound to this spawn's target; returns its current key.
fn validate_task_ref(
    tx: &Tx,
    task: &v1::Ref,
    spawn_target: &v1::Target,
) -> Result<String, crate::error::Rejection> {
    read_sealed(tx, task, v1::StagePurpose::MessageBody, spawn_target)?;
    let bound_key = tx
        .internal_ref()
        .staged_bindings
        .get(&task.id)
        .map(|binding| binding.target_key.clone())
        .ok_or_else(|| issue(IssueCode::PermissionDenied))?;
    if !bound_key.is_empty() && bound_key != target_key(spawn_target) {
        return Err(issue(IssueCode::PermissionDenied));
    }
    Ok(bound_key)
}

/// CAS-rebinds the task batch from the spawn target to the child thread so later queue promotion can read it.
fn rebind_task(
    tx: &mut Tx,
    batch_id: &str,
    expected_key: &str,
    child: &v1::Target,
) -> Result<(), crate::error::Rejection> {
    let child_key = target_key(child);
    let binding = tx
        .internal()
        .staged_bindings
        .get_mut(batch_id)
        .filter(|binding| binding.target_key == expected_key)
        .ok_or_else(|| issue(IssueCode::RevisionConflict))?;
    binding.target_key = child_key;
    Ok(())
}

fn set_overlay(tx: &mut Tx, agent_id: &str, error: &v1::ProviderError) {
    let Some(mut agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return;
    };
    if !matches!(
        agent_state(&agent),
        Some(AgentState::Running | AgentState::Waiting | AgentState::Queued)
    ) {
        return;
    }
    let attempt = agent.overlay.as_ref().map(|o| o.attempt).unwrap_or(0) + 1;
    let since = agent
        .overlay
        .as_ref()
        .and_then(|o| o.since)
        .unwrap_or_else(|| ts(tx.now));
    let backoff = tx.now + chrono::Duration::milliseconds(1_000 * (1 << attempt.min(6)) as i64);
    let next_probe = match retry_at(tx.now, error.retry_after_ms) {
        RetryAt::At(at) => at,
        RetryAt::Absent | RetryAt::OutOfRange => backoff,
    };
    agent.overlay = Some(v1::ReconnectingOverlay {
        error: Some(error.clone()),
        attempt,
        since: Some(since),
        next_probe_at: Some(ts(next_probe)),
        last_ok: agent.overlay.as_ref().and_then(|o| o.last_ok),
        recovery_id: format!("reconnect-{agent_id}"),
    });
    bump(&mut agent.r#ref);
    tx.put(agent);
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.reconnect_attempts = attempt;
    }
}

pub(crate) fn clear_overlay(tx: &mut Tx, agent_id: &str) {
    let Some(mut agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return;
    };
    if agent.overlay.is_none() {
        return;
    }
    agent.overlay = None;
    bump(&mut agent.r#ref);
    tx.put(agent);
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.reconnect_attempts = 0;
    }
}

/// The first of the ranked `accounts` whose switch from `pin` to `route` the handoff gate admits: a gated warm account
/// never hides a lower-ranked eligible one.
#[doc(hidden)]
pub fn admitted_account(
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
                reason_code: review_gates::WAITING_ON_CROSS_FAMILY_QUOTA.to_owned(),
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

/// The outage failover threshold of one of `policy`'s triggers; a stored value no write accepts never fails over.
fn outage_threshold_secs(
    policy: &v1::FallbackPolicy,
    trigger: &v1::FallbackTrigger,
) -> Option<u64> {
    let secs = trigger.on_provider_outage_after_secs;
    if let Err(error) = akort_proto::validate_outage_failover_secs(secs) {
        tracing::error!(policy_id = %policy_id(policy), %error, "a fallback policy has an invalid outage threshold; it causes no failover");
        return None;
    }
    secs
}

/// Applies one classified provider error observed on the agent's pin `observed_generation`.
#[doc(hidden)]
pub fn report_provider_error(
    tx: &mut Tx,
    agent_id: &str,
    observed_generation: u64,
    error: &v1::ProviderError,
) -> Result<ErrorOutcome, crate::error::Rejection> {
    let class: ErrorClass = enum_field("error.class", error.class)?;
    let pin = tx.get::<v1::Pin>(agent_id).cloned().ok_or_else(not_found)?;
    if pin.generation != observed_generation {
        return Ok(ErrorOutcome::Stale);
    }
    let account_key = pin.account_key.clone();
    let now = now_ms(tx);
    let reaction = react(class);
    let mut next_pin = None;
    match class {
        ErrorClass::TransientNetwork => set_overlay(tx, agent_id, error),
        ErrorClass::ProviderOutage => {
            set_overlay(tx, agent_id, error);
            let since = mark_outage_since(tx, &account_key, now);
            let threshold = tx
                .internal_ref()
                .agents
                .get(agent_id)
                .and_then(|meta| meta.policy_id.clone())
                .and_then(|id| tx.get::<v1::FallbackPolicy>(&id))
                .and_then(|policy| outage_threshold_secs(policy, policy.trigger.as_ref()?));
            if let Some(secs) = threshold {
                let threshold_ms = i64::try_from(secs)
                    .unwrap_or(i64::MAX)
                    .saturating_mul(1_000);
                if now.saturating_sub(since) >= threshold_ms {
                    clear_overlay(tx, agent_id);
                    next_pin = rollover(tx, agent_id, Some(class), "provider_error")?;
                }
            }
        }
        ErrorClass::MicroRateLimit => {
            set_overlay(tx, agent_id, error);
            throttle_account(
                tx,
                &account_key,
                retry_at(tx.now, error.retry_after_ms).at_ms(),
            );
        }
        ErrorClass::MacroQuotaExhausted => {
            let Some(resets_at) = error.resets_at else {
                set_overlay(tx, agent_id, error);
                return Ok(ErrorOutcome::Applied {
                    reaction: Reaction::Reconnecting,
                    pin: None,
                });
            };
            cool_account(tx, &account_key, resets_at);
            clear_overlay(tx, agent_id);
            next_pin = rollover(tx, agent_id, Some(class), "provider_error")?;
        }
        ErrorClass::SessionLost => {
            let turn = tx
                .internal_ref()
                .agents
                .get(agent_id)
                .map(|meta| meta.turn_id.clone())
                .unwrap_or_default();
            tx.enqueue(
                format!("reattach:{agent_id}:{}:{turn}", pin.generation),
                "reattach",
                ("agents", agent_id),
                Vec::new(),
            );
            clear_overlay(tx, agent_id);
        }
        ErrorClass::FatalConfig => {}
    }
    if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
        refresh_mission(tx, &mission_id);
    }
    Ok(ErrorOutcome::Applied {
        reaction,
        pin: next_pin.map(Box::new),
    })
}

/// One unhealthy → healthy edge for an account: clear unheld overlays, restore cooled accounts past reset
/// and apply each affected policy's failback mode. Never moves a healthy replacement pin; while a live
/// network-class outage hold remains on the account its health stays as it is and nothing fails back.
#[doc(hidden)]
pub fn report_green(
    tx: &mut Tx,
    account_key: &str,
) -> Result<Vec<String>, crate::error::Rejection> {
    let mut account = tx
        .get::<v1::Account>(account_key)
        .cloned()
        .ok_or_else(not_found)?;
    let network_held = network_hold_remains(tx, account_key);
    if !network_held {
        account.health = Some(AccountHealth::Healthy as i32);
        account.measured_at = Some(ts(tx.now));
    }
    let reset_passed = account
        .resets_at
        .as_ref()
        .and_then(from_ts)
        .is_none_or(|reset| reset <= tx.now);
    if account_status(&account) == Some(Status::AccountStatusCooldown) && reset_passed {
        account.status = Some(Status::AccountStatusActive as i32);
        account.resets_at = None;
        let expired_quotas: Vec<v1::QuotaWindow> = tx
            .rows::<v1::QuotaWindow>()
            .values()
            .filter(|quota| {
                quota.account_key == account_key
                    && quota
                        .resets_at
                        .as_ref()
                        .and_then(from_ts)
                        .is_none_or(|reset| reset <= tx.now)
            })
            .cloned()
            .collect();
        for mut quota in expired_quotas {
            quota.used_fraction = 0.0;
            quota.measured_at = Some(ts(tx.now));
            bump(&mut quota.r#ref);
            tx.put(quota);
        }
    }
    let active_after = account_status(&account) == Some(Status::AccountStatusActive);
    let harness_key = account.harness_key.clone();
    bump(&mut account.r#ref);
    tx.put(account);
    if !network_held && let Some(meta) = tx.internal().accounts.get_mut(account_key) {
        meta.outage_since_ms = None;
    }
    let pinned: Vec<String> = tx
        .rows::<v1::Pin>()
        .values()
        .filter(|pin| pin.account_key == account_key)
        .map(|pin| pin.agent_id.clone())
        .collect();
    let in_flight = InFlight::read(tx, "")?;
    for agent_id in &pinned {
        let held = tx
            .internal_ref()
            .agents
            .get(agent_id)
            .is_some_and(|meta| meta.hold.is_some());
        if held
            || waits_on_cross_family_quota(tx.state(), agent_id)
                && !cross_family_route_recovered(tx.state(), &in_flight, agent_id, now_ms(tx))
        {
            continue;
        }
        clear_overlay(tx, agent_id);
    }
    if !active_after || network_held {
        return Ok(Vec::new());
    }
    blockers::retry_on_account(tx, account_key)?;
    let pool_key = tx
        .internal_ref()
        .accounts
        .get(account_key)
        .map(|meta| meta.pool_key.clone())
        .unwrap_or_default();
    let policies: Vec<v1::FallbackPolicy> = tx
        .rows::<v1::FallbackPolicy>()
        .values()
        .filter(|policy| {
            policy.primary.as_ref().is_some_and(|primary| {
                primary.pool_key == pool_key && primary.harness_key == harness_key
            })
        })
        .cloned()
        .collect();
    let mut failed_back = Vec::new();
    for policy in policies {
        let id = policy_id(&policy);
        let active = tx
            .internal_ref()
            .policy_active_ordinal
            .get(&id)
            .copied()
            .unwrap_or(0);
        if active == 0 {
            continue;
        }
        match failback_mode(&policy) {
            FailbackPolicy::FailbackNewAgentsImmediately => {
                tx.internal().policy_active_ordinal.insert(id.clone(), 0);
                failed_back.push(id);
            }
            FailbackPolicy::FailbackNextTurn => {
                tx.internal().policy_active_ordinal.insert(id.clone(), 0);
                for meta in tx.internal().agents.values_mut() {
                    if meta.policy_id.as_deref() == Some(id.as_str()) && meta.route_ordinal > 0 {
                        meta.failback_pending = true;
                    }
                }
                failed_back.push(id);
            }
            FailbackPolicy::FailbackManual => {}
        }
    }
    Ok(failed_back)
}

/// A rate-limit hold without a provider `Retry-After` waits this long before its timer proves recovery.
pub const RATE_LIMIT_HOLD_MS: i64 = 60_000;

fn mark_outage_since(tx: &mut Tx, account_key: &str, now: i64) -> i64 {
    let meta = tx
        .internal()
        .accounts
        .entry(account_key.to_owned())
        .or_default();
    *meta.outage_since_ms.get_or_insert(now)
}

fn throttle_account(tx: &mut Tx, account_key: &str, retry_after_until_ms: Option<i64>) {
    let meta = tx
        .internal()
        .accounts
        .entry(account_key.to_owned())
        .or_default();
    aimd_halve(meta);
    meta.retry_after_until_ms = retry_after_until_ms;
}

fn cool_account(tx: &mut Tx, account_key: &str, resets_at: prost_types::Timestamp) {
    if let Some(mut account) = tx.get::<v1::Account>(account_key).cloned() {
        if account_status(&account) == Some(Status::AccountStatusActive) {
            account.status = Some(Status::AccountStatusCooldown as i32);
        }
        account.resets_at = Some(resets_at);
        bump(&mut account.r#ref);
        tx.put(account);
    }
}

fn mark_unhealthy(tx: &mut Tx, account_key: &str) {
    if let Some(mut account) = tx.get::<v1::Account>(account_key).cloned()
        && account_health(&account) != Some(AccountHealth::Unhealthy)
    {
        account.health = Some(AccountHealth::Unhealthy as i32);
        account.measured_at = Some(ts(tx.now));
        bump(&mut account.r#ref);
        tx.put(account);
    }
}

/// A provider-supplied wait as a checked, representable instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryAt {
    Absent,
    At(chrono::DateTime<chrono::Utc>),
    /// Unrepresentable as an instant; it counts as no evidence.
    OutOfRange,
}

impl RetryAt {
    pub fn at_ms(self) -> Option<i64> {
        match self {
            Self::At(at) => Some(at.timestamp_millis()),
            Self::Absent | Self::OutOfRange => None,
        }
    }
}

/// The one deadline every hold, overlay and AIMD write derives from `retry_after_ms`; never unchecked arithmetic.
pub fn retry_at(now: chrono::DateTime<chrono::Utc>, retry_after_ms: Option<u64>) -> RetryAt {
    let Some(ms) = retry_after_ms else {
        return RetryAt::Absent;
    };
    i64::try_from(ms)
        .ok()
        .and_then(chrono::Duration::try_milliseconds)
        .and_then(|wait| now.checked_add_signed(wait))
        .map_or(RetryAt::OutOfRange, RetryAt::At)
}

/// What proves an outage hold over: reachability for the network classes, the persisted timer for the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProofClass {
    Network,
    Timer,
}

impl ProofClass {
    /// `None` for classes that never take an outage hold.
    pub fn of(class: ErrorClass) -> Option<Self> {
        match class {
            ErrorClass::TransientNetwork | ErrorClass::ProviderOutage => Some(Self::Network),
            ErrorClass::MicroRateLimit | ErrorClass::MacroQuotaExhausted => Some(Self::Timer),
            ErrorClass::SessionLost | ErrorClass::FatalConfig => None,
        }
    }
}

/// One agent's durable outage hold with the evidence recorded when it was taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutageHold {
    pub agent_id: String,
    pub account: String,
    pub class: ErrorClass,
    pub proof: ProofClass,
    /// The latest persisted timer; the hold is never released before it.
    pub deadline_ms: Option<i64>,
    pub since_ms: i64,
}

impl OutageHold {
    /// A timer-class hold without a recorded deadline never elapses; only an Owner resume releases it.
    pub fn elapsed(&self, now_ms: i64) -> bool {
        match (self.proof, self.deadline_ms) {
            (_, Some(deadline)) => deadline <= now_ms,
            (ProofClass::Timer, None) => false,
            (ProofClass::Network, None) => true,
        }
    }
}

/// Every durable outage hold, read from `AgentMeta` and never from overlays; a hold of an unknown class is not listed and stays held.
pub fn outage_holds(state: &DaemonState) -> Vec<OutageHold> {
    state
        .internal
        .agents
        .iter()
        .filter_map(|(agent_id, meta)| {
            let hold = meta.hold.as_ref()?;
            let crate::state::HoldReason::Outage {
                account,
                class,
                retry_after_until_ms,
                resets_at,
            } = &hold.reason
            else {
                return None;
            };
            let class = ErrorClass::try_from(*class).ok()?;
            Some(OutageHold {
                agent_id: agent_id.clone(),
                account: account.clone(),
                class,
                proof: ProofClass::of(class)?,
                deadline_ms: (*retry_after_until_ms).max(*resets_at),
                since_ms: hold.since_ms,
            })
        })
        .collect()
}

pub fn account_probe_epoch(state: &DaemonState, account_key: &str) -> u64 {
    state
        .internal
        .accounts
        .get(account_key)
        .map_or(0, |meta| meta.probe_epoch)
}

/// A hold recovery may release: neither Stopped nor stopping, nor in a paused mission.
fn hold_resumable(tx: &Tx, agent_id: &str) -> bool {
    crate::mission::waves::wake_deliverable(tx, agent_id)
}

/// A resumable network-class hold on the account that no reachability proof has released yet.
fn network_hold_remains(tx: &Tx, account_key: &str) -> bool {
    outage_holds(tx.state()).iter().any(|hold| {
        hold.account == account_key
            && hold.proof == ProofClass::Network
            && hold_resumable(tx, &hold.agent_id)
    })
}

/// The outage close the turn ledger runs instead of the normal settle once a provider signal was recorded:
/// the turn ends without its pending route or failback, and the agent waits under a durable hold.
#[doc(hidden)]
pub fn outage_terminal_in_tx(
    tx: &mut Tx,
    close: &crate::harness::settle::OutageClose,
) -> Result<(), crate::error::Rejection> {
    let crate::harness::settle::OutageClose {
        agent_id,
        attempt,
        pin_generation,
        signal,
    } = *close;
    let class = crate::harness::classify(signal);
    ProofClass::of(class).ok_or_else(invalid)?;
    let (_, pin) = turn_end_fence(
        tx,
        agent_id,
        &attempt.turn_id,
        attempt.turn_generation,
        pin_generation,
    )?;
    let account = pin.map(|pin| pin.account_key).ok_or_else(not_found)?;
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.turn_settled = true;
    }
    crate::harness::settle::clear_attempt_in_tx(tx, agent_id, |active| {
        active.intent_key == attempt.intent_key
    });
    if tx
        .get::<v1::Agent>(agent_id)
        .is_some_and(|agent| agent_state(agent) == Some(AgentState::Running))
    {
        set_agent_state(tx, agent_id, AgentState::Waiting)?;
    }
    hold_for_outage_in_tx(tx, agent_id, account, class, signal)
}

/// A refusal before acceptance, fenced on pin, claim and reservation: in one tx the exact claim is requeued, the
/// reservation released and the agent held, the turn left open; `false` (nothing written) when a fence moved.
#[doc(hidden)]
pub fn outage_rejected_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    claim: &crate::harness::session_store::OutboxClaim,
    attempt: &crate::harness::pool::TurnAttempt,
    pin_generation: u64,
    signal: &crate::harness::ProviderSignal,
) -> Result<bool, crate::error::Rejection> {
    let class = crate::harness::classify(signal);
    if ProofClass::of(class).is_none() {
        return Ok(false);
    }
    let Some(account) = tx
        .get::<v1::Pin>(agent_id)
        .filter(|pin| pin.generation == pin_generation)
        .map(|pin| pin.account_key.clone())
    else {
        return Ok(false);
    };
    let reserved = |active: &crate::state::ActiveAttempt| {
        active.intent_key == attempt.intent_key
            && active.turn_id == attempt.turn_id
            && active.turn_generation == attempt.turn_generation
            && active.phase == crate::state::AttemptPhase::Reserved
    };
    let holds_reservation = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .and_then(|meta| meta.active_attempt.as_ref())
        .is_some_and(reserved);
    // The exact claim goes back to pending with the hold, so no restart can close it as unknown.
    if !holds_reservation
        || !crate::mission::requeue_claim(tx, &claim.intent_key, claim.claim_generation)?
    {
        return Ok(false);
    }
    crate::harness::settle::clear_attempt_in_tx(tx, agent_id, reserved);
    hold_for_outage_in_tx(tx, agent_id, account, class, signal)?;
    Ok(true)
}

/// Whether the agent's pinned route is served by owner-added account sources (legacy pools keep timer holds).
fn pinned_to_managed_pool(tx: &Tx, agent_id: &str) -> Result<bool, crate::error::Rejection> {
    let Some(route) = tx
        .get::<v1::Pin>(agent_id)
        .and_then(|pin| pin.route.as_ref())
    else {
        return Ok(false);
    };
    let provider = crate::routing::accounts::provider_for_harness(&route.harness_key);
    Ok(!managed_account_ids(tx.sql, provider)?.is_empty())
}

/// A rejected quota window is fully used until it resets.
fn record_exhausted_window(tx: &mut Tx, account: &str, signal: &crate::harness::ProviderSignal) {
    use crate::harness::QuotaWindowKind;
    let window_key = match signal.quota_window {
        Some(QuotaWindowKind::FiveHour) => "five_hour",
        Some(QuotaWindowKind::Weekly) => "seven_day",
        Some(QuotaWindowKind::Burst) | None => return,
    };
    let sample = crate::harness::pool::QuotaWindowSample {
        window_key: window_key.to_owned(),
        used_fraction: 1.0,
        resets_at: signal.resets_at,
        measured_at: tx.now,
    };
    crate::routing::accounts::record_quota_windows_in_tx(tx, account, &[sample]);
}

/// Records the class's account evidence, the durable hold with its deadline, the overlay, and a new probe epoch.
/// A quota-exhausted agent on a managed pool with a known reset fails over at once when another source admits it.
fn hold_for_outage_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    account: String,
    class: ErrorClass,
    signal: &crate::harness::ProviderSignal,
) -> Result<(), crate::error::Rejection> {
    let now = now_ms(tx);
    let retry = retry_at(tx.now, signal.retry_after_ms);
    let retry_after = retry.at_ms();
    let resets_at = signal.resets_at.map(|at| at.timestamp_millis());
    match class {
        ErrorClass::TransientNetwork => mark_unhealthy(tx, &account),
        ErrorClass::ProviderOutage => {
            mark_unhealthy(tx, &account);
            mark_outage_since(tx, &account, now);
        }
        ErrorClass::MicroRateLimit => throttle_account(tx, &account, retry_after),
        ErrorClass::MacroQuotaExhausted => {
            if let Some(at) = signal.resets_at {
                cool_account(tx, &account, ts(at));
            }
            record_exhausted_window(tx, &account, signal);
            if signal.resets_at.is_some()
                && pinned_to_managed_pool(tx, agent_id)?
                && try_rollover(tx, agent_id, Some(class), "macro_quota_failover")?.is_some()
            {
                clear_overlay(tx, agent_id);
                if let Some(meta) = tx.internal().agents.get_mut(agent_id)
                    && matches!(
                        meta.hold.as_ref().map(|hold| &hold.reason),
                        Some(crate::state::HoldReason::Outage { .. })
                    )
                {
                    meta.hold = None;
                }
                if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
                    refresh_mission(tx, &mission_id);
                }
                return Ok(());
            }
        }
        ErrorClass::SessionLost | ErrorClass::FatalConfig => {}
    }
    let retry_after_until_ms = match class {
        // Out-of-range evidence is no evidence: a timer hold without a deadline waits for the Owner.
        ErrorClass::MicroRateLimit if retry == RetryAt::Absent => Some(now + RATE_LIMIT_HOLD_MS),
        _ => retry_after,
    };
    if let Some(meta) = tx.internal().agents.get_mut(agent_id)
        && !matches!(
            meta.hold.as_ref().map(|hold| &hold.reason),
            Some(crate::state::HoldReason::SettleFailed { .. })
        )
    {
        meta.agent_hold_id = crate::harness::session_store::mint_hold_id(meta);
        meta.hold = Some(crate::state::AgentHold {
            reason: crate::state::HoldReason::Outage {
                account: account.clone(),
                class: class as i32,
                retry_after_until_ms,
                resets_at,
            },
            since_ms: now,
        });
    }
    set_overlay(tx, agent_id, &crate::harness::provider_error(signal, None));
    tx.internal()
        .accounts
        .entry(account)
        .or_default()
        .probe_epoch += 1;
    if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
        refresh_mission(tx, &mission_id);
    }
    Ok(())
}

/// What one recovery proof did for an account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovery {
    /// A hold was recorded after the proof's epoch was read; nothing changed.
    Stale,
    Applied {
        resumed: Vec<String>,
        /// No resumable network-class hold remains, so the account is healthy again.
        green: bool,
    },
}

/// Releases every resumable hold on `account_key` that `proof` covers and whose persisted deadline passed,
/// each with one resume wake; `epoch` must still be the account's durable probe epoch.
#[doc(hidden)]
pub fn recover_account_in_tx(
    tx: &mut Tx,
    account_key: &str,
    proof: ProofClass,
    epoch: u64,
) -> Result<Recovery, crate::error::Rejection> {
    if account_probe_epoch(tx.state(), account_key) != epoch {
        return Ok(Recovery::Stale);
    }
    let now = now_ms(tx);
    let proven: Vec<OutageHold> = outage_holds(tx.state())
        .into_iter()
        .filter(|hold| hold.account == account_key && hold.proof == proof && hold.elapsed(now))
        .collect();
    let mut resumed = Vec::new();
    for hold in proven {
        if !hold_resumable(tx, &hold.agent_id) {
            continue;
        }
        if let Some(meta) = tx.internal().agents.get_mut(&hold.agent_id) {
            meta.hold = None;
        }
        clear_overlay(tx, &hold.agent_id);
        crate::mission::waves::enqueue_system_wake(
            tx,
            &hold.agent_id,
            &format!("outage-resumed:{}", hold.since_ms),
            outage_resume_text(&hold, proof, tx.now),
            None,
        )?;
        if let Some(mission_id) = mission_of_agent(tx.state(), &hold.agent_id) {
            refresh_mission(tx, &mission_id);
        }
        resumed.push(hold.agent_id);
    }
    if tx.get::<v1::Account>(account_key).is_some() {
        report_green(tx, account_key)?;
    }
    Ok(Recovery::Applied {
        resumed,
        green: !network_hold_remains(tx, account_key),
    })
}

/// A failed or unsupported reachability probe re-arms each network hold's backoff and records `reason_code`; `false` when stale.
#[doc(hidden)]
pub fn probe_failed_in_tx(tx: &mut Tx, account_key: &str, epoch: u64, reason_code: &str) -> bool {
    if account_probe_epoch(tx.state(), account_key) != epoch {
        return false;
    }
    for hold in outage_holds(tx.state()) {
        if hold.account == account_key && hold.proof == ProofClass::Network {
            let error = v1::ProviderError {
                class: Some(hold.class as i32),
                reason_code: reason_code.to_owned(),
                ..Default::default()
            };
            set_overlay(tx, &hold.agent_id, &error);
        }
    }
    true
}

/// The model-facing resume wake: only recorded facts, well under 4,000 bytes.
pub fn outage_resume_text(
    hold: &OutageHold,
    proof: ProofClass,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let since = chrono::DateTime::from_timestamp_millis(hold.since_ms)
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default();
    let proof = match proof {
        ProofClass::Network => "the provider endpoint answered a reachability probe",
        ProofClass::Timer => "the recorded retry deadline elapsed",
    };
    let account: String = hold.account.chars().take(128).collect();
    format!(
        "[system] Your previous turn was interrupted by {class} on account `{account}` at {since}. \
         It has recovered: {proof} at {now}. The interrupted turn's output may be incomplete. \
         Continue the task from the last step the transcript shows as completed; do not repeat actions that already succeeded.",
        class = hold.class.as_str_name(),
        now = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    )
}

pub(crate) fn policy_primary(state: &DaemonState, agent_id: &str) -> Option<v1::RouteTarget> {
    state
        .internal
        .agents
        .get(agent_id)
        .and_then(|meta| meta.policy_id.as_ref())
        .and_then(|id| state.get::<v1::FallbackPolicy>(id))
        .and_then(|policy| policy.primary.clone())
}

/// The agent policy's primary route, provided a reviewer agent may run on it.
fn failback_primary(
    state: &DaemonState,
    agent_id: &str,
) -> Result<v1::RouteTarget, crate::error::Rejection> {
    let primary = policy_primary(state, agent_id).ok_or_else(invalid)?;
    cross_family_ok(state, reviewer_author(state, agent_id).as_deref(), &primary)?;
    Ok(primary)
}

/// A failback's source pin and its primary target, resolved before anything is written.
struct PrimaryMove {
    pin: v1::Pin,
    primary: v1::RouteTarget,
    account: String,
}

impl PrimaryMove {
    /// The handoff gate for this move: `Err` when its restart cannot be enqueued now.
    fn gate(&self, tx: &Tx) -> Result<(), crate::error::Rejection> {
        use crate::handoff::{Route, Source, default_policy, gate};
        let from = Route::of_pin(&self.pin);
        let policy = default_policy(Some(from), Route::new(&self.primary, &self.account));
        gate(
            tx,
            &self.pin.agent_id,
            Some(Source::Installed(&self.pin)),
            &self.primary,
            &self.account,
            policy,
            false,
        )
    }
}

fn plan_primary(tx: &Tx, agent_id: &str) -> Result<PrimaryMove, crate::error::Rejection> {
    let pin = tx.get::<v1::Pin>(agent_id).cloned().ok_or_else(not_found)?;
    let primary = failback_primary(tx.state(), agent_id)?;
    let in_flight = InFlight::read(tx, agent_id)?;
    let account = route_accounts(tx, &in_flight, &primary, None, None)?
        .into_iter()
        .next()
        .ok_or_else(|| no_account(tx.state(), agent_id))?;
    Ok(PrimaryMove {
        pin,
        primary,
        account,
    })
}

fn move_to_primary(
    tx: &mut Tx,
    agent_id: &str,
    plan: PrimaryMove,
    reason: &str,
) -> Result<v1::Pin, crate::error::Rejection> {
    let PrimaryMove {
        pin,
        primary,
        account,
    } = plan;
    if let Some(lease) = pin.inference_slot_lease_id.clone() {
        crate::remote::enqueue_slot_release(tx, agent_id, &lease);
    }
    let next = install_pin(
        tx,
        agent_id,
        primary,
        &account,
        RouteEventKind::Failback,
        None,
        reason,
    )?;
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.route_ordinal = 0;
        meta.failback_pending = false;
    }
    Ok(next)
}

/// Records the end of `(turn_id, turn_generation)` on `pin_generation`; stale attempts or pins are rejected.
#[doc(hidden)]
pub fn turn_boundary(
    tx: &mut Tx,
    agent_id: &str,
    turn_id: &str,
    turn_generation: u64,
    pin_generation: u64,
) -> Result<Option<v1::Pin>, crate::error::Rejection> {
    let next = settle_turn_boundary(tx, agent_id, turn_id, turn_generation, pin_generation)?;
    // After any route switch, so a nudge or wake Send is fenced to the refreshed pin like an owner Send.
    crate::mission::control::on_turn_end(tx, agent_id)?;
    crate::mission::waves::on_turn_settled(tx, agent_id)?;
    Ok(next)
}

/// The fences every turn end passes: the agent's current turn on its current pin, with ownership reconciled.
fn turn_end_fence(
    tx: &Tx,
    agent_id: &str,
    turn_id: &str,
    turn_generation: u64,
    pin_generation: u64,
) -> Result<(AgentMeta, Option<v1::Pin>), crate::error::Rejection> {
    let meta = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .cloned()
        .ok_or_else(not_found)?;
    let existing_pin = tx.get::<v1::Pin>(agent_id).cloned();
    let generation = existing_pin.as_ref().map(|pin| pin.generation);
    if turn_id.is_empty()
        || meta.turn_id != turn_id
        || turn_generation == 0
        || meta.turn_generation != turn_generation
        || generation != Some(pin_generation)
    {
        return Err(issue(IssueCode::StaleTurn));
    }
    if !turn_reconciled(tx, agent_id)? {
        return Err(issue(IssueCode::OwnershipUncertain));
    }
    Ok((meta, existing_pin))
}

fn settle_turn_boundary(
    tx: &mut Tx,
    agent_id: &str,
    turn_id: &str,
    turn_generation: u64,
    pin_generation: u64,
) -> Result<Option<v1::Pin>, crate::error::Rejection> {
    let (meta, existing_pin) =
        turn_end_fence(tx, agent_id, turn_id, turn_generation, pin_generation)?;
    if !meta.turn_settled {
        if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
            meta.turn_settled = true;
        }
        if let Some(pin) = &existing_pin
            && let Some(account) = tx.internal().accounts.get_mut(&pin.account_key)
        {
            aimd_grow(account);
        }
    }
    let approved = parked_decision(tx, agent_id) == Some(true);
    let pending_route = tx
        .internal()
        .agents
        .get_mut(agent_id)
        .and_then(|meta| meta.pending_route.take());
    if let Some(pending) = pending_route {
        let dispatch = awaits_dispatch_approval(&pending);
        // The owner approved it: a refusal now keeps it for the next retry.
        let parked = dispatch || approved;
        if !dispatch && pending.requested_generation != pin_generation {
            settle_pending_route_rejected(
                tx,
                agent_id,
                pending,
                IssueCode::RevisionConflict,
                pin_generation,
                existing_pin.as_ref().and_then(|pin| pin.r#ref.clone()),
            )?;
        } else {
            let exec_env = tx
                .get::<v1::Agent>(agent_id)
                .map(|agent| agent.execution_environment_id.clone())
                .filter(|env| !env.is_empty())
                .unwrap_or_else(|| tx.env.to_owned());
            let mut blocked_on = None;
            let resolved = v1::RouteTarget::decode(pending.route_bytes.as_slice())
                .ok()
                .filter(|route| !route.model_key.is_empty())
                .and_then(|target_route| {
                    let mode = validate_route(&target_route, &exec_env).ok()?;
                    let account_key = resolve_route_account(
                        tx,
                        agent_id,
                        &target_route,
                        pending.account_key.as_deref(),
                    )
                    .map_err(|rejection| blocked_on = rejection.issue().blockers.clone())
                    .ok()?;
                    Some((target_route, mode, account_key))
                });
            if let Some((target_route, mode, account_key)) = resolved {
                if let Some(pin) = existing_pin
                    .as_ref()
                    .filter(|pin| crate::handoff::keeps_pin(pin, &target_route, &account_key))
                {
                    let mission_id = mission_of_agent(tx.state(), agent_id).unwrap_or_default();
                    let role_key = tx
                        .get::<v1::Agent>(agent_id)
                        .map(|agent| agent.role_key.clone())
                        .unwrap_or_default();
                    let standard_primary =
                        resolve_policy(tx.state(), &mission_id, &role_key, &target_route.pool_key)
                            .and_then(|policy| policy.primary)
                            .map(|route| route.model_key);
                    match evaluate_dispatch_governance(
                        tx,
                        DispatchKind::SetAgentRoute,
                        &mission_id,
                        agent_id,
                        &role_key,
                        &target_route,
                        &account_key,
                        ChainEntry::Standard,
                        standard_primary.as_deref(),
                        true,
                    )? {
                        GovernanceDecision::Admit { .. } => {
                            settle_pending_route_completed(tx, agent_id, pending, pin)?;
                            return Ok(None);
                        }
                        GovernanceDecision::Reject(_) if parked => {
                            keep_parked(tx, agent_id, pending)?;
                            return Ok(None);
                        }
                        GovernanceDecision::Reject(_) => {
                            settle_pending_route_blocked(
                                tx,
                                agent_id,
                                pending,
                                IssueCode::GateBlocked,
                                pin_generation,
                                pin.r#ref.clone(),
                                None,
                            )?;
                            return Ok(None);
                        }
                        GovernanceDecision::NeedsOwnerApproval {
                            approval_id, tuple, ..
                        } => {
                            let mut parked = pending;
                            parked.account_key = Some(account_key.clone());
                            if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
                                meta.pending_route = Some(parked);
                            }
                            emit_model_approval_request(
                                tx,
                                agent_id,
                                &mission_id,
                                &role_key,
                                &approval_id,
                                &tuple,
                                standard_primary.as_deref().unwrap_or_default(),
                            );
                            set_agent_state(tx, agent_id, AgentState::NeedsYou)?;
                            refresh_mission(tx, &mission_id);
                            return Ok(None);
                        }
                    }
                }
                let context_policy =
                    ContextPolicy::try_from(pending.context_policy).unwrap_or(ContextPolicy::Keep);
                if crate::handoff::gate(
                    tx,
                    agent_id,
                    existing_pin.as_ref().map(crate::handoff::Source::Installed),
                    &target_route,
                    &account_key,
                    context_policy,
                    false,
                )
                .is_err()
                {
                    // The restart this switch needs cannot be enqueued now; the pending switch commits at a later settlement.
                    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
                        meta.pending_route = Some(pending);
                    }
                    return Ok(None);
                }
                let mission_id = mission_of_agent(tx.state(), agent_id).unwrap_or_default();
                let role_key = tx
                    .get::<v1::Agent>(agent_id)
                    .map(|agent| agent.role_key.clone())
                    .unwrap_or_default();
                let standard_primary =
                    resolve_policy(tx.state(), &mission_id, &role_key, &target_route.pool_key)
                        .and_then(|policy| policy.primary)
                        .map(|route| route.model_key);
                match evaluate_dispatch_governance(
                    tx,
                    DispatchKind::SetAgentRoute,
                    &mission_id,
                    agent_id,
                    &role_key,
                    &target_route,
                    &account_key,
                    ChainEntry::Standard,
                    standard_primary.as_deref(),
                    existing_pin.is_some(),
                )? {
                    GovernanceDecision::Admit { .. } => {}
                    GovernanceDecision::Reject(_) if parked => {
                        keep_parked(tx, agent_id, pending)?;
                        return Ok(None);
                    }
                    GovernanceDecision::Reject(_) => {
                        settle_pending_route_blocked(
                            tx,
                            agent_id,
                            pending,
                            IssueCode::GateBlocked,
                            pin_generation,
                            existing_pin.as_ref().and_then(|pin| pin.r#ref.clone()),
                            None,
                        )?;
                        return Ok(None);
                    }
                    GovernanceDecision::NeedsOwnerApproval {
                        approval_id, tuple, ..
                    } => {
                        let mut parked = pending;
                        parked.account_key = Some(account_key);
                        if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
                            meta.pending_route = Some(parked);
                        }
                        emit_model_approval_request(
                            tx,
                            agent_id,
                            &mission_id,
                            &role_key,
                            &approval_id,
                            &tuple,
                            standard_primary.as_deref().unwrap_or_default(),
                        );
                        set_agent_state(tx, agent_id, AgentState::NeedsYou)?;
                        refresh_mission(tx, &mission_id);
                        return Ok(None);
                    }
                }
                let next = apply_manual_route_switch(
                    tx,
                    agent_id,
                    target_route,
                    &account_key,
                    context_policy,
                    mode,
                    existing_pin.as_ref(),
                    "manual_switch_next_turn",
                )?;
                settle_pending_route_completed(tx, agent_id, pending, &next)?;
                return Ok(Some(next));
            }
            if parked {
                keep_parked(tx, agent_id, pending)?;
                return Ok(None);
            }
            settle_pending_route_blocked(
                tx,
                agent_id,
                pending,
                IssueCode::GateBlocked,
                pin_generation,
                existing_pin.as_ref().and_then(|pin| pin.r#ref.clone()),
                blocked_on,
            )?;
        }
    }
    if !meta.failback_pending {
        return Ok(None);
    }
    let primary = policy_primary(tx.state(), agent_id);
    let author = reviewer_author(tx.state(), agent_id);
    if primary.is_some_and(|route| cross_family_ok(tx.state(), author.as_deref(), &route).is_err())
    {
        // A reviewer never fails back onto its author's family; it stays on the cross-family fallback.
        if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
            meta.failback_pending = false;
        }
        return Ok(None);
    }
    let plan = plan_primary(tx, agent_id)?;
    if plan.gate(tx).is_err() {
        // The restart cannot be enqueued now; `failback_pending` stays for the next settlement.
        return Ok(None);
    }
    move_to_primary(tx, agent_id, plan, "failback_next_turn").map(Some)
}

#[doc(hidden)]
pub fn failback(tx: &mut Tx, request: &v1::FailbackRequest) -> Decision {
    let agent_id = required(target(&request.meta)?.entity_id.as_ref())?;
    let pin = tx
        .get::<v1::Pin>(&agent_id)
        .cloned()
        .ok_or_else(not_found)?;
    if pin.generation != request.pin_generation {
        return Err(revision_conflict(pin.generation));
    }
    if !turn_safe(tx, &agent_id)? {
        return Err(issue(IssueCode::OwnershipUncertain));
    }
    let plan = plan_primary(tx, &agent_id)?;
    plan.gate(tx)?;
    let next = move_to_primary(tx, &agent_id, plan, "failback_manual")?;
    if let Some(policy_id) = tx
        .internal_ref()
        .agents
        .get(&agent_id)
        .and_then(|meta| meta.policy_id.clone())
    {
        tx.internal().policy_active_ordinal.insert(policy_id, 0);
    }
    Ok(Accepted::completed(next.generation, next.r#ref))
}

#[doc(hidden)]
pub fn advance_congestion_window(
    tx: &mut Tx,
    account_key: &str,
) -> Result<u32, crate::error::Rejection> {
    let meta = tx
        .internal()
        .accounts
        .get_mut(account_key)
        .ok_or_else(not_found)?;
    aimd_grow(meta);
    Ok(meta.aimd_window)
}

#[doc(hidden)]
pub fn connect_account(tx: &mut Tx, request: &v1::ConnectAccountRequest) -> Decision {
    let profile = request.host_profile_ref.clone().ok_or_else(invalid)?;
    let harness_key = profile.kind.clone();
    let account_key = profile.id.clone();
    if harness_key.is_empty() || account_key.is_empty() {
        return Err(invalid());
    }
    let mut harness = tx
        .get::<v1::Harness>(&harness_key)
        .cloned()
        .ok_or_else(not_found)?;
    let requested_pool = target(&request.meta)?
        .entity_id
        .clone()
        .filter(|pool| !pool.is_empty());
    let pool_key = requested_pool
        .clone()
        .unwrap_or_else(|| format!("{harness_key}-default"));
    if let Some(pool) = tx.get::<v1::Pool>(&pool_key)
        && pool.harness_key != harness_key
    {
        return Err(invalid());
    }
    let entity = account_key;
    let mut account = match tx.get::<v1::Account>(&entity).cloned() {
        Some(existing) => {
            if existing.harness_key != harness_key {
                return Err(invalid());
            }
            if let Some(req_pool) = requested_pool.as_deref()
                && tx
                    .internal_ref()
                    .accounts
                    .get(&entity)
                    .is_some_and(|meta| !meta.pool_key.is_empty() && meta.pool_key != req_pool)
            {
                return Err(invalid());
            }
            let status = account_status(&existing);
            if !matches!(
                status,
                Some(Status::AccountStatusDisconnected | Status::AccountStatusActive)
            ) {
                return Err(issue(IssueCode::GateBlocked));
            }
            if let Some(meta) = tx.internal().accounts.get_mut(&entity) {
                meta.outage_since_ms = None;
                meta.retry_after_until_ms = None;
            }
            existing
        }
        None => {
            harness.account_count += 1;
            bump(&mut harness.r#ref);
            tx.put(harness);
            let mut pool = tx
                .get::<v1::Pool>(&pool_key)
                .cloned()
                .unwrap_or_else(|| v1::Pool {
                    r#ref: Some(tx.make_ref("pools", &pool_key, 0)),
                    pool_key: pool_key.clone(),
                    harness_key: harness_key.clone(),
                    label: pool_key.clone(),
                    account_count: 0,
                });
            pool.account_count += 1;
            bump(&mut pool.r#ref);
            tx.put(pool);
            let endpoint = tx.internal_ref().route_endpoints.get(&entity).cloned();
            tx.internal().accounts.insert(
                entity.clone(),
                AccountMeta {
                    pool_key: pool_key.clone(),
                    aimd_window: DEFAULT_ACCOUNT_CAPACITY,
                    aimd_capacity: DEFAULT_ACCOUNT_CAPACITY,
                    endpoint,
                    ..Default::default()
                },
            );
            v1::Account {
                r#ref: Some(tx.make_ref("accounts", &entity, 0)),
                harness_key: harness_key.clone(),
                label: entity.clone(),
                ..Default::default()
            }
        }
    };
    account.status = Some(Status::AccountStatusActive as i32);
    account.pending_status = None;
    account.health = Some(AccountHealth::Unknown as i32);
    account.measured_at = None;
    let rev = bump(&mut account.r#ref);
    let result = account.r#ref.clone();
    tx.put(account);
    let endpoint = tx
        .internal_ref()
        .accounts
        .get(&entity)
        .and_then(|meta| meta.endpoint.clone());
    crate::routing::governance::ensure_legacy_account_source(
        tx.sql,
        tx.state(),
        &entity,
        now_ms(tx),
    )
    .map_err(crate::mcp::tools::spawn::governance_rejection)?;
    if let Some(endpoint) = endpoint
        && !crate::routing::accounts::endpoint::is_owner_added(tx.sql, &entity)?
    {
        let update_failed = |error: rusqlite::Error| {
            tracing::error!(%error, "connect_account account source update failed");
            issue(IssueCode::Unsupported)
        };
        let new_secret = crate::routing::governance::endpoint_secret_ref(&endpoint.secret);
        let old = tx
            .sql
            .prepare_cached(
                "SELECT source_kind, base_url, secret_ref FROM account_sources WHERE account_id = ?1",
            )
            .and_then(|mut statement| {
                statement
                    .query_row(params![entity], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    })
                    .optional()
            })
            .map_err(|error| {
                tracing::error!(%error, "connect_account account source read failed");
                issue(IssueCode::Unsupported)
            })?;
        if let Some((old_kind, old_base_url, old_secret_ref)) = old
            && (old_base_url.as_deref() != Some(endpoint.url.as_str())
                || old_secret_ref != new_secret)
        {
            if old_kind == "local" {
                tx.sql
                    .prepare_cached(
                        "UPDATE account_sources
                         SET source_kind = 'custom', refresh_owner = 'none', home_path = NULL,
                             home_dev = NULL, home_ino = NULL, home_chain_pins = NULL,
                             base_url = ?2, secret_ref = ?3,
                             generation = generation + 1, updated_at_ms = ?4
                         WHERE account_id = ?1",
                    )
                    .and_then(|mut statement| {
                        statement.execute(params![entity, endpoint.url, new_secret, now_ms(tx)])
                    })
                    .map_err(update_failed)?;
            } else {
                tx.sql
                    .prepare_cached(
                        "UPDATE account_sources
                         SET base_url = ?2, secret_ref = ?3,
                             generation = generation + 1, updated_at_ms = ?4
                         WHERE account_id = ?1",
                    )
                    .and_then(|mut statement| {
                        statement.execute(params![entity, endpoint.url, new_secret, now_ms(tx)])
                    })
                    .map_err(update_failed)?;
            }
        }
    }
    blockers::retry_on_account(tx, &entity)?;
    Ok(Accepted::completed(rev, result))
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

fn ensure_pins_turn_safe(tx: &Tx, pins: &[String]) -> Result<(), crate::error::Rejection> {
    let mut uncertain = 0u64;
    let mut first_uncertain = None;
    for agent_id in pins {
        if !turn_safe(tx, agent_id)? {
            uncertain += 1;
            if first_uncertain.is_none() {
                first_uncertain = tx.get::<v1::Agent>(agent_id).and_then(|a| a.r#ref.clone());
            }
        }
    }
    if uncertain > 0 {
        let mut rejection = issue(IssueCode::OwnershipUncertain).with_count(uncertain);
        if let Some(winner) = first_uncertain {
            rejection = rejection.with_winner(winner);
        }
        return Err(rejection);
    }
    Ok(())
}

fn force_migrate_pins(
    tx: &mut Tx,
    pins: Vec<String>,
    reason: &str,
) -> Result<(), crate::error::Rejection> {
    for agent_id in pins {
        if rollover(tx, &agent_id, None, reason)
            .ok()
            .flatten()
            .is_none()
        {
            set_agent_state(tx, &agent_id, AgentState::Stopped)?;
            release_pin(tx, &agent_id, RouteEventKind::Stopped, reason)?;
        }
        if let Some(mission_id) = mission_of_agent(tx.state(), &agent_id) {
            refresh_mission(tx, &mission_id);
        }
    }
    Ok(())
}

#[doc(hidden)]
pub fn set_account_status(tx: &mut Tx, request: &v1::SetAccountStatusRequest) -> Decision {
    let wanted: Status = enum_field("status", request.status)?;
    let drain: AccountDrainPolicy = enum_field("drain_policy", request.drain_policy)?;
    let entity = request.account_id.clone();
    let mut account = tx
        .get::<v1::Account>(&entity)
        .cloned()
        .filter(|account| account.harness_key == request.harness_id)
        .ok_or_else(not_found)?;
    let current = account_status(&account).ok_or_else(invalid)?;
    let pins: Vec<String> = tx
        .rows::<v1::Pin>()
        .values()
        .filter(|pin| pin.account_key == entity)
        .map(|pin| pin.agent_id.clone())
        .collect();
    let healthy = account_health_admits(&account);
    match (current, wanted) {
        (Status::AccountStatusDisconnected, _) => return Err(issue(IssueCode::GateBlocked)),
        (
            Status::AccountStatusActive
            | Status::AccountStatusCooldown
            | Status::AccountStatusDraining,
            Status::AccountStatusDraining,
        ) => match drain {
            AccountDrainPolicy::AccountDrainKeepPins => {
                if current == Status::AccountStatusDraining {
                    return Err(issue(IssueCode::GateBlocked));
                }
                account.status = Some(Status::AccountStatusDraining as i32);
                account.pending_status = None;
            }
            AccountDrainPolicy::AccountDrainForceMigratePins => {
                ensure_pins_turn_safe(tx, &pins)?;
                account.status = Some(Status::AccountStatusDraining as i32);
                account.pending_status = None;
                let rev = bump(&mut account.r#ref);
                let result = account.r#ref.clone();
                tx.put(account);
                let reason = format!("force_drain:{}", tx.request_id.unwrap_or_default());
                force_migrate_pins(tx, pins, &reason)?;
                return Ok(Accepted::completed(rev, result));
            }
        },
        (
            Status::AccountStatusDraining | Status::AccountStatusDisabled,
            Status::AccountStatusActive,
        ) => {
            if !healthy {
                return Err(issue(IssueCode::GateBlocked));
            }
            account.status = Some(Status::AccountStatusActive as i32);
            account.pending_status = None;
        }
        (_, Status::AccountStatusDisabled) => {
            let reservations = in_flight_reservations(tx, &entity);
            if !pins.is_empty() || reservations > 0 {
                return Err(
                    issue(IssueCode::GateBlocked).with_count(pins.len() as u64 + reservations)
                );
            }
            account.status = Some(Status::AccountStatusDisabled as i32);
            account.pending_status = None;
        }
        (_, Status::AccountStatusDisconnected) => match drain {
            AccountDrainPolicy::AccountDrainKeepPins => {
                if pins.is_empty() && in_flight_reservations(tx, &entity) == 0 {
                    account.status = Some(Status::AccountStatusDisconnected as i32);
                    account.pending_status = None;
                } else {
                    account.status = Some(Status::AccountStatusDraining as i32);
                    account.pending_status = Some(Status::AccountStatusDisconnected as i32);
                }
            }
            AccountDrainPolicy::AccountDrainForceMigratePins => {
                ensure_pins_turn_safe(tx, &pins)?;
                account.status = Some(Status::AccountStatusDraining as i32);
                account.pending_status = Some(Status::AccountStatusDisconnected as i32);
                let rev = bump(&mut account.r#ref);
                tx.put(account);
                let reason = format!("force_disconnect:{}", tx.request_id.unwrap_or_default());
                force_migrate_pins(tx, pins, &reason)?;
                complete_pending_disconnect(tx, &entity)?;
                let final_rev = tx
                    .get::<v1::Account>(&entity)
                    .map(|a| revision(&a.r#ref))
                    .unwrap_or(rev);
                let result = tx.get::<v1::Account>(&entity).and_then(|a| a.r#ref.clone());
                return Ok(Accepted::completed(final_rev, result));
            }
        },
        (_, Status::AccountStatusCooldown) | (_, _) => return Err(issue(IssueCode::GateBlocked)),
    }
    let rev = bump(&mut account.r#ref);
    let result = account.r#ref.clone();
    tx.put(account);
    if wanted == Status::AccountStatusActive {
        blockers::retry_on_account(tx, &entity)?;
    }
    Ok(Accepted::completed(rev, result))
}

fn batch_unresolved(tx: &Tx, recovery_id: &str) -> (u64, u64) {
    let prefix = format!("{recovery_id}/");
    let (mut total, mut unresolved) = (0, 0);
    for (_, lead) in tx
        .rows::<v1::RecoveryLeadEntry>()
        .range(prefix.clone()..)
        .take_while(|(key, _)| key.starts_with(&prefix))
    {
        total += 1;
        if lead.unresolved {
            unresolved += 1;
        }
    }
    (total, unresolved)
}

fn touch_batch(tx: &mut Tx, recovery_id: &str) {
    let (total, unresolved) = batch_unresolved(tx, recovery_id);
    let mut batch = tx
        .get::<v1::RecoveryBatch>(recovery_id)
        .cloned()
        .unwrap_or_else(|| v1::RecoveryBatch {
            recovery_id: recovery_id.to_owned(),
            created_at: Some(ts(tx.now)),
            ..Default::default()
        });
    batch.revision += 1;
    batch.total_leads = total;
    batch.unresolved_count = unresolved;
    tx.put(batch);
}

/// Retry budget exhausted: checkpoint-stop the leads as recovery-paused and publish their batch.
#[doc(hidden)]
pub fn recovery_pause(
    tx: &mut Tx,
    recovery_id: &str,
    lead_ids: &[String],
) -> Result<v1::RecoveryBatch, crate::error::Rejection> {
    if lead_ids.is_empty() {
        return Err(invalid());
    }
    for lead_id in lead_ids {
        if tx.get::<v1::Agent>(lead_id).is_none() {
            return Err(not_found());
        }
        set_agent_state(tx, lead_id, AgentState::Stopped)?;
        if let Some(meta) = tx.internal().agents.get_mut(lead_id) {
            meta.recovery_paused = true;
        }
        tx.put(v1::RecoveryLeadEntry {
            recovery_id: recovery_id.to_owned(),
            lead_id: lead_id.clone(),
            unresolved: true,
            last_outcome: None,
        });
        touch_batch(tx, recovery_id);
        if let Some(mission_id) = mission_of_agent(tx.state(), lead_id) {
            refresh_mission(tx, &mission_id);
        }
    }
    tx.get::<v1::RecoveryBatch>(recovery_id)
        .cloned()
        .ok_or_else(not_found)
}

fn outcome(
    lead_id: &str,
    status: RecoveryOutcomeStatus,
    class: Option<ErrorClass>,
    detail: &str,
) -> v1::RecoveryLeadOutcome {
    v1::RecoveryLeadOutcome {
        lead_id: lead_id.to_owned(),
        status: Some(status as i32),
        error_class: class.map(|c| c as i32),
        detail: detail.chars().take(256).collect(),
    }
}

fn decide_lead(tx: &mut Tx, recovery_id: &str, lead_id: &str) -> v1::RecoveryLeadOutcome {
    use RecoveryOutcomeStatus as S;
    let key = format!("{recovery_id}/{lead_id}");
    let Some(entry) = tx.get::<v1::RecoveryLeadEntry>(&key).cloned() else {
        return outcome(
            lead_id,
            S::RecoveryOutcomeSkipped,
            None,
            "not a member of this recovery batch",
        );
    };
    if !entry.unresolved {
        return outcome(lead_id, S::RecoveryOutcomeSkipped, None, "already resumed");
    }
    let Some(agent) = tx.get::<v1::Agent>(lead_id).cloned() else {
        return outcome(lead_id, S::RecoveryOutcomeSkipped, None, "superseded");
    };
    let meta = tx
        .internal_ref()
        .agents
        .get(lead_id)
        .cloned()
        .unwrap_or_default();
    let result = if meta.explicit_stop
        || !meta.recovery_paused
        || agent_state(&agent) != Some(AgentState::Stopped)
    {
        if meta.explicit_stop {
            outcome(
                lead_id,
                S::RecoveryOutcomeStillPaused,
                None,
                "explicit stop requires its own resume",
            )
        } else {
            outcome(
                lead_id,
                S::RecoveryOutcomeSkipped,
                None,
                "no longer recovery-paused",
            )
        }
    } else if tx
        .get::<v1::Mission>(&meta.mission_id)
        .is_some_and(|mission| pause_phase(mission) != v1::PausePhase::Live)
    {
        outcome(
            lead_id,
            S::RecoveryOutcomeStillPaused,
            None,
            "Pause Tree is in effect",
        )
    } else {
        let blocked = tx.get::<v1::Pin>(lead_id).and_then(|pin| {
            let account = tx.get::<v1::Account>(&pin.account_key)?;
            match (account_status(account), account_health(account)) {
                (Some(Status::AccountStatusCooldown), _) => Some(ErrorClass::MacroQuotaExhausted),
                (_, Some(AccountHealth::Unhealthy)) => Some(ErrorClass::ProviderOutage),
                _ => None,
            }
        });
        match blocked {
            Some(class) => outcome(
                lead_id,
                S::RecoveryOutcomeFailedRetryable,
                Some(class),
                "pinned account is not healthy yet",
            ),
            None if set_agent_state(tx, lead_id, AgentState::Running).is_err() => outcome(
                lead_id,
                S::RecoveryOutcomeFailedRetryable,
                None,
                "agent state write rejected",
            ),
            None => {
                continue_turn(tx, lead_id);
                if let Some(meta) = tx.internal().agents.get_mut(lead_id) {
                    meta.recovery_paused = false;
                }
                tx.enqueue(
                    format!("resume:{recovery_id}:{lead_id}"),
                    "resume",
                    ("agents", lead_id),
                    Vec::new(),
                );
                if !meta.mission_id.is_empty() {
                    refresh_mission(tx, &meta.mission_id);
                }
                outcome(
                    lead_id,
                    S::RecoveryOutcomeResumed,
                    None,
                    "continuation committed",
                )
            }
        }
    };
    let resumed = result.status == Some(S::RecoveryOutcomeResumed as i32);
    tx.put(v1::RecoveryLeadEntry {
        recovery_id: recovery_id.to_owned(),
        lead_id: lead_id.to_owned(),
        unresolved: entry.unresolved && !resumed,
        last_outcome: Some(result.clone()),
    });
    touch_batch(tx, recovery_id);
    result
}

/// Durable `ResumeAll`: one attempt per `(recovery_id, idempotency_key)`; identical retries read the
/// saved outcomes without dispatch, a changed selection under the same key conflicts.
#[doc(hidden)]
pub fn resume_all(
    tx: &mut Tx,
    actor: &str,
    request: &v1::ResumeAllRequest,
) -> Result<Vec<v1::RecoveryLeadOutcome>, crate::error::Rejection> {
    akort_proto::parse_request_id("idempotency_key", &request.idempotency_key)
        .map_err(|_| invalid())?;
    if request.lead_ids.is_empty() || request.lead_ids.len() > MAX_RESUME_SELECTION {
        return Err(invalid());
    }
    let mut seen = std::collections::BTreeSet::new();
    if !request
        .lead_ids
        .iter()
        .all(|id| !id.is_empty() && seen.insert(id.as_str()))
    {
        return Err(invalid());
    }
    let selection = serde_json::to_string(&request.lead_ids).map_err(|_| invalid())?;
    let digest = digest_hex(&[selection.as_bytes()]);
    let saved: Option<(String, String)> = tx
        .sql
        .query_row(
            "SELECT actor, selection_digest FROM recovery_attempts WHERE recovery_id = ?1 AND idempotency_key = ?2",
            params![request.recovery_id, request.idempotency_key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if let Some((saved_actor, saved_digest)) = saved {
        if saved_actor != actor || saved_digest != digest {
            return Err(issue(IssueCode::IdempotencyConflict));
        }
        return load_outcomes(tx.sql, &request.recovery_id, &request.idempotency_key)
            .map_err(|_| issue(IssueCode::Unsupported));
    }
    if tx.get::<v1::RecoveryBatch>(&request.recovery_id).is_none() {
        return Err(not_found());
    }
    let mut outcomes = Vec::with_capacity(request.lead_ids.len());
    for lead_id in &request.lead_ids {
        outcomes.push(decide_lead(tx, &request.recovery_id, lead_id));
    }
    let remaining = tx
        .get::<v1::RecoveryBatch>(&request.recovery_id)
        .map(|batch| batch.unresolved_count)
        .unwrap_or_default();
    let cursor = tx.next_cursor as i64;
    let store = || -> Result<(), rusqlite::Error> {
        tx.sql.execute(
            "INSERT INTO recovery_attempts (recovery_id, idempotency_key, actor, selection_digest, selection, remaining_unresolved, outcome_count, committed_cursor)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                request.recovery_id,
                request.idempotency_key,
                actor,
                digest,
                selection,
                remaining as i64,
                outcomes.len() as i64,
                cursor
            ],
        )?;
        for (ordinal, outcome) in outcomes.iter().enumerate() {
            tx.sql.execute(
                "INSERT INTO recovery_outcomes (recovery_id, idempotency_key, ordinal, lead_id, body) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    request.recovery_id,
                    request.idempotency_key,
                    ordinal as i64,
                    outcome.lead_id,
                    prost::Message::encode_to_vec(outcome)
                ],
            )?;
        }
        Ok(())
    };
    store().map_err(|_| issue(IssueCode::Unsupported))?;
    Ok(outcomes)
}

#[doc(hidden)]
pub fn load_outcomes(
    conn: &rusqlite::Connection,
    recovery_id: &str,
    key: &str,
) -> Result<Vec<v1::RecoveryLeadOutcome>, crate::error::DaemonError> {
    let mut stmt = conn.prepare(
        "SELECT body FROM recovery_outcomes WHERE recovery_id = ?1 AND idempotency_key = ?2 ORDER BY ordinal",
    )?;
    let mut rows = stmt.query(params![recovery_id, key])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let body: Vec<u8> = row.get(0)?;
        out.push(<v1::RecoveryLeadOutcome as prost::Message>::decode(
            body.as_slice(),
        )?);
    }
    Ok(out)
}

#[doc(hidden)]
pub fn load_attempt_remaining(
    conn: &rusqlite::Connection,
    recovery_id: &str,
    key: &str,
) -> Result<Option<u64>, crate::error::DaemonError> {
    let remaining: Option<i64> = conn
        .query_row(
            "SELECT remaining_unresolved FROM recovery_attempts WHERE recovery_id = ?1 AND idempotency_key = ?2",
            params![recovery_id, key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(remaining.map(|r| r as u64))
}

pub(crate) mod initial_route;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;

#[cfg(test)]
mod tests;
