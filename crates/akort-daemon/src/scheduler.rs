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
use crate::clock::{digest_hex, from_ts, ts};
use crate::error::{invalid, issue, not_found, revision_conflict};
use crate::harness::ROLE_CONFIG_META_PREFIX;
use crate::mcp::catalog::SLICE_CAP_MAX_FILES;
use crate::mcp::tools::spawn::{
    admit_route_ref, advertised_pools_for_spawn, governance_rejection, reject_reason_rejection,
};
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

pub const DEFAULT_ACCOUNT_CAPACITY: u32 = 8;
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
    meta.launches_in_window = 0;
}

pub fn aimd_grow(meta: &mut AccountMeta) {
    meta.aimd_window = (meta.aimd_window + 1).min(meta.aimd_capacity.max(1));
    meta.launches_in_window = 0;
}

pub fn aimd_admits(meta: &AccountMeta, now_ms: i64) -> bool {
    let retry_clear = meta
        .retry_after_until_ms
        .is_none_or(|until| now_ms >= until);
    retry_clear && meta.launches_in_window < meta.aimd_window.max(1)
}

fn now_ms(tx: &Tx) -> i64 {
    tx.now.timestamp_millis()
}

fn account_health_admits(account: &v1::Account) -> bool {
    matches!(
        account_health(account),
        Some(AccountHealth::Healthy | AccountHealth::Unknown)
    )
}

fn account_health_rank(account: &v1::Account) -> u8 {
    match account_health(account) {
        Some(AccountHealth::Healthy) => 0,
        Some(AccountHealth::Unknown) => 1,
        _ => 2,
    }
}

/// Only ACTIVE accounts with healthy or unverified health admit new pins, subject to AIMD and slot capacity.
pub fn account_admits(state: &DaemonState, account_key: &str, now_ms: i64) -> bool {
    let Some(account) = state.get::<v1::Account>(account_key) else {
        return false;
    };
    if account_status(account) != Some(Status::AccountStatusActive)
        || !account_health_admits(account)
    {
        return false;
    }
    if let (Some(used), Some(total)) = (account.slots_used, account.slots_total)
        && used >= total
    {
        return false;
    }
    state
        .internal
        .accounts
        .get(account_key)
        .is_none_or(|meta| aimd_admits(meta, now_ms))
}

/// An already-pinned account keeps dispatching unless inactive, unhealthy, or in retry backoff.
pub fn account_dispatch_eligible(state: &DaemonState, account_key: &str, now_ms: i64) -> bool {
    let Some(account) = state.get::<v1::Account>(account_key) else {
        return false;
    };
    if account_status(account) != Some(Status::AccountStatusActive)
        || !account_health_admits(account)
    {
        return false;
    }
    state.internal.accounts.get(account_key).is_none_or(|meta| {
        meta.retry_after_until_ms
            .is_none_or(|until| now_ms >= until)
    })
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
pub fn ranked_accounts(state: &DaemonState, pool_key: &str, now_ms: i64) -> Vec<String> {
    let mut eligible: Vec<(String, u8, f64, usize)> = state
        .internal
        .accounts
        .iter()
        .filter(|(key, meta)| meta.pool_key == pool_key && account_admits(state, key, now_ms))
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

/// The state dir of a disk-backed writer: `akortd.sqlite3` sits directly in it.
fn tx_state_dir<'t>(tx: &'t Tx) -> Option<&'t std::path::Path> {
    tx.sql
        .path()
        .filter(|path| !path.is_empty())
        .and_then(|path| std::path::Path::new(path).parent())
}

fn pool_error(error: crate::routing::accounts::AccountError) -> crate::error::Rejection {
    tracing::warn!(%error, "account pool read failed during routing");
    invalid()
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

/// Admitting accounts of `route`'s pool in dispatch order. With owner-added sources for its provider, eligible
/// sources come first in `account_sources` pick order (F503-verified, CLIProxy cooldowns skipped), then legacy accounts.
fn route_accounts(
    tx: &Tx,
    route: &v1::RouteTarget,
    leaving: Option<&str>,
    agent_id: Option<&str>,
) -> Result<Vec<String>, crate::error::Rejection> {
    use crate::routing::accounts::{self, AccountError, PoolDecision};
    let now = now_ms(tx);
    let ranked = ranked_accounts(tx.state(), &route.pool_key, now);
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
            && account_admits(tx.state(), &source.account_id, now)
            && !state_dir
                .is_some_and(|dir| accounts::is_source_in_cliproxy_cooldown(dir, source, now_secs))
            && state_dir
                .is_none_or(|dir| accounts::verify_fresh_launch(tx.sql, dir, source).is_ok());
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
                    (Some(dir), Some(agent)) => accounts::verify_failover_launch(
                        tx.sql,
                        dir,
                        agent,
                        &route.harness_key,
                        fresh,
                    )
                    .is_ok(),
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
        .rows::<v1::TranscriptItem>()
        .values()
        .filter(|item| item.thread_id == agent.thread_id)
        .map(|item| item.ordinal)
        .max()
        .unwrap_or(0);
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
    };
    tx.put(item);
    Ok(())
}

/// Installs the agent's single active pin at a freshly allocated generation, debiting one launch from the account window.
/// The only allocator: a generation is never reused, even after its pin was released.
pub(crate) fn install_pin(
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
    if let Some(meta) = tx.internal().accounts.get_mut(account_key) {
        meta.launches_in_window += 1;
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
fn cross_family_route_recovered(state: &DaemonState, agent_id: &str, now_ms: i64) -> bool {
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
                && !ranked_accounts(state, &route.pool_key, now_ms).is_empty()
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
            if !route_accounts(tx, target_route, None, None)?
                .iter()
                .any(|admitted| admitted == key)
            {
                return Err(no_account(tx.state(), agent_id));
            }
            Ok(key.to_owned())
        }
        None => route_accounts(tx, target_route, None, None)?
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

fn resolve_pending_route_device(
    tx: &Tx,
    pending: &PendingRouteSwitch,
) -> Result<Option<String>, crate::error::Rejection> {
    if pending.command_id.is_empty() || pending.actor.is_empty() {
        return Ok(None);
    }
    if !pending.device_id.is_empty() {
        return Ok(Some(pending.device_id.clone()));
    }
    tx.resolve_legacy_receipt_device(&pending.actor, &pending.command_id)
        .map_err(|_| issue(IssueCode::Unsupported))
}

fn settle_pending_route_completed(
    tx: &mut Tx,
    agent_id: &str,
    pending: PendingRouteSwitch,
    next: &v1::Pin,
) -> Result<(), crate::error::Rejection> {
    let Some(device_id) = resolve_pending_route_device(tx, &pending)? else {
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
    let Some(device_id) = resolve_pending_route_device(tx, &pending)? else {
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

pub(crate) fn pin_initial_route(
    tx: &mut Tx,
    agent_id: &str,
    route: &v1::RouteTarget,
) -> Result<v1::Pin, crate::error::Rejection> {
    let exec_env = tx
        .get::<v1::Agent>(agent_id)
        .map(|agent| agent.execution_environment_id.clone())
        .filter(|env| !env.is_empty())
        .unwrap_or_else(|| tx.env.to_owned());
    if route.model_key.is_empty() {
        return Err(invalid());
    }
    let mode = validate_route(route, &exec_env)?;
    let account_key = resolve_route_account(tx, agent_id, route, None)?;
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

pub(crate) fn set_agent_route(tx: &mut Tx, request: &v1::SetAgentRouteRequest) -> Decision {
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
    if let Some(pin) = existing_pin
        .as_ref()
        .filter(|pin| crate::handoff::keeps_pin(pin, &target_route, &account_key))
    {
        supersede_pending_route(tx, &request.agent_id, pin)?;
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

/// The model card the agent's parked switch was raised for, with its recorded decision (`None` while still open).
fn ledger_decision_for_card(sql: &rusqlite::Connection, approval_id: &str) -> Option<bool> {
    use rusqlite::OptionalExtension as _;
    let state: String = sql
        .prepare_cached(
            "SELECT state FROM model_approval_bindings
             WHERE approval_id = ?1
               AND requester_mission_id <> ''
               AND requester_agent_id <> ''",
        )
        .ok()?
        .query_row(rusqlite::params![approval_id], |row| row.get(0))
        .optional()
        .ok()??;
    match state.as_str() {
        "approved" => Some(true),
        "denied" => Some(false),
        _ => None,
    }
}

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

/// Enqueues one Send for the agent's parked queue item(s) and clears them; `false` when nothing was parked.
fn flush_parked_task(tx: &mut Tx, agent_id: &str) -> Result<bool, crate::error::Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(false);
    };
    let mut items: Vec<v1::QueueItem> = tx
        .rows::<v1::QueueItem>()
        .values()
        .filter(|item| item.thread_id == agent.thread_id && item.claim_id.is_none() && !item.held)
        .cloned()
        .collect();
    if items.is_empty() {
        return Ok(false);
    }
    items.sort_by(|a, b| a.order_key.cmp(&b.order_key));
    let mut texts = Vec::new();
    let mut ids = Vec::new();
    for item in &items {
        if let Some(message) = item.message_ref.as_ref() {
            let text = if message.kind == STAGED_BATCH_KIND {
                tx.sql
                    .query_row(
                        "SELECT body FROM staged_batches WHERE batch_id = ?1",
                        params![message.id],
                        |row| row.get::<_, Vec<u8>>(0),
                    )
                    .optional()
                    .ok()
                    .flatten()
                    .map(|body| String::from_utf8_lossy(&body).into_owned())
                    .unwrap_or_else(|| item.text_preview.clone())
            } else {
                item.text_preview.clone()
            };
            if !text.is_empty() {
                texts.push(text);
            }
        }
        ids.push(ref_id(&item.r#ref));
    }
    if texts.is_empty() {
        return Ok(false);
    }
    let payload_text = texts.join("\n\n");
    let (turn_id, turn_generation) = tx.internal_ref().agents.get(agent_id).map_or_else(
        || (format!("turn-{agent_id}-1"), 1),
        |meta| {
            let generation = meta.turn_generation + 1;
            (format!("turn-{agent_id}-{generation}"), generation)
        },
    );
    let command_id = tx.next_id("send");
    let actor = tx.actor.to_owned();
    let device_id = if tx.device.is_empty() {
        String::new()
    } else {
        tx.device.to_owned()
    };
    let payload = crate::mission::AgentOutboxPayload::Send {
        agent_id: agent_id.to_owned(),
        thread_id: agent.thread_id.clone(),
        turn_id,
        turn_generation,
        payload_text,
        command_id: command_id.clone(),
        actor: actor.clone(),
        device_id: device_id.clone(),
        target_bytes: Vec::new(),
        result_ref_bytes: Vec::new(),
        revision: turn_generation,
    };
    let bytes = serde_json::to_vec(&payload).map_err(|_| issue(IssueCode::Unsupported))?;
    let bytes = crate::mission::with_envelope(
        &bytes,
        "origin",
        &crate::harness::session_store::turn_fence(tx, agent_id),
    )?;
    tx.enqueue(
        crate::mission::send_intent_key(agent_id, &actor, &device_id, &command_id),
        crate::mission::OUTBOX_KIND_SEND,
        ("agents", agent_id),
        bytes,
    );
    for id in ids {
        tx.remove::<v1::QueueItem>(&id);
    }
    Ok(true)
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
    let flushed = flush_parked_task(tx, agent_id)?;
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
    let Some(account_key) = route_accounts(tx, &primary_route, None, None)?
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

/// Resumes a model-approval parked operation once the owner card `approval_id` closed the agent's last blocker.
pub(crate) fn resume_after_model_approval(
    tx: &mut Tx,
    agent_id: &str,
    approval_id: &str,
) -> Result<(), crate::error::Rejection> {
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(());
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
        return Ok(());
    }
    // F571: the last blocker to close may be a superseded card; the parked switch follows its own card's decision.
    let parked = match parked_switch_card(tx, agent_id) {
        Some((_, None)) => return Ok(()),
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
        let result = if stale && !pending.command_id.is_empty() {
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
        } else if approved && !stale {
            resume_approved_pin(tx, agent_id, &pending, &agent)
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
        return result;
    }
    let needs_you = tx.get::<v1::Agent>(agent_id).is_some_and(|agent| {
        matches!(
            agent_state(agent),
            Some(AgentState::NeedsYou | AgentState::Waiting)
        )
    });
    if needs_you {
        set_agent_state(tx, agent_id, AgentState::Running)?;
        crate::mission::waves::enqueue_system_wake(
            tx,
            agent_id,
            &format!("model_approval:{approval_id}"),
            format!("Your model approval request {approval_id} was decided."),
            None,
        )?;
        tx.wake_outbox();
        if let Some(mission_id) = mission_of_agent(tx.state(), agent_id) {
            refresh_mission(tx, &mission_id);
        }
    }
    Ok(())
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
    if let Some(pending) = tx
        .internal()
        .agents
        .get_mut(agent_id)
        .and_then(|meta| meta.pending_route.take())
    {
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

pub(crate) fn reserve_account_slot(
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

pub(crate) fn release_account_reservation(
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

pub(crate) fn complete_pending_disconnect(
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

pub(crate) fn turn_reconciled(tx: &Tx, agent_id: &str) -> Result<bool, crate::error::Rejection> {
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
pub(crate) fn continue_turn(tx: &mut Tx, agent_id: &str) {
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
        let live = governance::DaemonLiveState {
            state: tx.state(),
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

pub(crate) fn spawn(tx: &mut Tx, request: &v1::SpawnRequest) -> Decision {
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
                || candidate.trigger.on_provider_outage_after_secs.is_some();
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
            let ranked = route_accounts(tx, &candidate.route, None, None)?;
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
            && let Some(account) = route_accounts(tx, &route, None, None)?.into_iter().next()
        {
            chosen = Some((0, false, route, account));
        }
    } else if let Some(parent_route) = tx
        .get::<v1::Pin>(&request.parent_id)
        .and_then(|pin| pin.route.clone())
    {
        validate_route(&parent_route, &exec_env)?;
        if cross_family(tx.state(), &parent_route)
            && let Some(account) = route_accounts(tx, &parent_route, None, None)?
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
        bound_key: Option<String>,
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
            if let Some(bound_key) = bound_key {
                rebind_task(tx, &task.id, &bound_key, child)?;
            }
            queue_message(tx, child, task)?;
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
    queue_message(tx, child, message)
}

fn queue_message(
    tx: &mut Tx,
    child: &v1::Target,
    message: v1::Ref,
) -> Result<(), crate::error::Rejection> {
    crate::mission::queue(
        tx,
        &v1::QueueRequest {
            meta: Some(v1::CommandMeta {
                target: Some(child.clone()),
                ..Default::default()
            }),
            message_ref: Some(message),
        },
    )?;
    Ok(())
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
) -> Result<Option<String>, crate::error::Rejection> {
    if task.kind != STAGED_BATCH_KIND {
        return Ok(None);
    }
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
    Ok(Some(bound_key))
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
pub(crate) fn admitted_account(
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
pub(crate) fn rollover(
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
    let tier1 = cross_family_ok(tx.state(), author.as_deref(), &route)
        .is_ok()
        .then(|| {
            route_accounts(tx, &route, Some(&current_account), Some(agent_id)).map(|ranked| {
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
                    candidate.trigger.on_provider_outage_after_secs.is_some()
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
            let ranked =
                route_accounts(tx, &candidate.route, Some(&current_account), Some(agent_id))?;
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

/// Applies one classified provider error observed on the agent's pin `observed_generation`.
pub(crate) fn report_provider_error(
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
                .and_then(|id| tx.get::<v1::FallbackPolicy>(&id).cloned())
                .and_then(|policy| policy.trigger.and_then(|t| t.on_provider_outage_after_secs));
            if let Some(secs) = threshold {
                let effective_secs = secs.clamp(
                    akort_proto::MIN_OUTAGE_FAILOVER_SECS,
                    akort_proto::MAX_OUTAGE_FAILOVER_SECS,
                );
                let threshold_ms = i64::try_from(effective_secs)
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
pub(crate) fn report_green(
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
    for agent_id in &pinned {
        let held = tx
            .internal_ref()
            .agents
            .get(agent_id)
            .is_some_and(|meta| meta.hold.is_some());
        if held
            || waits_on_cross_family_quota(tx.state(), agent_id)
                && !cross_family_route_recovered(tx.state(), agent_id, now_ms(tx))
        {
            continue;
        }
        clear_overlay(tx, agent_id);
    }
    if !active_after || network_held {
        return Ok(Vec::new());
    }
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
pub(crate) fn outage_terminal_in_tx(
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
pub(crate) fn outage_rejected_in_tx(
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
pub(crate) fn recover_account_in_tx(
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
pub(crate) fn probe_failed_in_tx(
    tx: &mut Tx,
    account_key: &str,
    epoch: u64,
    reason_code: &str,
) -> bool {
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
    let account = route_accounts(tx, &primary, None, None)?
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
pub(crate) fn turn_boundary(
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
    if !meta.turn_settled
        && let Some(meta) = tx.internal().agents.get_mut(agent_id)
    {
        meta.turn_settled = true;
    }
    let pending_route = tx
        .internal()
        .agents
        .get_mut(agent_id)
        .and_then(|meta| meta.pending_route.take());
    if let Some(pending) = pending_route {
        if pending.requested_generation != pin_generation {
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

pub(crate) fn failback(tx: &mut Tx, request: &v1::FailbackRequest) -> Decision {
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

pub(crate) fn advance_congestion_window(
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

pub(crate) fn connect_account(tx: &mut Tx, request: &v1::ConnectAccountRequest) -> Decision {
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
    if let Some(endpoint) = endpoint {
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
                    .map_err(|error| {
                        tracing::error!(%error, "connect_account account source update failed");
                        issue(IssueCode::Unsupported)
                    })?;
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
                    .map_err(|error| {
                        tracing::error!(%error, "connect_account account source update failed");
                        issue(IssueCode::Unsupported)
                    })?;
            }
        }
    }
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

pub(crate) fn set_fallback_policy(tx: &mut Tx, request: &v1::SetFallbackPolicyRequest) -> Decision {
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

pub(crate) fn set_fallback_chain(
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

pub(crate) fn set_account_status(tx: &mut Tx, request: &v1::SetAccountStatusRequest) -> Decision {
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
pub(crate) fn recovery_pause(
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
pub(crate) fn resume_all(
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

pub(crate) fn load_outcomes(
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

pub(crate) fn load_attempt_remaining(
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

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::clock::ManualClock;
    use crate::daemon::{AkortDaemon, DaemonConfig};
    use crate::fixture::{at, ids};

    fn spawn_request(role_key: &str, owned: usize, action: v1::SpawnAction) -> v1::SpawnRequest {
        v1::SpawnRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: format!("spawn-{role_key}-{owned}-{}", action as i32),
                target: Some(v1::Target {
                    environment_id: ids::ENV_LOCAL.into(),
                    mission_id: Some(ids::MISSION_LIVE.into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            parent_id: ids::AGENT_COORDINATOR.into(),
            role_key: role_key.into(),
            owned_files: (0..owned).map(|i| format!("src/f{i}.rs")).collect(),
            action: Some(action as i32),
            ..Default::default()
        }
    }

    #[test]
    fn spawn_triggers_design_gate_covers_implement_and_ui_scoped_fanout() {
        let request = |action, owned: &[&str]| v1::SpawnRequest {
            action: Some(action as i32),
            owned_files: owned.iter().map(|p| (*p).to_owned()).collect(),
            ..Default::default()
        };
        assert!(spawn_triggers_design_gate(&request(
            v1::SpawnAction::Implement,
            &["src/lib.rs"]
        )));
        for path in ["src/App.tsx", "src/components/Button.rs", "ui/App.rs"] {
            assert!(
                spawn_triggers_design_gate(&request(v1::SpawnAction::Fanout, &[path])),
                "{path}"
            );
        }
        assert!(spawn_triggers_design_gate(&request(
            v1::SpawnAction::Fanout,
            &[]
        )));
        assert!(!spawn_triggers_design_gate(&request(
            v1::SpawnAction::Fanout,
            &["src/lib.rs", "crates/daemon/src/main.rs"]
        )));
        for action in [v1::SpawnAction::Research, v1::SpawnAction::RequestReview] {
            assert!(!spawn_triggers_design_gate(&request(
                action,
                &["src/App.tsx"]
            )));
        }
    }

    #[tokio::test]
    async fn scarce_model_spawn_parks_in_needs_you_with_model_approval_request() {
        let (daemon, dir) = seeded_daemon("scarce-hold");
        daemon
            .host(|tx| {
                tx.put(v1::FallbackPolicy {
                    r#ref: Some(tx.make_ref("policies", "policy-implementer", 1)),
                    scope: Some(v1::fallback_policy::Scope::RoleKey("implementer".into())),
                    primary: Some(v1::RouteTarget {
                        environment_id: ids::ENV_LOCAL.into(),
                        harness_key: ids::HARNESS_CLAUDE.into(),
                        model_key: "gpt-6.3-astra".into(),
                        pool_key: ids::POOL_CLAUDE.into(),
                        effort_key: None,
                        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                    }),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("put scarce policy");
        let mut request = fresh_spawn("implementer", 1, v1::SpawnAction::Implement);
        request.task_text = Some("parked task".into());
        let receipt = submit_spawn(&daemon, request).await;
        assert_eq!(
            phase(&receipt),
            Some(v1::ReceiptPhase::Accepted),
            "{receipt:?}"
        );
        let child = receipt.result.expect("child ref").id;
        let (state, has_pin, queued, request) = daemon.read(|state| {
            let agent = state.get::<v1::Agent>(&child).expect("agent");
            let request = state
                .tables
                .requests
                .values()
                .find(|request| request.source_id == child)
                .cloned();
            (
                agent.state,
                state.get::<v1::Pin>(&child).is_some(),
                state
                    .tables
                    .queue_items
                    .values()
                    .filter(|item| item.thread_id == agent.thread_id)
                    .count(),
                request,
            )
        });
        assert_eq!(state, Some(v1::AgentState::NeedsYou as i32));
        assert!(!has_pin, "unapproved route must not be pinned");
        assert_eq!(
            queued, 1,
            "the task is parked, not dropped, before approval"
        );
        let pending_outbox: i64 = daemon
            .query_ledger({
                let child = child.clone();
                move |conn| {
                    conn.query_row(
                        "SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND target_id = ?1",
                        [child],
                        |row| row.get(0),
                    )
                    .map_err(Into::into)
                }
            })
            .await
            .expect("pending outbox count");
        assert_eq!(
            pending_outbox, 0,
            "parked task cannot dispatch before approval"
        );
        let request = request.expect("owner request");
        assert!(request.blocking);
        let Some(v1::owner_request::Body::ModelApproval(body)) = request.body else {
            panic!("expected ModelApproval body");
        };
        assert_eq!(body.role_key, "implementer");
        let binding = body.binding.expect("binding");
        assert_eq!(binding.selected_model, "gpt-6.3-astra");
        assert_eq!(binding.account_id, ids::ACCOUNT_CLAUDE_MAX);
        let pending: i64 = daemon
            .query_ledger(move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM model_approval_bindings
                     WHERE state = 'pending' AND requester_agent_id = ?1",
                    [child],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            })
            .await
            .expect("pending binding count");
        assert_eq!(pending, 1);
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_approvals_map_to_a_revision_conflict_in_scheduler_tests() {
        assert_eq!(
            crate::mcp::tools::spawn::governance_rejection(
                crate::routing::governance::GovernanceError::Stale
            )
            .code(),
            Some(IssueCode::RevisionConflict)
        );
    }

    #[tokio::test]
    async fn implement_slice_cap_boundaries() {
        let dir = std::env::temp_dir().join(format!("akort-slice-cap-{}", uuid::Uuid::now_v7()));
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open seeded daemon");
        for (owned, action, fits) in [
            (0, v1::SpawnAction::Implement, false),
            (1, v1::SpawnAction::Implement, true),
            (4, v1::SpawnAction::Implement, true),
            (5, v1::SpawnAction::Implement, false),
            (5, v1::SpawnAction::Fanout, true),
        ] {
            assert_eq!(implement_slice_fits(owned), (1..=4).contains(&owned));
            let request = spawn_request("implementer", owned, action);
            let expected = request.owned_files.clone();
            let decision = daemon
                .host(move |tx| spawn(tx, &request))
                .await
                .expect("host");
            match decision {
                Ok(_) => {
                    assert!(fits, "{owned} files via {action:?} must be rejected");
                    assert!(
                        daemon.read(|s| s
                            .internal
                            .agents
                            .values()
                            .any(|meta| meta.owned_files == expected)),
                        "the spawn record keeps the structured owned_files"
                    );
                }
                Err(rejection) => {
                    assert!(!fits, "{owned} files via {action:?}: {rejection:?}");
                    assert_eq!(rejection.code(), Some(IssueCode::SliceTooLarge));
                    assert_eq!(rejection.issue().blocker_count, Some(owned as u64));
                }
            }
        }
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn delegate_custom_requires_a_configured_non_canonical_role() {
        let dir = std::env::temp_dir().join(format!("akort-custom-role-{}", uuid::Uuid::now_v7()));
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open seeded daemon");
        let attempt = |role_key: &'static str| {
            let request = spawn_request(role_key, 0, v1::SpawnAction::DelegateCustom);
            let daemon = daemon.clone();
            async move {
                daemon
                    .host(move |tx| spawn(tx, &request).map(|_| ()))
                    .await
                    .expect("host")
                    .map_err(|rejection| rejection.code())
            }
        };
        assert_eq!(attempt("custom_role").await, Err(Some(IssueCode::NotFound)));
        assert_eq!(attempt("lead").await, Err(Some(IssueCode::InvalidArgument)));
        daemon
            .host(|tx| {
                crate::storage::set_meta(tx.sql, "role.config.custom_role", "{}")
                    .map_err(|_| issue(IssueCode::Unsupported))
            })
            .await
            .expect("host")
            .expect("configure custom role");
        assert_eq!(attempt("custom_role").await, Ok(()));
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn stage_task(target: v1::Target, text: &str) -> v1::StageBatchRequest {
        v1::StageBatchRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: uuid::Uuid::now_v7().to_string(),
                target: Some(target),
                device_id: "desktop-local".into(),
                ..Default::default()
            }),
            batch_id: format!("task-{}", uuid::Uuid::now_v7()),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            digest: crate::staging::digest(text.as_bytes()),
            chunk: text.as_bytes().to_vec(),
            final_chunk: true,
        }
    }

    fn phase(receipt: &v1::Receipt) -> Option<v1::ReceiptPhase> {
        receipt
            .phase
            .and_then(|raw| v1::ReceiptPhase::try_from(raw).ok())
    }

    fn seeded_daemon(label: &str) -> (Arc<AkortDaemon>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("akort-{label}-{}", uuid::Uuid::now_v7()));
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open seeded daemon");
        (daemon, dir)
    }

    fn fresh_spawn(role_key: &str, owned: usize, action: v1::SpawnAction) -> v1::SpawnRequest {
        let mut request = spawn_request(role_key, owned, action);
        let meta = request.meta.as_mut().expect("meta");
        meta.client_request_id = uuid::Uuid::now_v7().to_string();
        meta.device_id = "desktop-local".into();
        request
    }

    async fn submit_spawn(daemon: &AkortDaemon, request: v1::SpawnRequest) -> v1::Receipt {
        daemon
            .submit(&crate::daemon::Actor::owner(), request)
            .await
            .expect("submit spawn")
    }

    fn rejected_with(receipt: &v1::Receipt) -> Option<IssueCode> {
        (phase(receipt) == Some(v1::ReceiptPhase::Rejected))
            .then(|| receipt.issue.as_ref().and_then(|i| i.code))
            .flatten()
            .and_then(|raw| IssueCode::try_from(raw).ok())
    }

    const SCARCE_MODEL: &str = "gpt-6.3-astra";

    fn claude_route(model: &str) -> v1::RouteTarget {
        v1::RouteTarget {
            environment_id: ids::ENV_LOCAL.into(),
            harness_key: ids::HARNESS_CLAUDE.into(),
            model_key: model.into(),
            pool_key: ids::POOL_CLAUDE.into(),
            effort_key: None,
            execution_mode: Some(RouteExecutionMode::LocalExecution as i32),
        }
    }

    async fn put_implementer_primary(daemon: &AkortDaemon, model: &'static str) {
        daemon
            .host(move |tx| {
                tx.put(v1::FallbackPolicy {
                    r#ref: Some(tx.make_ref("policies", "policy-implementer", 1)),
                    scope: Some(v1::fallback_policy::Scope::RoleKey("implementer".into())),
                    primary: Some(claude_route(model)),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("policy");
    }

    async fn spawn_implementer(daemon: &AkortDaemon, task: Option<&str>) -> String {
        let mut request = fresh_spawn("implementer", 1, v1::SpawnAction::Implement);
        request.task_text = task.map(str::to_owned);
        let receipt = submit_spawn(daemon, request).await;
        assert_ne!(phase(&receipt), Some(v1::ReceiptPhase::Rejected));
        receipt.result.expect("child").id
    }

    async fn model_card(daemon: &AkortDaemon, agent: &str) -> (String, v1::ModelApprovalBinding) {
        daemon.read(|state| {
            state
                .rows::<v1::OwnerRequest>()
                .values()
                .filter(|request| request.source_id == agent && request.resolution.is_none())
                .find_map(|request| match request.body.as_ref() {
                    Some(v1::owner_request::Body::ModelApproval(body)) => {
                        Some((ref_id(&request.r#ref), body.binding.clone()?))
                    }
                    _ => None,
                })
                .expect("model approval card")
        })
    }

    async fn decide(daemon: &AkortDaemon, agent: &str, approve: bool) -> v1::Receipt {
        let (request_id, _) = model_card(daemon, agent).await;
        decide_card(daemon, &request_id, approve).await
    }

    async fn decide_card(daemon: &AkortDaemon, request_id: &str, approve: bool) -> v1::Receipt {
        let request_id = request_id.to_owned();
        let binding = daemon.read(|state| {
            match state
                .get::<v1::OwnerRequest>(&request_id)
                .and_then(|request| request.body.as_ref())
            {
                Some(v1::owner_request::Body::ModelApproval(body)) => body.binding.clone(),
                _ => None,
            }
            .expect("model approval binding")
        });
        let meta = Some(v1::CommandMeta {
            client_request_id: uuid::Uuid::now_v7().to_string(),
            device_id: "desktop-local".into(),
            target: Some(v1::Target {
                environment_id: ids::ENV_LOCAL.into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        let owner = crate::daemon::Actor::owner();
        if approve {
            daemon
                .submit(
                    &owner,
                    v1::ApproveModelRequest {
                        meta,
                        request_id,
                        binding: Some(binding),
                    },
                )
                .await
        } else {
            daemon
                .submit(&owner, v1::DenyModelRequest { meta, request_id })
                .await
        }
        .expect("decide model")
    }

    async fn stored_receipt(daemon: &AkortDaemon, command_id: &str) -> v1::Receipt {
        let command_id = command_id.to_owned();
        let bytes: Vec<u8> = daemon
            .query_ledger(move |conn| {
                conn.query_row(
                    "SELECT receipt FROM receipts WHERE client_request_id = ?1",
                    [command_id],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            })
            .await
            .expect("receipt row");
        v1::Receipt::decode(bytes.as_slice()).expect("receipt")
    }

    async fn send_outbox_count(daemon: &AkortDaemon, agent: &str) -> i64 {
        let agent = agent.to_owned();
        daemon
            .query_ledger(move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND state != 'done' AND target_id = ?1",
                    [agent],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            })
            .await
            .expect("outbox count")
    }

    #[tokio::test]
    async fn f552_a_model_decision_never_reopens_a_stopped_parked_spawn() {
        for approve in [true, false] {
            let (daemon, dir) = seeded_daemon("f552-stopped-parked");
            put_implementer_primary(&daemon, SCARCE_MODEL).await;
            let child = spawn_implementer(&daemon, Some("parked task")).await;
            assert!(daemon.read(|s| s.get::<v1::Pin>(&child).is_none()));
            let stop = daemon
                .submit(
                    &crate::daemon::Actor::owner(),
                    v1::StopAgentRequest {
                        meta: Some(v1::CommandMeta {
                            client_request_id: uuid::Uuid::now_v7().to_string(),
                            device_id: "desktop-local".into(),
                            target: Some(v1::Target {
                                environment_id: ids::ENV_LOCAL.into(),
                                entity_id: Some(child.clone()),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )
                .await
                .expect("stop");
            assert_eq!(phase(&stop), Some(v1::ReceiptPhase::Completed));
            let decided = decide(&daemon, &child, approve).await;
            assert_eq!(phase(&decided), Some(v1::ReceiptPhase::Completed));
            let (agent, meta, pin) = daemon.read(|s| {
                (
                    s.get::<v1::Agent>(&child).cloned().expect("agent"),
                    s.internal.agents.get(&child).cloned().expect("meta"),
                    s.get::<v1::Pin>(&child).cloned(),
                )
            });
            assert_eq!(agent_state(&agent), Some(AgentState::Stopped), "{approve}");
            assert!(
                meta.explicit_stop && meta.pending_route.is_none(),
                "{approve}"
            );
            assert!(pin.is_none(), "no pin is installed for a stopped spawn");
            assert_eq!(send_outbox_count(&daemon, &child).await, 0);
            daemon.shutdown();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn f553_f554_decided_route_switch_settles_its_own_receipt_and_leaves_the_agent_idle() {
        for approve in [true, false] {
            let (daemon, dir) = seeded_daemon("f554-route-receipt");
            put_implementer_primary(&daemon, ids::MODEL_CLAUDE_OPUS).await;
            let child = spawn_implementer(&daemon, None).await;
            let (turn, pin_generation) = daemon.active_turn(&child).expect("active turn");
            let turn_generation = daemon.active_turn_generation(&child).expect("turn gen");
            daemon
                .turn_boundary(&child, &turn, turn_generation, pin_generation)
                .await
                .expect("settle first turn");
            daemon
                .host(|tx| {
                    governance::put_policy(
                        tx.sql,
                        "implementer",
                        "claude-sonnet",
                        true,
                        None,
                        tx.now.timestamp_millis(),
                    )
                    .map(|_| ())
                    .map_err(|_| issue(IssueCode::Unsupported))
                })
                .await
                .expect("host")
                .expect("gate sonnet");
            let before = daemon.read(|s| s.get::<v1::Pin>(&child).cloned().expect("pin"));
            let other_account = if before.account_key == ids::ACCOUNT_CLAUDE_TEAM {
                ids::ACCOUNT_CLAUDE_MAX
            } else {
                ids::ACCOUNT_CLAUDE_TEAM
            };
            let command_id = uuid::Uuid::now_v7().to_string();
            let switched = daemon
                .submit(
                    &crate::daemon::Actor::owner(),
                    v1::SetAgentRouteRequest {
                        meta: Some(v1::CommandMeta {
                            client_request_id: command_id.clone(),
                            device_id: "desktop-local".into(),
                            target: Some(v1::Target {
                                environment_id: ids::ENV_LOCAL.into(),
                                entity_id: Some(child.clone()),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }),
                        agent_id: child.clone(),
                        target_route: Some(claude_route("claude-sonnet")),
                        context_policy: Some(ContextPolicy::Keep as i32),
                        apply_timing: Some(RouteApplyTiming::Immediate as i32),
                        expected_generation: before.generation,
                        target_account_key: Some(other_account.into()),
                    },
                )
                .await
                .expect("set route");
            assert_eq!(phase(&switched), Some(v1::ReceiptPhase::Accepted));
            let parked = daemon.read(|s| s.internal.agents[&child].pending_route.clone());
            assert_eq!(
                parked.map(|pending| pending.command_id),
                Some(command_id.clone()),
                "the parked switch keeps its own receipt id"
            );
            decide(&daemon, &child, approve).await;
            let (agent, meta, pin) = daemon.read(|s| {
                (
                    s.get::<v1::Agent>(&child).cloned().expect("agent"),
                    s.internal.agents.get(&child).cloned().expect("meta"),
                    s.get::<v1::Pin>(&child).cloned().expect("pin"),
                )
            });
            let receipt = stored_receipt(&daemon, &command_id).await;
            if approve {
                assert_eq!(
                    pin.route.as_ref().map(|r| r.model_key.as_str()),
                    Some("claude-sonnet")
                );
                assert_eq!(phase(&receipt), Some(v1::ReceiptPhase::Completed));
                assert_eq!(receipt.revision, pin.generation);
            } else {
                assert_eq!(pin, before, "a denied switch keeps the current pin");
                assert_eq!(rejected_with(&receipt), Some(IssueCode::GateBlocked));
            }
            assert!(meta.pending_route.is_none());
            assert_eq!(agent_state(&agent), Some(AgentState::Waiting), "{approve}");
            assert!(meta.turn_settled, "the next Send is not refused as busy");
            daemon.shutdown();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Parks an Immediate switch to gated `claude-sonnet` behind an owner card; returns (child, pin before, command id).
    async fn park_gated_route_switch(daemon: &AkortDaemon) -> (String, v1::Pin, String) {
        put_implementer_primary(daemon, ids::MODEL_CLAUDE_OPUS).await;
        let child = spawn_implementer(daemon, None).await;
        let (turn, pin_generation) = daemon.active_turn(&child).expect("active turn");
        let turn_generation = daemon.active_turn_generation(&child).expect("turn gen");
        daemon
            .turn_boundary(&child, &turn, turn_generation, pin_generation)
            .await
            .expect("settle first turn");
        daemon
            .host(|tx| {
                governance::put_policy(
                    tx.sql,
                    "implementer",
                    "claude-sonnet",
                    true,
                    None,
                    tx.now.timestamp_millis(),
                )
                .map(|_| ())
                .map_err(|_| issue(IssueCode::Unsupported))
            })
            .await
            .expect("host")
            .expect("gate sonnet");
        let before = daemon.read(|s| s.get::<v1::Pin>(&child).cloned().expect("pin"));
        let command_id = submit_gated_switch(daemon, &child, &before).await;
        (child, before, command_id)
    }

    /// Submits an Immediate switch of `child` to gated `claude-sonnet` and asserts it parks; returns its command id.
    async fn submit_gated_switch(daemon: &AkortDaemon, child: &str, before: &v1::Pin) -> String {
        let command_id = uuid::Uuid::now_v7().to_string();
        let switched = daemon
            .submit(
                &crate::daemon::Actor::owner(),
                v1::SetAgentRouteRequest {
                    meta: Some(v1::CommandMeta {
                        client_request_id: command_id.clone(),
                        device_id: "desktop-local".into(),
                        target: Some(v1::Target {
                            environment_id: ids::ENV_LOCAL.into(),
                            entity_id: Some(child.to_owned()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    agent_id: child.to_owned(),
                    target_route: Some(claude_route("claude-sonnet")),
                    context_policy: Some(ContextPolicy::Keep as i32),
                    apply_timing: Some(RouteApplyTiming::Immediate as i32),
                    expected_generation: before.generation,
                    target_account_key: Some(before.account_key.clone()),
                },
            )
            .await
            .expect("set route");
        assert_eq!(phase(&switched), Some(v1::ReceiptPhase::Accepted));
        command_id
    }

    #[tokio::test]
    async fn f562_a_rollover_while_parked_settles_the_old_switch_as_a_revision_conflict() {
        let (daemon, dir) = seeded_daemon("f562-gen-fence");
        let (child, before, command_id) = park_gated_route_switch(&daemon).await;
        let rolled = daemon
            .host({
                let child = child.clone();
                let before = before.clone();
                move |tx| {
                    install_pin(
                        tx,
                        &child,
                        before.route.clone().expect("route"),
                        &before.account_key,
                        RouteEventKind::Rollover,
                        None,
                        "test_rollover",
                    )
                }
            })
            .await
            .expect("host")
            .expect("rollover");
        assert_eq!(rolled.generation, before.generation + 1);
        decide(&daemon, &child, true).await;
        let (agent, meta, pin) = daemon.read(|s| {
            (
                s.get::<v1::Agent>(&child).cloned().expect("agent"),
                s.internal.agents.get(&child).cloned().expect("meta"),
                s.get::<v1::Pin>(&child).cloned().expect("pin"),
            )
        });
        assert_eq!(pin, rolled, "the moved pin is preserved");
        assert_eq!(
            pin.route.as_ref().map(|r| r.model_key.as_str()),
            Some(ids::MODEL_CLAUDE_OPUS)
        );
        let receipt = stored_receipt(&daemon, &command_id).await;
        assert_eq!(rejected_with(&receipt), Some(IssueCode::RevisionConflict));
        assert_eq!(receipt.revision, rolled.generation);
        assert!(meta.pending_route.is_none());
        assert_eq!(agent_state(&agent), Some(AgentState::Waiting));
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn f562_a_card_for_a_different_route_spec_or_role_never_matches_the_parked_switch() {
        let (daemon, dir) = seeded_daemon("f562-exact-binding");
        let (child, _, _) = park_gated_route_switch(&daemon).await;
        let (approval_id, binding) = model_card(&daemon, &child).await;
        let matched = daemon
            .host({
                let child = child.clone();
                move |tx| {
                    let rebind = |tx: &mut Tx, binding: v1::ModelApprovalBinding| {
                        let mut request = tx
                            .get::<v1::OwnerRequest>(&approval_id)
                            .cloned()
                            .expect("card");
                        if let Some(v1::owner_request::Body::ModelApproval(body)) =
                            request.body.as_mut()
                        {
                            body.binding = Some(binding);
                        }
                        tx.put(request);
                        parked_route_for_approval(tx, &child, &approval_id, true).is_some()
                    };
                    let exact = rebind(tx, binding.clone());
                    let mut other_pool = claude_route("claude-sonnet");
                    other_pool.pool_key = format!("{}-other", other_pool.pool_key);
                    let foreign = governance::ApprovalTuple::new(
                        &other_pool,
                        &other_pool.harness_key,
                        &binding.account_id,
                        None,
                        binding.account_generation,
                        binding.policy_revision,
                    )
                    .expect("tuple");
                    let pool = rebind(
                        tx,
                        v1::ModelApprovalBinding {
                            route_spec: foreign.route_spec().to_owned(),
                            ..binding.clone()
                        },
                    );
                    let role = rebind(
                        tx,
                        v1::ModelApprovalBinding {
                            role_key: "reviewer".into(),
                            ..binding.clone()
                        },
                    );
                    Ok((exact, pool, role))
                }
            })
            .await
            .expect("host")
            .expect("match");
        assert_eq!(matched, (true, false, false));
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Re-parks the gated switch as a Local /v1 one carded at one endpoint, then moves (`Some`) or retires (`None`) it;
    /// returns whether an approval and a denial would still match the parked switch.
    async fn park_local_v1_then_move_endpoint(
        daemon: &AkortDaemon,
        child: &str,
        moved_to: Option<&'static str>,
    ) -> (bool, bool) {
        let (approval_id, _) = model_card(daemon, child).await;
        repark_card_as_local_v1(daemon, child, &approval_id, moved_to).await
    }

    async fn repark_card_as_local_v1(
        daemon: &AkortDaemon,
        child: &str,
        approval_id: &str,
        moved_to: Option<&'static str>,
    ) -> (bool, bool) {
        let child = child.to_owned();
        let approval_id = approval_id.to_owned();
        daemon
            .host(move |tx| {
                let binding = match tx
                    .get::<v1::OwnerRequest>(&approval_id)
                    .and_then(|request| request.body.as_ref())
                {
                    Some(v1::owner_request::Body::ModelApproval(body)) => body.binding.clone(),
                    _ => None,
                }
                .expect("binding");
                const ACCOUNT: &str = "account-local-v1";
                let endpoint = |url: &str| crate::state::AccountEndpoint {
                    url: url.into(),
                    secret: None,
                };
                let route = v1::RouteTarget {
                    harness_key: ids::HARNESS_LOCAL_V1.into(),
                    pool_key: "pool-local-v1".into(),
                    ..claude_route("claude-sonnet")
                };
                let carded = governance::ApprovalTuple::new(
                    &route,
                    governance::LOCAL_V1_ADAPTER,
                    ACCOUNT,
                    Some(&governance::endpoint_fingerprint(&endpoint(
                        "https://gpu-a.internal/v1",
                    ))),
                    binding.account_generation,
                    binding.policy_revision,
                )
                .expect("local tuple");
                let meta = tx.internal().agents.get_mut(&child).expect("meta");
                let pending = meta.pending_route.as_mut().expect("parked");
                pending.route_bytes = route.encode_to_vec();
                pending.account_key = Some(ACCOUNT.into());
                let mut request = tx
                    .get::<v1::OwnerRequest>(&approval_id)
                    .cloned()
                    .expect("card");
                if let Some(v1::owner_request::Body::ModelApproval(body)) = request.body.as_mut() {
                    body.binding = Some(v1::ModelApprovalBinding {
                        route_spec: carded.route_spec().to_owned(),
                        account_id: ACCOUNT.into(),
                        ..binding
                    });
                }
                tx.put(request);
                // F573: seed an enabled account_sources row at the carded generation so approval mismatch tests the moved endpoint itself.
                tx.sql
                    .execute(
                        "INSERT INTO account_sources (account_id, provider, provider_account_id,
                           source_kind, priority, enabled, refresh_owner, home_path, base_url,
                           secret_ref, generation, created_at_ms, updated_at_ms)
                         VALUES (?1, 'local_v1', 'legacy:account-local-v1', 'custom', 100, 1, 'none',
                                 NULL, 'https://gpu-a.internal/v1', NULL, ?2, 1, 1)",
                        params![ACCOUNT, binding.account_generation as i64],
                    )
                    .map_err(|_| issue(IssueCode::Unsupported))?;
                let endpoints = &mut tx.internal().route_endpoints;
                match moved_to {
                    Some(url) => endpoints.insert(ACCOUNT.into(), endpoint(url)),
                    None => endpoints.remove(ACCOUNT),
                };
                Ok((
                    parked_route_for_approval(tx, &child, &approval_id, true).is_some(),
                    parked_route_for_approval(tx, &child, &approval_id, false).is_some(),
                ))
            })
            .await
            .expect("host")
            .expect("re-park")
    }

    #[tokio::test]
    async fn f566_a_denial_settles_a_local_v1_switch_after_its_endpoint_moved_or_retired() {
        for moved_to in [Some("https://gpu-b.internal/v1"), None] {
            let (daemon, dir) = seeded_daemon("f566-deny-moved");
            let (child, before, command_id) = park_gated_route_switch(&daemon).await;
            let matches = park_local_v1_then_move_endpoint(&daemon, &child, moved_to).await;
            assert_eq!(
                matches,
                (false, true),
                "only a denial outlives the endpoint ({moved_to:?})"
            );
            decide(&daemon, &child, false).await;
            let (meta, pin) = daemon.read(|s| {
                (
                    s.internal.agents.get(&child).cloned().expect("meta"),
                    s.get::<v1::Pin>(&child).cloned().expect("pin"),
                )
            });
            assert!(meta.pending_route.is_none(), "{moved_to:?}");
            assert_eq!(pin, before, "a denied switch keeps the current pin");
            let receipt = stored_receipt(&daemon, &command_id).await;
            assert_eq!(rejected_with(&receipt), Some(IssueCode::GateBlocked));
            daemon.shutdown();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn f566_a_denial_after_endpoint_change_and_rollover_is_a_revision_conflict() {
        let (daemon, dir) = seeded_daemon("f566-deny-rollover");
        let (child, before, command_id) = park_gated_route_switch(&daemon).await;
        let matches =
            park_local_v1_then_move_endpoint(&daemon, &child, Some("https://gpu-b.internal/v1"))
                .await;
        assert_eq!(matches, (false, true));
        let rolled = daemon
            .host({
                let child = child.clone();
                let before = before.clone();
                move |tx| {
                    install_pin(
                        tx,
                        &child,
                        before.route.clone().expect("route"),
                        &before.account_key,
                        RouteEventKind::Rollover,
                        None,
                        "test_rollover",
                    )
                }
            })
            .await
            .expect("host")
            .expect("rollover");
        decide(&daemon, &child, false).await;
        let (meta, pin) = daemon.read(|s| {
            (
                s.internal.agents.get(&child).cloned().expect("meta"),
                s.get::<v1::Pin>(&child).cloned().expect("pin"),
            )
        });
        assert_eq!(pin, rolled, "the moved pin is preserved");
        assert!(meta.pending_route.is_none());
        let receipt = stored_receipt(&daemon, &command_id).await;
        assert_eq!(rejected_with(&receipt), Some(IssueCode::RevisionConflict));
        assert_eq!(receipt.revision, rolled.generation);
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Parks switch A, rotates the account source (as a Local /v1 endpoint change does), then re-requests it as switch B.
    /// Returns (child, pin before, A's command id, card A, B's command id, card B); card A stays open.
    async fn park_switch_twice_across_rotation(
        daemon: &AkortDaemon,
    ) -> (String, v1::Pin, String, String, String, String) {
        let (child, before, command_a) = park_gated_route_switch(daemon).await;
        let (card_a, _) = model_card(daemon, &child).await;
        let account = before.account_key.clone();
        daemon
            .host(move |tx| {
                tx.sql
                    .execute(
                        "UPDATE account_sources SET generation = generation + 1 WHERE account_id = ?1",
                        params![account],
                    )
                    .map(|_| ())
                    .map_err(|_| issue(IssueCode::Unsupported))
            })
            .await
            .expect("host")
            .expect("rotate source");
        let command_b = submit_gated_switch(daemon, &child, &before).await;
        let card_b = daemon.read({
            let child = child.clone();
            let card_a = card_a.clone();
            move |state| {
                state
                    .rows::<v1::OwnerRequest>()
                    .values()
                    .find(|r| {
                        r.source_id == child && r.resolution.is_none() && ref_id(&r.r#ref) != card_a
                    })
                    .map(|r| ref_id(&r.r#ref))
                    .expect("card B")
            }
        });
        let receipt_a = stored_receipt(daemon, &command_a).await;
        assert_eq!(rejected_with(&receipt_a), Some(IssueCode::RevisionConflict));
        (child, before, command_a, card_a, command_b, card_b)
    }

    #[tokio::test]
    async fn f571_denying_a_superseded_card_applies_the_approved_parked_switch() {
        let (daemon, dir) = seeded_daemon("f571-superseded-card");
        let (child, before, _, card_a, command_b, card_b) =
            park_switch_twice_across_rotation(&daemon).await;
        decide_card(&daemon, &card_b, true).await;
        let parked = daemon.read(|s| s.internal.agents[&child].pending_route.clone());
        assert_eq!(
            parked.map(|pending| pending.command_id),
            Some(command_b.clone()),
            "card A still blocks resumption"
        );
        decide_card(&daemon, &card_a, false).await;
        let (agent, meta, pin) = daemon.read(|s| {
            (
                s.get::<v1::Agent>(&child).cloned().expect("agent"),
                s.internal.agents.get(&child).cloned().expect("meta"),
                s.get::<v1::Pin>(&child).cloned().expect("pin"),
            )
        });
        let receipt = stored_receipt(&daemon, &command_b).await;
        assert_eq!(phase(&receipt), Some(v1::ReceiptPhase::Completed));
        assert_eq!(
            pin.route.as_ref().map(|r| r.model_key.as_str()),
            Some("claude-sonnet")
        );
        assert_eq!(receipt.revision, pin.generation);
        assert!(pin.generation > before.generation);
        assert!(meta.pending_route.is_none());
        let restart = daemon
            .host({
                let child = child.clone();
                move |tx| crate::handoff::restart_open(tx, &child)
            })
            .await
            .expect("host")
            .expect("restart");
        assert!(
            restart,
            "a same-session model switch enqueues its restart turn"
        );
        assert_eq!(agent_state(&agent), Some(AgentState::Running));
        assert!(!meta.turn_settled);
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn f571_an_approved_switch_whose_endpoint_moved_again_settles_as_a_revision_conflict() {
        let (daemon, dir) = seeded_daemon("f571-moved-after-approval");
        let (child, before, _, card_a, command_b, card_b) =
            park_switch_twice_across_rotation(&daemon).await;
        decide_card(&daemon, &card_b, true).await;
        let matches =
            repark_card_as_local_v1(&daemon, &child, &card_b, Some("https://gpu-c.internal/v1"))
                .await;
        assert_eq!(
            matches,
            (false, true),
            "card B no longer binds the live endpoint"
        );
        decide_card(&daemon, &card_a, false).await;
        let (agent, meta, pin) = daemon.read(|s| {
            (
                s.get::<v1::Agent>(&child).cloned().expect("agent"),
                s.internal.agents.get(&child).cloned().expect("meta"),
                s.get::<v1::Pin>(&child).cloned().expect("pin"),
            )
        });
        assert_eq!(pin, before, "a stale approval never installs");
        assert!(meta.pending_route.is_none(), "the switch is never stranded");
        let receipt = stored_receipt(&daemon, &command_b).await;
        assert_eq!(rejected_with(&receipt), Some(IssueCode::RevisionConflict));
        assert_eq!(agent_state(&agent), Some(AgentState::Waiting));
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn f572_generic_answer_request_never_installs_an_unapproved_parked_switch() {
        let (daemon, dir) = seeded_daemon("f572-answer-request-pending");
        let (child, before, _, card_a, command_b, card_b) =
            park_switch_twice_across_rotation(&daemon).await;
        // Generic AnswerRequest resolves card B in projections while leaving model_approval_bindings pending.
        let answer_receipt = daemon
            .submit(
                &crate::daemon::Actor::owner(),
                v1::AnswerRequestRequest {
                    meta: Some(v1::CommandMeta {
                        client_request_id: uuid::Uuid::now_v7().to_string(),
                        device_id: "desktop-local".into(),
                        target: Some(v1::Target {
                            environment_id: ids::ENV_LOCAL.into(),
                            mission_id: Some(ids::MISSION_LIVE.into()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    request_id: card_b.clone(),
                    answer: Some(v1::RequestAnswer {
                        answer: Some(v1::request_answer::Answer::Approval(
                            v1::ApprovalDecision::AllowOnce as i32,
                        )),
                    }),
                },
            )
            .await
            .expect("answer request");
        assert_eq!(phase(&answer_receipt), Some(v1::ReceiptPhase::Completed));
        // Denying obsolete card A clears the last blocking OwnerRequest; card B's binding is still pending in SQLite.
        decide_card(&daemon, &card_a, false).await;
        let (meta, pin) = daemon.read(|s| {
            (
                s.internal.agents.get(&child).cloned().expect("meta"),
                s.get::<v1::Pin>(&child).cloned().expect("pin"),
            )
        });
        assert_eq!(
            pin, before,
            "an unapproved ledger binding must never install a new pin"
        );
        assert_eq!(
            meta.pending_route.map(|p| p.command_id),
            Some(command_b.clone()),
            "parked switch remains unapplied while ledger binding is still pending"
        );
        let receipt = stored_receipt(&daemon, &command_b).await;
        assert_eq!(
            phase(&receipt),
            Some(v1::ReceiptPhase::Accepted),
            "switch receipt must not complete without a ledger approval"
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn staged_batch_count(daemon: &AkortDaemon) -> i64 {
        daemon
            .host(|tx| {
                tx.sql
                    .query_row("SELECT COUNT(*) FROM staged_batches", [], |row| row.get(0))
                    .map_err(|_| issue(IssueCode::Unsupported))
            })
            .await
            .expect("host")
            .expect("count staged batches")
    }

    async fn put_wave(daemon: &AkortDaemon, id: &'static str, parent: &'static str, sealed: bool) {
        daemon
            .host(move |tx| {
                let r#ref = Some(tx.make_ref("waves", id, 1));
                tx.put(v1::Wave {
                    r#ref,
                    parent_id: parent.into(),
                    generation: 7,
                    sealed,
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("put wave");
    }

    fn thread_queue(state: &DaemonState, agent_id: &str) -> Vec<String> {
        let thread = &state.tables.agents[agent_id].thread_id;
        state
            .tables
            .queue_items
            .values()
            .filter(|item| &item.thread_id == thread)
            .map(|item| item.text_preview.clone())
            .collect()
    }

    #[tokio::test]
    async fn denied_spawn_writes_nothing_and_wave_placement_is_guarded() {
        let (daemon, dir) = seeded_daemon("spawn-denied");
        put_wave(&daemon, "wave-open", ids::AGENT_COORDINATOR, false).await;
        put_wave(&daemon, "wave-foreign", ids::AGENT_CLIENT, false).await;
        let snapshot = || {
            daemon.read(|s| {
                (
                    s.tables.agents.len(),
                    s.tables.queue_items.len(),
                    s.internal.staged_bindings.len(),
                )
            })
        };
        let with = |wave: Option<&str>, generation: Option<u64>, text: String| {
            let mut request = fresh_spawn("implementer", 1, v1::SpawnAction::Implement);
            request.wave_id = wave.map(str::to_owned);
            request.expected_wave_generation = generation;
            request.task_text = Some(text);
            request
        };
        let mut both = with(None, None, "task".into());
        both.task_ref = Some(v1::Ref {
            kind: STAGED_BATCH_KIND.into(),
            id: "task-x".into(),
            ..Default::default()
        });
        let denied = [
            (
                with(Some("wave-missing"), None, "t".into()),
                IssueCode::NotFound,
            ),
            (
                with(Some("wave-foreign"), None, "t".into()),
                IssueCode::PermissionDenied,
            ),
            (
                with(Some("wave-open"), Some(6), "t".into()),
                IssueCode::RevisionConflict,
            ),
            (
                with(Some(ids::WAVE_03), None, "t".into()),
                IssueCode::GateBlocked,
            ),
            (
                with(None, None, "x".repeat(MAX_SPAWN_TASK_TEXT + 1)),
                IssueCode::InvalidArgument,
            ),
            (both, IssueCode::InvalidArgument),
        ];
        let before = (snapshot(), staged_batch_count(&daemon).await);
        for (request, code) in denied {
            let receipt = submit_spawn(&daemon, request).await;
            assert_eq!(rejected_with(&receipt), Some(code), "{receipt:?}");
            assert_eq!((snapshot(), staged_batch_count(&daemon).await), before);
        }
        let placed = submit_spawn(&daemon, with(Some("wave-open"), Some(7), "t".into())).await;
        assert_eq!(rejected_with(&placed), None, "{placed:?}");
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn inline_task_text_is_staged_and_queued_to_the_child() {
        let (daemon, dir) = seeded_daemon("spawn-inline");
        let before = staged_batch_count(&daemon).await;
        let mut request = fresh_spawn("implementer", 1, v1::SpawnAction::Implement);
        request.task_text = Some("inline task body".into());
        let receipt = submit_spawn(&daemon, request).await;
        assert_eq!(rejected_with(&receipt), None, "{receipt:?}");
        let child = receipt.result.expect("child ref").id;
        assert_eq!(staged_batch_count(&daemon).await, before + 1);
        let queued = daemon.read(|s| thread_queue(s, &child));
        assert_eq!(queued, vec!["inline task body".to_owned()]);
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn request_review_reuses_the_slot_reviewer_and_requires_head_sha() {
        let (daemon, dir) = seeded_daemon("spawn-review");
        let review = |head_sha: &str, text: &str| {
            let mut request = fresh_spawn("reviewer", 0, v1::SpawnAction::RequestReview);
            request.lane_id = ids::NODE_MAP_VIEW.into();
            request.head_sha = head_sha.into();
            request.task_text = Some(text.into());
            request
        };
        let missing = submit_spawn(&daemon, review("", "no sha")).await;
        assert_eq!(rejected_with(&missing), Some(IssueCode::InvalidArgument));

        let first = submit_spawn(&daemon, review("sha-1", "round one")).await;
        let reviewer = first.result.expect("reviewer ref").id;
        let agents = daemon.read(|s| s.tables.agents.len());
        let second = submit_spawn(&daemon, review("sha-2", "round two")).await;
        assert_eq!(rejected_with(&second), None, "{second:?}");
        assert_eq!(second.result.expect("reviewer ref").id, reviewer);
        let (count, binding, queued) = daemon.read(|s| {
            (
                s.tables.agents.len(),
                s.internal.agents[&reviewer].review_binding.clone(),
                thread_queue(s, &reviewer),
            )
        });
        assert_eq!(count, agents, "second round must not spawn a new reviewer");
        let binding = binding.expect("review binding");
        assert_eq!((binding.round, binding.head_sha.as_str()), (2, "sha-2"));
        assert_eq!(binding.lane_id, ids::NODE_MAP_VIEW);
        let slot = binding.review_slot_id.as_str();
        let lane = ids::NODE_MAP_VIEW;
        assert_eq!(
            queued,
            vec![
                format!(
                    "round one\n\nReview binding: lane_id={lane}, head_sha=sha-1, review_slot_id={slot}, review_round=1"
                ),
                format!(
                    "round two\n\nReview binding: lane_id={lane}, head_sha=sha-2, review_slot_id={slot}, review_round=2"
                ),
            ]
        );
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn review_spawn(parent: &str, action: v1::SpawnAction, lane: &str) -> v1::SpawnRequest {
        let role = if action == v1::SpawnAction::RequestSpecReview {
            "spec_reviewer"
        } else {
            "reviewer"
        };
        let mut request = fresh_spawn(role, 0, action);
        request.parent_id = parent.into();
        request.lane_id = lane.into();
        request.head_sha = "sha-1".into();
        request
    }

    /// Fixture leads have no pin; launched agents always do, so copy the coordinator's route.
    async fn pin_like_coordinator(daemon: &AkortDaemon, leads: &'static [&'static str]) {
        daemon
            .host(move |tx| {
                let route = tx
                    .get::<v1::Pin>(ids::AGENT_COORDINATOR)
                    .and_then(|pin| pin.route.clone());
                for lead in leads {
                    let pin_ref = tx.make_ref("pins", lead, 1);
                    tx.put(v1::Pin {
                        r#ref: Some(pin_ref),
                        agent_id: (*lead).to_owned(),
                        generation: 1,
                        route: route.clone(),
                        ..Default::default()
                    });
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("pin leads");
    }

    #[tokio::test]
    async fn review_subject_must_sit_in_the_requesting_parents_subtree() {
        let (daemon, dir) = seeded_daemon("spawn-review-subject");
        pin_like_coordinator(&daemon, &[ids::AGENT_CLIENT, ids::AGENT_LOCATION_STREAM]).await;
        for (parent, action, lane, code) in [
            (
                ids::AGENT_LOCATION_STREAM,
                v1::SpawnAction::RequestReview,
                ids::NODE_MAP_VIEW,
                Some(IssueCode::PermissionDenied),
            ),
            (
                ids::AGENT_LOCATION_STREAM,
                v1::SpawnAction::RequestSpecReview,
                ids::NODE_MAP_VIEW,
                Some(IssueCode::PermissionDenied),
            ),
            (
                ids::AGENT_CLIENT,
                v1::SpawnAction::RequestReview,
                "node-missing",
                Some(IssueCode::NotFound),
            ),
            (
                ids::AGENT_CLIENT,
                v1::SpawnAction::RequestReview,
                ids::NODE_MAP_VIEW,
                None,
            ),
        ] {
            let receipt = submit_spawn(&daemon, review_spawn(parent, action, lane)).await;
            assert_eq!(
                rejected_with(&receipt),
                code,
                "{parent} {lane}: {receipt:?}"
            );
        }
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reused_reviewer_only_submits_for_the_current_round() {
        let (daemon, dir) = seeded_daemon("spawn-review-round");
        pin_like_coordinator(&daemon, &[ids::AGENT_CLIENT]).await;
        let spawn = || {
            review_spawn(
                ids::AGENT_CLIENT,
                v1::SpawnAction::RequestReview,
                ids::NODE_MAP_VIEW,
            )
        };
        let reviewer = submit_spawn(&daemon, spawn())
            .await
            .result
            .expect("reviewer")
            .id;
        let again = submit_spawn(&daemon, spawn()).await;
        assert_eq!(again.result.expect("reused reviewer").id, reviewer);
        assert_eq!(
            submit_review_as(&daemon, &reviewer, 1),
            Err(tonic::Code::PermissionDenied)
        );
        assert_eq!(submit_review_as(&daemon, &reviewer, 2), Ok(()));
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Authorizes a `review_submit` from `reviewer` on the map-view slot, as the writer would.
    fn submit_review_as(
        daemon: &AkortDaemon,
        reviewer: &str,
        round: u32,
    ) -> Result<(), tonic::Code> {
        let reviewer = reviewer.to_owned();
        daemon.read(move |s| {
            let slot = s
                .get::<v1::PlanNode>(ids::NODE_MAP_VIEW)
                .and_then(|node| node.review_slot_id.clone())
                .expect("lane slot");
            let actor = crate::daemon::Actor::agent(
                "tok-review-round",
                reviewer.as_str(),
                "reviewer",
                ids::MISSION_LIVE,
                s.internal.missions[ids::MISSION_LIVE].owner_epoch,
                s.tables.pins.get(&reviewer).map_or(0, |pin| pin.generation),
            );
            crate::authz::authorize_command_with_sql(
                None,
                s,
                &actor,
                &crate::authz::CommandAction::ReviewSubmit {
                    reviewed_sha: "sha-1".into(),
                    review_slot_id: slot,
                    review_round: round,
                    verdict: Some(v1::ReviewVerdict::default()),
                },
                &v1::Target {
                    node_id: Some(ids::NODE_MAP_VIEW.into()),
                    ..Default::default()
                },
            )
            .map_err(|status| status.code())
        })
    }

    #[tokio::test]
    async fn replaced_reviewer_cannot_submit_for_its_slot() {
        let (daemon, dir) = seeded_daemon("spawn-review-replaced");
        pin_like_coordinator(&daemon, &[ids::AGENT_CLIENT]).await;
        let spawn = || {
            review_spawn(
                ids::AGENT_CLIENT,
                v1::SpawnAction::RequestReview,
                ids::NODE_MAP_VIEW,
            )
        };
        let old = submit_spawn(&daemon, spawn()).await.result.expect("old").id;
        let done = old.clone();
        daemon
            .host(move |tx| crate::mission::set_agent_state(tx, &done, AgentState::Done))
            .await
            .expect("host")
            .expect("mark done");
        let new = submit_spawn(&daemon, spawn()).await.result.expect("new").id;
        assert_ne!(new, old, "a done holder must be replaced, not reused");
        assert_eq!(
            submit_review_as(&daemon, &old, 1),
            Err(tonic::Code::PermissionDenied)
        );
        assert_eq!(
            submit_review_as(&daemon, &old, 2),
            Err(tonic::Code::PermissionDenied)
        );
        assert_eq!(submit_review_as(&daemon, &new, 2), Ok(()));
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn task_ref_review_spawn_queues_body_then_binding_notice() {
        let (daemon, dir) = seeded_daemon("spawn-review-task-ref");
        let stage_target = fresh_spawn("reviewer", 0, v1::SpawnAction::RequestReview)
            .meta
            .and_then(|meta| meta.target)
            .expect("target");
        let review = |task_ref: v1::Ref, head_sha: &str| {
            let mut request = fresh_spawn("reviewer", 0, v1::SpawnAction::RequestReview);
            request.lane_id = ids::NODE_MAP_VIEW.into();
            request.head_sha = head_sha.into();
            request.task_ref = Some(task_ref);
            request
        };
        let stage = || async {
            let request = stage_task(stage_target.clone(), "sealed body");
            let task = v1::Ref {
                kind: STAGED_BATCH_KIND.into(),
                id: request.batch_id.clone(),
                ..Default::default()
            };
            let receipt = daemon
                .submit(&crate::daemon::Actor::owner(), request)
                .await
                .expect("stage");
            assert_ne!(phase(&receipt), Some(v1::ReceiptPhase::Rejected));
            task
        };
        let first = submit_spawn(&daemon, review(stage().await, "sha-1")).await;
        assert_eq!(rejected_with(&first), None, "{first:?}");
        let reviewer = first.result.expect("reviewer ref").id;
        let second = submit_spawn(&daemon, review(stage().await, "sha-2")).await;
        assert_eq!(rejected_with(&second), None, "{second:?}");
        assert_eq!(second.result.expect("reviewer ref").id, reviewer);
        let (binding, queued) = daemon.read(|s| {
            (
                s.internal.agents[&reviewer].review_binding.clone(),
                thread_queue(s, &reviewer),
            )
        });
        let slot = binding.expect("review binding").review_slot_id;
        let lane = ids::NODE_MAP_VIEW;
        assert_eq!(
            queued,
            vec![
                "sealed body".to_owned(),
                format!(
                    "Review binding: lane_id={lane}, head_sha=sha-1, review_slot_id={slot}, review_round=1"
                ),
                "sealed body".to_owned(),
                format!(
                    "Review binding: lane_id={lane}, head_sha=sha-2, review_slot_id={slot}, review_round=2"
                ),
            ]
        );
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rollover_walks_past_a_gated_first_candidate_to_an_eligible_cold_one() {
        use crate::harness::session_store::{self as store, HandleState, test_support};
        let (daemon, dir) = seeded_daemon("rollover-gated-first");
        let receipt = submit_spawn(
            &daemon,
            fresh_spawn("implementer", 1, v1::SpawnAction::Implement),
        )
        .await;
        let child = receipt.result.expect("child ref").id;
        let agent = child.clone();
        let rolled = daemon
            .host(move |tx| {
                let route = v1::RouteTarget {
                    environment_id: ids::ENV_LOCAL.into(),
                    harness_key: ids::HARNESS_CLAUDE.into(),
                    model_key: ids::MODEL_CLAUDE_OPUS.into(),
                    pool_key: ids::POOL_CLAUDE.into(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                };
                let mut pin = tx.get::<v1::Pin>(&agent).cloned().expect("pin");
                pin.route = Some(route.clone());
                pin.account_key = ids::ACCOUNT_CLAUDE_TEAM.into();
                tx.put(pin);
                let mut spare = tx
                    .get::<v1::Account>(ids::ACCOUNT_CLAUDE_MAX)
                    .cloned()
                    .expect("claude-max");
                spare.r#ref = Some(tx.make_ref("accounts", "claude-zeta", 1));
                tx.put(spare);
                let meta = tx
                    .internal_ref()
                    .accounts
                    .get(ids::ACCOUNT_CLAUDE_MAX)
                    .cloned()
                    .expect("claude-max meta");
                tx.internal().accounts.insert("claude-zeta".into(), meta);
                let alternatives: Vec<String> =
                    ranked_accounts(tx.state(), ids::POOL_CLAUDE, now_ms(tx))
                        .into_iter()
                        .filter(|key| key != ids::ACCOUNT_CLAUDE_TEAM)
                        .collect();
                assert_eq!(alternatives.len(), 2, "{alternatives:?}");
                let key = crate::handoff::Route::new(&route, &alternatives[0]).session_key(&agent);
                store::put_handle(tx, &test_support::handle(&key, HandleState::Warm))
                    .expect("warm session on the first candidate");
                let mission_id = mission_of_agent(tx.state(), &agent).expect("mission");
                let mut mission = tx
                    .get::<v1::Mission>(&mission_id)
                    .cloned()
                    .expect("mission");
                mission.pause_phase = Some(v1::PausePhase::Paused as i32);
                tx.put(mission);
                Ok((alternatives, rollover(tx, &agent, None, "test")?))
            })
            .await
            .expect("host")
            .expect("rollover");
        let (alternatives, rolled) = rolled;
        let rolled = rolled.expect("an eligible candidate exists");
        assert_eq!(rolled.account_key, alternatives[1]);
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn automatic_rollover_stop_and_repin_never_reuse_a_generation_without_a_bearer() {
        for legacy_unmarked in [false, true] {
            let (daemon, dir) = seeded_daemon("rollover-stop-repin");
            let receipt = submit_spawn(
                &daemon,
                fresh_spawn("implementer", 1, v1::SpawnAction::Implement),
            )
            .await;
            let child = receipt.result.expect("child ref").id;
            let pin_of = |child: String| {
                daemon.read(move |s| s.tables.pins.get(&child).cloned().expect("pin"))
            };
            let first = pin_of(child.clone());
            let agent = child.clone();
            let rolled = daemon
                .host(move |tx| rollover(tx, &agent, None, "test"))
                .await
                .expect("host")
                .expect("rollover")
                .expect("tier one account");
            assert!(rolled.generation > first.generation, "{rolled:?}");
            let agent = child.clone();
            let repinned = daemon
                .host(move |tx| {
                    if legacy_unmarked {
                        tx.internal()
                            .agents
                            .get_mut(&agent)
                            .expect("meta")
                            .pin_high_water = 0;
                    }
                    release_pin(tx, &agent, RouteEventKind::Stopped, "explicit_stop")?;
                    let route = first.route.clone().expect("route");
                    pin_initial_route(tx, &agent, &route)
                })
                .await
                .expect("host")
                .expect("repin");
            assert!(
                repinned.generation > rolled.generation,
                "unmarked={legacy_unmarked}: {} reissued after {}",
                repinned.generation,
                rolled.generation
            );
            let agent = child.clone();
            let minted: i64 = daemon
                .query_ledger(move |conn| {
                    conn.query_row(
                        "SELECT COUNT(*) FROM agent_tokens WHERE agent_id = ?1",
                        [agent],
                        |row| row.get(0),
                    )
                    .map_err(Into::into)
                })
                .await
                .expect("count");
            assert_eq!(minted, 0, "the guarantee must not come from a bearer");
            drop(daemon);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn pin_generations_never_repeat_after_the_pin_is_recreated() {
        use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
        let (daemon, dir) = seeded_daemon("pin-generation");
        let receipt = submit_spawn(
            &daemon,
            fresh_spawn("implementer", 1, v1::SpawnAction::Implement),
        )
        .await;
        let child = receipt.result.expect("child ref").id;
        let authority = McpTokenAuthority::from_key([0x5a; 32]);
        let pin_of =
            |child: String| daemon.read(move |s| s.tables.pins.get(&child).cloned().expect("pin"));
        let mut generations = vec![pin_of(child.clone()).generation];
        for step in 0..2 {
            authority
                .mint_agent_token(
                    &daemon,
                    MintTokenSpec {
                        agent_id: child.clone(),
                        role_key: "implementer".into(),
                        mission_id: ids::MISSION_LIVE.into(),
                        owner_epoch: 1,
                        pin_generation: *generations.last().expect("generation"),
                    },
                )
                .await
                .expect("mint token");
            let prior = pin_of(child.clone());
            let agent = child.clone();
            let pin = daemon
                .host(move |tx| {
                    tx.remove::<v1::Pin>(&agent);
                    let route = prior.route.clone().expect("route");
                    if step == 0 {
                        pin_initial_route(tx, &agent, &route)
                    } else {
                        apply_manual_route_switch(
                            tx,
                            &agent,
                            route,
                            &prior.account_key,
                            ContextPolicy::default(),
                            RouteExecutionMode::LocalExecution,
                            None,
                            "test",
                        )
                    }
                })
                .await
                .expect("host")
                .expect("recreate pin");
            generations.push(pin.generation);
        }
        let mut unique = generations.clone();
        unique.dedup();
        assert_eq!(
            unique, generations,
            "pin generation repeated: {generations:?}"
        );
        assert!(
            generations.windows(2).all(|w| w[0] < w[1]),
            "{generations:?}"
        );
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn spawn_task_ref_queues_one_initial_message_and_never_orphans() {
        use crate::daemon::Actor;
        let dir = std::env::temp_dir().join(format!("akort-task-ref-{}", uuid::Uuid::now_v7()));
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open seeded daemon");
        let owner = Actor::owner();
        let spawn_target = v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            mission_id: Some(ids::MISSION_LIVE.into()),
            ..Default::default()
        };
        let stage = |actor: Actor, target: v1::Target| {
            let daemon = daemon.clone();
            async move {
                let request = stage_task(target, "do the thing");
                let task = v1::Ref {
                    kind: STAGED_BATCH_KIND.into(),
                    id: request.batch_id.clone(),
                    ..Default::default()
                };
                let receipt = daemon.submit(&actor, request).await.expect("stage");
                assert_ne!(
                    phase(&receipt),
                    Some(v1::ReceiptPhase::Rejected),
                    "{receipt:?}"
                );
                task
            }
        };
        let spawn_with = |task: v1::Ref, owned: usize, action: v1::SpawnAction| {
            let mut request = spawn_request("implementer", owned, action);
            request.meta.as_mut().expect("meta").client_request_id =
                uuid::Uuid::now_v7().to_string();
            request.meta.as_mut().expect("meta").device_id = "desktop-local".into();
            request.task_ref = Some(task);
            request
        };
        let snapshot = |task_id: String| {
            daemon.read(move |s| {
                (
                    s.tables.agents.len(),
                    s.tables.queue_items.len(),
                    s.internal
                        .staged_bindings
                        .get(&task_id)
                        .map(|b| b.target_key.clone()),
                )
            })
        };

        let other_target = v1::Target {
            mission_id: Some(ids::MISSION_SEARCH.into()),
            ..spawn_target.clone()
        };
        let denied = [
            (
                stage(owner.clone(), spawn_target.clone()).await,
                5,
                v1::SpawnAction::Implement,
                v1::IssueCode::SliceTooLarge,
            ),
            (
                stage(owner.clone(), other_target).await,
                1,
                v1::SpawnAction::Implement,
                v1::IssueCode::PermissionDenied,
            ),
            (
                stage(
                    Actor::owner_with("someone-else", "desktop-local"),
                    spawn_target.clone(),
                )
                .await,
                1,
                v1::SpawnAction::Implement,
                v1::IssueCode::PermissionDenied,
            ),
        ];
        for (task, owned, action, code) in denied {
            let before = snapshot(task.id.clone());
            let receipt = daemon
                .submit(&owner, spawn_with(task.clone(), owned, action))
                .await
                .expect("submit");
            assert_eq!(
                phase(&receipt),
                Some(v1::ReceiptPhase::Rejected),
                "{receipt:?}"
            );
            assert_eq!(
                receipt.issue.as_ref().and_then(|i| i.code),
                Some(code as i32),
                "{receipt:?}"
            );
            assert_eq!(snapshot(task.id), before, "denied spawn left an orphan");
        }

        let task = stage(owner.clone(), spawn_target.clone()).await;
        let receipt = daemon
            .submit(
                &owner,
                spawn_with(task.clone(), 1, v1::SpawnAction::Implement),
            )
            .await
            .expect("spawn");
        assert_ne!(
            phase(&receipt),
            Some(v1::ReceiptPhase::Rejected),
            "{receipt:?}"
        );
        let child = receipt.result.expect("child ref").id;
        let (thread, queued) = daemon.read({
            let child = child.clone();
            move |s| {
                let thread = s.tables.agents[&child].thread_id.clone();
                let queued: Vec<v1::QueueItem> = s
                    .tables
                    .queue_items
                    .values()
                    .filter(|item| item.thread_id == thread)
                    .cloned()
                    .collect();
                (thread, queued)
            }
        });
        assert_eq!(queued.len(), 1, "{queued:?}");
        assert_eq!(
            queued[0].message_ref.as_ref().map(|r| r.id.as_str()),
            Some(task.id.as_str())
        );
        assert_eq!(queued[0].text_preview, "do the thing");
        let child_target = v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            thread_id: Some(thread),
            entity_id: Some(child.clone()),
            ..Default::default()
        };
        assert_eq!(snapshot(task.id.clone()).2, Some(target_key(&child_target)));

        let promoted = daemon
            .submit(
                &owner,
                v1::SteerRequest {
                    meta: Some(v1::CommandMeta {
                        client_request_id: uuid::Uuid::now_v7().to_string(),
                        target: Some(child_target),
                        device_id: "desktop-local".into(),
                        ..Default::default()
                    }),
                    turn_id: format!("turn-{child}-1"),
                    method: Some(v1::SteerMethod::SendNow as i32),
                    message_ref: None,
                    promote_item_id: Some(ref_id(&queued[0].r#ref)),
                },
            )
            .await
            .expect("steer");
        assert_ne!(
            phase(&promoted),
            Some(v1::ReceiptPhase::Rejected),
            "{promoted:?}"
        );
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    pub(crate) async fn put_session(
        daemon: &AkortDaemon,
        agent_id: &str,
        state: crate::harness::session_store::HandleState,
    ) {
        use crate::harness::session_store::{LaunchMarker, SessionHandle, put_handle};
        let handle = SessionHandle {
            key: crate::harness::pool::SessionKey {
                agent_id: agent_id.into(),
                harness_key: "codex".into(),
                provider_key: "openai".into(),
                account_key: "acct-admission".into(),
            },
            external_session_id: Some("ext-admission".into()),
            state,
            process_gen: 1,
            session_gen: 1,
            resume_attempt_id: None,
            launch_marker: LaunchMarker::Idle,
            control_channel_uri: None,
            process_group_token: None,
            session_bind_token: None,
            last_delivered_ordinal: 0,
            last_activity_ms: 0,
            checkpoint_ref: None,
        };
        daemon
            .host(move |tx| put_handle(tx, &handle).map_err(|_| issue(IssueCode::Unsupported)))
            .await
            .expect("host")
            .expect("put handle");
    }

    struct Rig {
        dir: std::path::PathBuf,
        daemon: Arc<AkortDaemon>,
        agent: String,
        thread: String,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn idle_coordinator_rig(state: crate::harness::session_store::HandleState) -> Rig {
        let dir = std::env::temp_dir().join(format!("akort-admission-{}", uuid::Uuid::now_v7()));
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open seeded daemon");
        let agent = ids::AGENT_COORDINATOR.to_owned();
        let thread = daemon.read(|s| s.tables.agents[ids::AGENT_COORDINATOR].thread_id.clone());
        let (a, t) = (agent.clone(), thread.clone());
        daemon
            .host(move |tx| {
                let backlog: Vec<String> = tx
                    .rows::<v1::QueueItem>()
                    .iter()
                    .filter(|(_, item)| item.thread_id == t)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in backlog {
                    tx.remove::<v1::QueueItem>(&id);
                }
                let waves: Vec<String> = tx
                    .rows::<v1::Wave>()
                    .iter()
                    .filter(|(_, wave)| wave.parent_id == a)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in waves {
                    tx.remove::<v1::Wave>(&id);
                }
                set_agent_state(tx, &a, AgentState::Waiting)?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("idle coordinator");
        put_session(&daemon, &agent, state).await;
        Rig {
            dir,
            daemon,
            agent,
            thread,
        }
    }

    impl Rig {
        fn target(&self) -> v1::Target {
            v1::Target {
                environment_id: ids::ENV_LOCAL.into(),
                thread_id: Some(self.thread.clone()),
                entity_id: Some(self.agent.clone()),
                ..Default::default()
            }
        }

        async fn send(&self, actor: &crate::daemon::Actor, text: &str) -> (v1::Receipt, String) {
            let stage = stage_task(self.target(), text);
            let batch_id = stage.batch_id.clone();
            let staged = self.daemon.submit(actor, stage).await.expect("stage");
            assert_ne!(
                phase(&staged),
                Some(v1::ReceiptPhase::Rejected),
                "{staged:?}"
            );
            let receipt = self
                .daemon
                .submit(
                    actor,
                    v1::SendRequest {
                        meta: Some(v1::CommandMeta {
                            client_request_id: uuid::Uuid::now_v7().to_string(),
                            target: Some(self.target()),
                            device_id: "desktop-local".into(),
                            ..Default::default()
                        }),
                        message_ref: Some(v1::Ref {
                            kind: STAGED_BATCH_KIND.into(),
                            id: batch_id.clone(),
                            ..Default::default()
                        }),
                    },
                )
                .await
                .expect("send");
            (receipt, batch_id)
        }

        fn delivered(&self) -> Vec<String> {
            let thread = self.thread.clone();
            self.daemon.read(move |s| {
                s.tables
                    .transcript
                    .values()
                    .filter(|item| item.thread_id == thread)
                    .filter_map(|item| match &item.body {
                        Some(v1::transcript_item::Body::Text(text)) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect()
            })
        }
    }

    #[tokio::test]
    async fn send_while_hibernating_is_delivered_without_a_hold() {
        use crate::harness::session_store::HandleState;
        let rig = idle_coordinator_rig(HandleState::Hibernating).await;
        let mut expected = rig.delivered();
        let (receipt, _) = rig.send(&crate::daemon::Actor::owner(), "cold hello").await;
        assert_ne!(
            phase(&receipt),
            Some(v1::ReceiptPhase::Rejected),
            "{receipt:?}"
        );
        assert_ne!(
            receipt.result.as_ref().map(|r| r.kind.as_str()),
            Some("outbox")
        );
        expected.push("cold hello".into());
        assert_eq!(rig.delivered(), expected);
    }

    /// Agents mid-turn on one account, closed through the outage close as the turn ledger would.
    pub(crate) struct OutageRig {
        pub daemon: Arc<AkortDaemon>,
        pub dir: std::path::PathBuf,
        pub clock: Arc<ManualClock>,
        pub account: String,
        pub agents: Vec<String>,
    }

    impl Drop for OutageRig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    pub(crate) fn network_signal() -> crate::harness::ProviderSignal {
        crate::harness::ProviderSignal {
            network_failure: true,
            reason_code: "connect_refused".into(),
            ..Default::default()
        }
    }

    pub(crate) fn rate_signal(retry_after_ms: u64) -> crate::harness::ProviderSignal {
        crate::harness::ProviderSignal {
            http_status: Some(429),
            retry_after_ms: Some(retry_after_ms),
            reason_code: "rate_limited".into(),
            ..Default::default()
        }
    }

    pub(crate) fn quota_signal(
        resets_at: chrono::DateTime<chrono::Utc>,
    ) -> crate::harness::ProviderSignal {
        crate::harness::ProviderSignal {
            http_status: Some(429),
            quota_window: Some(crate::harness::QuotaWindowKind::FiveHour),
            resets_at: Some(resets_at),
            reason_code: "quota".into(),
            ..Default::default()
        }
    }

    pub(crate) fn attempt_of(agent: &str) -> crate::harness::pool::TurnAttempt {
        crate::harness::pool::TurnAttempt {
            intent_key: format!("send:{agent}:o1"),
            turn_id: format!("turn-{agent}-o1"),
            turn_generation: 1,
        }
    }

    impl OutageRig {
        pub(crate) async fn new(label: &str, agents: usize) -> Self {
            let dir = std::env::temp_dir().join(format!("akort-{label}-{}", uuid::Uuid::now_v7()));
            let clock = Arc::new(ManualClock::new(at(10, 50)));
            let daemon = AkortDaemon::open(
                DaemonConfig::new(&dir)
                    .with_clock(clock.clone())
                    .with_atlas_seed(),
            )
            .expect("open seeded daemon");
            let mut rig = Self {
                daemon,
                dir,
                clock,
                account: String::new(),
                agents: Vec::new(),
            };
            for _ in 0..agents {
                let receipt = submit_spawn(
                    &rig.daemon,
                    fresh_spawn("implementer", 1, v1::SpawnAction::Implement),
                )
                .await;
                let agent = receipt.result.expect("child ref").id;
                let shared = rig.account.clone();
                let (agent_id, account) = (agent.clone(), shared.clone());
                let account = rig
                    .daemon
                    .host(move |tx| {
                        let mut pin = tx.get::<v1::Pin>(&agent_id).cloned().expect("pin");
                        if !account.is_empty() {
                            pin.account_key = account;
                            tx.put(pin.clone());
                        }
                        let attempt = attempt_of(&agent_id);
                        let meta = tx.internal().agents.get_mut(&agent_id).expect("meta");
                        meta.turn_id = attempt.turn_id.clone();
                        meta.turn_generation = attempt.turn_generation;
                        meta.turn_settled = false;
                        meta.active_attempt = Some(crate::state::ActiveAttempt {
                            intent_key: attempt.intent_key.clone(),
                            turn_id: attempt.turn_id.clone(),
                            turn_generation: attempt.turn_generation,
                            kind: crate::state::AttemptKind::Send,
                            key: Default::default(),
                            session_gen: 1,
                            session_bind_token: "bind".into(),
                            pin_generation: pin.generation,
                            phase: crate::state::AttemptPhase::Accepted {
                                provider_turn_id: None,
                            },
                        });
                        set_agent_state(tx, &agent_id, AgentState::Running)?;
                        Ok(pin.account_key)
                    })
                    .await
                    .expect("host")
                    .expect("start turn");
                rig.account = account;
                rig.agents.push(agent);
            }
            rig
        }

        pub(crate) async fn close(
            &self,
            agent: &str,
            signal: crate::harness::ProviderSignal,
        ) -> Result<(), crate::error::Rejection> {
            let agent = agent.to_owned();
            self.daemon
                .host(move |tx| {
                    let pin_generation = tx.get::<v1::Pin>(&agent).expect("pin").generation;
                    let attempt = attempt_of(&agent);
                    outage_terminal_in_tx(
                        tx,
                        &crate::harness::settle::OutageClose {
                            agent_id: &agent,
                            attempt: &attempt,
                            pin_generation,
                            signal: &signal,
                        },
                    )
                })
                .await
                .expect("host")
        }

        pub(crate) async fn recover(&self, proof: ProofClass, epoch: u64) -> Recovery {
            let account = self.account.clone();
            self.daemon
                .host(move |tx| recover_account_in_tx(tx, &account, proof, epoch))
                .await
                .expect("host")
                .expect("recover")
        }

        pub(crate) fn epoch(&self) -> u64 {
            self.daemon
                .read(|state| account_probe_epoch(state, &self.account))
        }

        pub(crate) fn meta(&self, agent: &str) -> AgentMeta {
            self.daemon
                .read(|state| state.internal.agents.get(agent).cloned().expect("meta"))
        }

        pub(crate) fn agent(&self, agent: &str) -> v1::Agent {
            self.daemon
                .read(|state| state.get::<v1::Agent>(agent).cloned().expect("agent"))
        }

        pub(crate) fn account_row(&self) -> v1::Account {
            self.daemon.read(|state| {
                state
                    .get::<v1::Account>(&self.account)
                    .cloned()
                    .expect("account")
            })
        }

        pub(crate) fn resume_wakes(&self, agent: &str) -> usize {
            self.meta(agent)
                .system_inbox
                .iter()
                .filter(|wake| wake.key.starts_with("outage-resumed:"))
                .count()
        }
    }

    fn resumed(recovery: &Recovery) -> Vec<String> {
        match recovery {
            Recovery::Applied { resumed, .. } => resumed.clone(),
            Recovery::Stale => panic!("stale recovery"),
        }
    }

    #[tokio::test]
    async fn pending_route_kept_through_outage_close() {
        let rig = OutageRig::new("outage-close-pending", 1).await;
        let agent = rig.agents[0].clone();
        let pending = PendingRouteSwitch {
            route_bytes: Vec::new(),
            account_key: None,
            context_policy: 0,
            requested_generation: 0,
            command_id: "route-1".into(),
            actor: String::new(),
            device_id: String::new(),
            target_bytes: Vec::new(),
        };
        let (id, kept) = (agent.clone(), pending.clone());
        rig.daemon
            .host(move |tx| {
                let meta = tx.internal().agents.get_mut(&id).expect("meta");
                meta.pending_route = Some(kept);
                meta.failback_pending = true;
                Ok(())
            })
            .await
            .expect("host")
            .expect("arm pending route");
        let pin_before = rig.daemon.read(|s| s.tables.pins[&agent].clone());
        let epoch = rig.epoch();
        rig.close(&agent, network_signal()).await.expect("close");
        let meta = rig.meta(&agent);
        assert_eq!(
            meta.pending_route,
            Some(pending),
            "an outage is not an affirmative settle"
        );
        assert!(meta.failback_pending);
        assert!(meta.turn_settled);
        assert_eq!(meta.active_attempt, None);
        assert!(matches!(
            meta.hold.as_ref().map(|hold| &hold.reason),
            Some(crate::state::HoldReason::Outage { account, class, .. })
                if *account == rig.account && *class == ErrorClass::TransientNetwork as i32
        ));
        let agent_row = rig.agent(&agent);
        assert_eq!(agent_state(&agent_row), Some(AgentState::Waiting));
        assert!(agent_row.overlay.is_some());
        assert_eq!(rig.epoch(), epoch + 1);
        assert_eq!(
            rig.daemon.read(|s| s.tables.pins[&agent].clone()),
            pin_before
        );
        assert_eq!(
            account_health(&rig.account_row()),
            Some(AccountHealth::Unhealthy)
        );
    }

    #[tokio::test]
    async fn stale_probe_epoch_rejected_and_resume_wakes_once() {
        let rig = OutageRig::new("outage-stale-epoch", 1).await;
        let agent = rig.agents[0].clone();
        let before = rig.epoch();
        rig.close(&agent, network_signal()).await.expect("close");
        assert_eq!(
            rig.recover(ProofClass::Network, before).await,
            Recovery::Stale
        );
        assert!(
            rig.meta(&agent).hold.is_some(),
            "a stale proof resumes nothing"
        );
        assert_eq!(rig.resume_wakes(&agent), 0);
        let recovery = rig.recover(ProofClass::Network, rig.epoch()).await;
        assert_eq!(
            recovery,
            Recovery::Applied {
                resumed: vec![agent.clone()],
                green: true
            }
        );
        assert_eq!(rig.meta(&agent).hold, None);
        assert!(rig.agent(&agent).overlay.is_none());
        assert_eq!(
            account_health(&rig.account_row()),
            Some(AccountHealth::Healthy)
        );
        assert_eq!(
            resumed(&rig.recover(ProofClass::Network, rig.epoch()).await),
            Vec::<String>::new()
        );
        assert_eq!(rig.resume_wakes(&agent), 1);
    }

    #[tokio::test]
    async fn quota_hold_waits_for_reset_not_probe() {
        let rig = OutageRig::new("outage-quota-reset", 1).await;
        let agent = rig.agents[0].clone();
        let reset = at(11, 50);
        rig.close(&agent, quota_signal(reset)).await.expect("close");
        assert_eq!(
            account_status(&rig.account_row()),
            Some(Status::AccountStatusCooldown)
        );
        let epoch = rig.epoch();
        assert!(resumed(&rig.recover(ProofClass::Network, epoch).await).is_empty());
        assert!(resumed(&rig.recover(ProofClass::Timer, epoch).await).is_empty());
        assert!(rig.meta(&agent).hold.is_some());
        rig.clock.set(reset);
        assert_eq!(
            resumed(&rig.recover(ProofClass::Timer, epoch).await),
            vec![agent.clone()]
        );
        assert_eq!(
            account_status(&rig.account_row()),
            Some(Status::AccountStatusActive)
        );
    }

    #[tokio::test]
    async fn explicit_quota_without_reset_stays_held_until_owner() {
        let rig = OutageRig::new("outage-quota-no-reset", 1).await;
        let agent = rig.agents[0].clone();
        let spend_limit = crate::harness::ProviderSignal {
            http_status: Some(429),
            quota_window: Some(crate::harness::QuotaWindowKind::Weekly),
            reason_code: "codex:apiKeySpendLimitExceeded".into(),
            ..Default::default()
        };
        rig.close(&agent, spend_limit).await.expect("close");
        assert!(matches!(
            rig.meta(&agent).hold.map(|hold| hold.reason),
            Some(crate::state::HoldReason::Outage { class, resets_at: None, retry_after_until_ms: None, .. })
                if class == ErrorClass::MacroQuotaExhausted as i32
        ));
        assert_ne!(
            account_status(&rig.account_row()),
            Some(Status::AccountStatusCooldown),
            "no reset evidence, no cooldown"
        );
        rig.clock.advance(chrono::Duration::days(8));
        assert!(resumed(&rig.recover(ProofClass::Timer, rig.epoch()).await).is_empty());
        assert!(resumed(&rig.recover(ProofClass::Network, rig.epoch()).await).is_empty());
        assert!(
            rig.meta(&agent).hold.is_some(),
            "only an Owner resume releases it"
        );
    }

    #[tokio::test]
    async fn mixed_network_and_quota_holds_one_account() {
        let rig = OutageRig::new("outage-mixed", 2).await;
        let (net, rate) = (rig.agents[0].clone(), rig.agents[1].clone());
        rig.close(&net, network_signal())
            .await
            .expect("network close");
        rig.close(&rate, rate_signal(30_000))
            .await
            .expect("rate close");
        rig.clock.advance(chrono::Duration::seconds(30));
        let recovery = rig.recover(ProofClass::Network, rig.epoch()).await;
        assert_eq!(resumed(&recovery), vec![net.clone()]);
        assert!(
            rig.meta(&rate).hold.is_some(),
            "a reachability proof never resumes a rate hold"
        );
        assert!(
            rig.agent(&rate).overlay.is_some(),
            "green never clears a held overlay"
        );
        assert_eq!(rig.resume_wakes(&rate), 0);
        assert_eq!(
            resumed(&rig.recover(ProofClass::Timer, rig.epoch()).await),
            vec![rate.clone()]
        );
    }

    #[tokio::test]
    async fn green_waits_for_every_network_hold() {
        let rig = OutageRig::new("outage-green-gate", 2).await;
        let (held, other) = (rig.agents[0].clone(), rig.agents[1].clone());
        rig.close(&held, network_signal()).await.expect("close");
        let account = rig.account.clone();
        rig.daemon
            .host(move |tx| report_green(tx, &account))
            .await
            .expect("host")
            .expect("green");
        assert_eq!(
            account_health(&rig.account_row()),
            Some(AccountHealth::Unhealthy)
        );
        assert!(rig.meta(&held).hold.is_some());
        assert!(rig.agent(&held).overlay.is_some());
        assert!(rig.meta(&other).hold.is_none());
    }

    /// Claims `agent`'s Send at `claim_generation` and turns its attempt back into the reservation a delivery holds.
    async fn claim_reserved(rig: &OutageRig, agent: &str, claim_generation: i64) {
        let agent = agent.to_owned();
        rig.daemon
            .host(move |tx| {
                tx.sql
                    .execute(
                        "INSERT INTO outbox (intent_key, kind, payload, state, claim_generation, created_cursor, target_kind, target_id)
                         VALUES (?1, ?2, x'7B7D', 'claimed', ?3, 0, 'agents', ?4)",
                        params![
                            attempt_of(&agent).intent_key,
                            crate::mission::OUTBOX_KIND_SEND,
                            claim_generation,
                            agent
                        ],
                    )
                    .map_err(|_| issue(IssueCode::Unsupported))?;
                let meta = tx.internal().agents.get_mut(&agent).expect("meta");
                if let Some(active) = meta.active_attempt.as_mut() {
                    active.phase = crate::state::AttemptPhase::Reserved;
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("claim");
    }

    async fn refuse(
        rig: &OutageRig,
        agent: &str,
        claim_generation: u64,
        pin_offset: u64,
        signal: crate::harness::ProviderSignal,
    ) -> bool {
        let agent = agent.to_owned();
        rig.daemon
            .host(move |tx| {
                let pin_generation =
                    tx.get::<v1::Pin>(&agent).expect("pin").generation + pin_offset;
                let attempt = attempt_of(&agent);
                let claim = crate::harness::session_store::OutboxClaim {
                    intent_key: attempt.intent_key.clone(),
                    claim_generation,
                };
                outage_rejected_in_tx(tx, &agent, &claim, &attempt, pin_generation, &signal)
            })
            .await
            .expect("host")
            .expect("refuse")
    }

    async fn outbox_state(rig: &OutageRig, agent: &str) -> String {
        let key = attempt_of(agent).intent_key;
        rig.daemon
            .host(move |tx| {
                tx.sql
                    .query_row(
                        "SELECT state FROM outbox WHERE intent_key = ?1",
                        [key],
                        |row| row.get(0),
                    )
                    .map_err(|_| issue(IssueCode::Unsupported))
            })
            .await
            .expect("host")
            .expect("state")
    }

    #[tokio::test]
    async fn stale_refusals_leave_the_new_owner_untouched() {
        let rig = OutageRig::new("outage-refusal-fences", 3).await;
        let (moved, regranted, accepted) = (
            rig.agents[0].clone(),
            rig.agents[1].clone(),
            rig.agents[2].clone(),
        );
        for agent in [&moved, &regranted, &accepted] {
            claim_reserved(&rig, agent, 2).await;
        }
        let id = accepted.clone();
        rig.daemon
            .host(move |tx| {
                let meta = tx.internal().agents.get_mut(&id).expect("meta");
                meta.active_attempt.as_mut().expect("attempt").phase =
                    crate::state::AttemptPhase::Accepted {
                        provider_turn_id: None,
                    };
                Ok(())
            })
            .await
            .expect("host")
            .expect("accept");
        let epoch = rig.epoch();
        assert!(
            !refuse(&rig, &moved, 2, 1, rate_signal(30_000)).await,
            "moved pin"
        );
        assert!(
            !refuse(&rig, &regranted, 1, 0, rate_signal(30_000)).await,
            "regranted claim"
        );
        assert!(
            !refuse(&rig, &accepted, 2, 0, rate_signal(30_000)).await,
            "accepted, not reserved"
        );
        for agent in [&moved, &regranted, &accepted] {
            let meta = rig.meta(agent);
            assert_eq!(meta.hold, None, "{agent}");
            assert!(
                meta.active_attempt.is_some(),
                "{agent}: the owner's attempt is kept"
            );
            assert_eq!(outbox_state(&rig, agent).await, "claimed", "{agent}");
            assert!(rig.agent(agent).overlay.is_none(), "{agent}");
        }
        assert_eq!(rig.epoch(), epoch);
        let fresh = moved.clone();
        assert!(
            refuse(&rig, &fresh, 2, 0, rate_signal(30_000)).await,
            "a current refusal holds"
        );
        assert_eq!(outbox_state(&rig, &fresh).await, "pending");
        assert_eq!(rig.meta(&fresh).active_attempt, None);
    }

    #[tokio::test]
    async fn out_of_range_retry_after_is_no_evidence() {
        let rig = OutageRig::new("outage-retry-range", 1).await;
        let agent = rig.agents[0].clone();
        rig.close(&agent, rate_signal(u64::MAX))
            .await
            .expect("an unrepresentable wait never panics the writer");
        assert!(matches!(
            rig.meta(&agent).hold.map(|hold| hold.reason),
            Some(crate::state::HoldReason::Outage {
                retry_after_until_ms: None,
                ..
            })
        ));
        assert!(rig.agent(&agent).overlay.is_some());
        rig.clock.advance(chrono::Duration::days(30));
        assert!(
            resumed(&rig.recover(ProofClass::Timer, rig.epoch()).await).is_empty(),
            "no evidence: held until the Owner"
        );
        let id = agent.clone();
        let reported = rig
            .daemon
            .host(move |tx| {
                let pin = tx.get::<v1::Pin>(&id).expect("pin").generation;
                report_provider_error(
                    tx,
                    &id,
                    pin,
                    &v1::ProviderError {
                        class: Some(ErrorClass::MicroRateLimit as i32),
                        retry_after_ms: Some(i64::MAX as u64),
                        ..Default::default()
                    },
                )
            })
            .await;
        assert!(reported.is_ok(), "{reported:?}");
        let near = rig.daemon.now();
        assert_eq!(
            retry_at(near, Some(1_000)),
            RetryAt::At(near + chrono::Duration::seconds(1))
        );
        assert_eq!(retry_at(near, Some(u64::MAX)), RetryAt::OutOfRange);
        assert_eq!(retry_at(near, Some(i64::MAX as u64)), RetryAt::OutOfRange);
        assert_eq!(retry_at(near, None), RetryAt::Absent);
    }

    #[test]
    fn resume_text_is_extractive_and_small() {
        let hold = OutageHold {
            agent_id: "a".into(),
            account: "x".repeat(10_000),
            class: ErrorClass::ProviderOutage,
            proof: ProofClass::Network,
            deadline_ms: None,
            since_ms: at(10, 50).timestamp_millis(),
        };
        let text = outage_resume_text(&hold, ProofClass::Network, at(11, 0));
        assert!(text.len() < 4_000, "{}", text.len());
        assert!(text.contains("PROVIDER_OUTAGE"), "{text}");
        assert!(text.contains("2026-12-05T10:50:00Z"), "{text}");
    }

    #[tokio::test]
    async fn spawn_enforces_mission_active_agent_cap_and_recovers_after_stop() {
        let (daemon, dir) = seeded_daemon("mission-active-cap");
        // Spawn one warm reviewer first so we can prove warm slot reuse still succeeds at the cap.
        let mut review_req = fresh_spawn("reviewer", 0, v1::SpawnAction::RequestReview);
        let mission_id = review_req
            .meta
            .as_ref()
            .and_then(|m| m.target.as_ref())
            .and_then(|t| t.mission_id.clone())
            .expect("spawn target mission_id");
        let initial_active = daemon.read(|state| mission_active_agent_count(state, &mission_id));
        assert!(
            initial_active < MAX_ACTIVE_AGENTS_PER_MISSION,
            "seeded mission already at cap ({initial_active})"
        );
        review_req.lane_id = ids::NODE_MAP_VIEW.into();
        review_req.head_sha = "sha-cap-1".into();
        review_req.review_slot_id = "slot-cap-reuse".into();
        review_req.task_text = Some("Round 1 review".into());
        let review_receipt = submit_spawn(&daemon, review_req).await;
        assert_eq!(rejected_with(&review_receipt), None, "{review_receipt:?}");
        let reviewer_id = review_receipt.result.expect("reviewer ref").id;

        // Fill the remaining active slots up to MAX_ACTIVE_AGENTS_PER_MISSION.
        let mut spawned = Vec::new();
        let active_after_review =
            daemon.read(|state| mission_active_agent_count(state, &mission_id));
        for idx in active_after_review..MAX_ACTIVE_AGENTS_PER_MISSION {
            let mut req = fresh_spawn("implementer", 1, v1::SpawnAction::Implement);
            req.task_text = Some(format!("cap filler {idx}"));
            let receipt = submit_spawn(&daemon, req).await;
            assert_eq!(
                rejected_with(&receipt),
                None,
                "slot {idx} should succeed: {receipt:?}"
            );
            spawned.push(receipt.result.expect("child ref").id);
        }
        assert_eq!(
            daemon.read(|state| mission_active_agent_count(state, &mission_id)),
            MAX_ACTIVE_AGENTS_PER_MISSION
        );

        // Next brand-new spawn must be rejected fail-closed with GateBlocked + blocker_count.
        let mut overflow = fresh_spawn("implementer", 1, v1::SpawnAction::Implement);
        overflow.task_text = Some("should be blocked by cap".into());
        let blocked = submit_spawn(&daemon, overflow).await;
        assert_eq!(
            rejected_with(&blocked),
            Some(IssueCode::GateBlocked),
            "{blocked:?}"
        );
        assert_eq!(
            blocked.issue.as_ref().and_then(|i| i.blocker_count),
            Some(MAX_ACTIVE_AGENTS_PER_MISSION)
        );

        // Reusing the warm reviewer slot does not allocate a new agent, so it stays allowed at cap.
        let mut reuse_req = fresh_spawn("reviewer", 0, v1::SpawnAction::RequestReview);
        reuse_req.lane_id = ids::NODE_MAP_VIEW.into();
        reuse_req.head_sha = "sha-cap-2".into();
        reuse_req.review_slot_id = "slot-cap-reuse".into();
        reuse_req.task_text = Some("Round 2 review".into());
        let reused = submit_spawn(&daemon, reuse_req).await;
        assert_eq!(rejected_with(&reused), None, "{reused:?}");
        assert_eq!(reused.result.expect("reused reviewer").id, reviewer_id);

        // Stopping one active agent frees a slot and unblocks a subsequent spawn.
        let victim = spawned.pop().expect("at least one spawned implementer");
        let stop_receipt = daemon
            .submit(
                &crate::daemon::Actor::owner(),
                v1::StopAgentRequest {
                    meta: Some(v1::CommandMeta {
                        client_request_id: uuid::Uuid::now_v7().to_string(),
                        device_id: "desktop-local".into(),
                        target: Some(v1::Target {
                            environment_id: ids::ENV_LOCAL.into(),
                            entity_id: Some(victim),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("stop agent");
        assert_eq!(
            phase(&stop_receipt),
            Some(v1::ReceiptPhase::Completed),
            "{stop_receipt:?}"
        );
        assert_eq!(
            daemon.read(|state| mission_active_agent_count(state, &mission_id)),
            MAX_ACTIVE_AGENTS_PER_MISSION - 1
        );

        let mut recovered = fresh_spawn("implementer", 1, v1::SpawnAction::Implement);
        recovered.task_text = Some("spawn after slot released".into());
        let ok = submit_spawn(&daemon, recovered).await;
        assert_eq!(rejected_with(&ok), None, "{ok:?}");
        assert_eq!(
            daemon.read(|state| mission_active_agent_count(state, &mission_id)),
            MAX_ACTIVE_AGENTS_PER_MISSION
        );

        let _ = std::fs::remove_dir_all(dir);
    }
}
