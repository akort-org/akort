use akort_proto::v1;
use akort_proto::v1::{AccountHealth, ErrorClass, IssueCode};

use super::credential::login_rejected;
use super::review_family::{cross_family_ok, cross_family_wait, no_account, reviewer_author};
use super::waiting::{account_label, account_wait_reason, unsupported_binding_reason};
use crate::capacity::{InFlight, account_admits, now_ms, tx_state_dir};
use crate::error::{invalid, issue, not_found};
use crate::mission::blockers;
use crate::routing::governance;
use crate::spawn_admission::reject_reason_rejection;
use crate::state::{AccountMeta, DaemonState, account_health};
use crate::storage::Tx;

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

pub(super) fn used_fraction(state: &DaemonState, account_key: &str) -> f64 {
    state
        .tables
        .quotas
        .values()
        .filter(|quota| quota.account_key == account_key)
        .map(|quota| quota.used_fraction)
        .fold(0.0, f64::max)
}

pub(super) fn pin_count(state: &DaemonState, account_key: &str) -> usize {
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

/// Reports an account without a source, which nothing may use.
pub(super) fn report_missing_source(account_id: &str) {
    tracing::error!(
        code = "account_without_source",
        account_id,
        "an account has no account source; it is refused"
    );
}

/// The account's source; a missing one is reported.
fn account_source(
    tx: &Tx,
    account_id: &str,
) -> Result<Option<crate::routing::accounts::AccountSource>, crate::error::Rejection> {
    let source = crate::routing::accounts::get(tx.sql, account_id).map_err(pool_error)?;
    if source.is_none() {
        report_missing_source(account_id);
    }
    Ok(source)
}

/// Whether the account's source is on; `None`, and reported, when it has none.
pub(super) fn source_enabled(
    tx: &Tx,
    account_id: &str,
) -> Result<Option<bool>, crate::error::Rejection> {
    Ok(account_source(tx, account_id)?.map(|source| source.enabled))
}

/// Whether an agent of its harness can use `source`; one that cannot is reported as skipped.
fn supports_binding(source: &crate::routing::accounts::AccountSource) -> bool {
    let Some(kind) = crate::routing::accounts::unsupported_binding(source) else {
        return true;
    };
    tracing::warn!(
        code = "account_binding_unsupported",
        account_id = %source.account_id,
        kind,
        "an account no agent of its harness can use yet is skipped"
    );
    false
}

/// Reports every account of `route`'s pool that has no row of `provider`, once per call.
fn report_pool_without_sources(
    tx: &Tx,
    route: &v1::RouteTarget,
    provider: &str,
) -> Result<(), crate::error::Rejection> {
    let sources: std::collections::HashSet<String> =
        crate::routing::accounts::list(tx.sql, provider)
            .map_err(pool_error)?
            .into_iter()
            .map(|source| source.account_id)
            .collect();
    for (key, meta) in &tx.internal_ref().accounts {
        let of_route = meta.pool_key == route.pool_key
            && tx
                .get::<v1::Account>(key)
                .is_some_and(|account| account.harness_key == route.harness_key);
        if of_route && !sources.contains(key) {
            report_missing_source(key);
        }
    }
    Ok(())
}

/// [`ranked_accounts`] without those whose source is missing, disabled or unusable for a CLI agent.
#[doc(hidden)]
pub fn sourced_ranked_accounts(
    tx: &Tx,
    in_flight: &InFlight,
    pool_key: &str,
) -> Result<Vec<String>, crate::error::Rejection> {
    let mut accounts = Vec::new();
    for key in ranked_accounts(tx.state(), in_flight, pool_key, now_ms(tx)) {
        match account_source(tx, &key)? {
            Some(source) if !source.enabled => {
                tracing::debug!(account_id = %key, "a disabled account source is skipped")
            }
            Some(_) if login_rejected(tx, &key) => {
                tracing::debug!(account_id = %key, "an account whose login was rejected is skipped")
            }
            Some(source) if supports_binding(&source) => accounts.push(key),
            _ => {}
        }
    }
    Ok(accounts)
}

/// [`admitting_accounts`] without those known not to serve the route's model; those that listed it come first.
pub(super) fn route_accounts(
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

/// Admitting accounts of `route`'s pool in `account_sources` pick order (F503-verified, CLIProxy cooldowns skipped).
/// An account without a source is reported and never picked.
pub(super) fn admitting_accounts(
    tx: &Tx,
    in_flight: &InFlight,
    route: &v1::RouteTarget,
    leaving: Option<&str>,
    agent_id: Option<&str>,
) -> Result<Vec<String>, crate::error::Rejection> {
    use crate::routing::accounts::{self, AccountError, PoolDecision};
    let now = now_ms(tx);
    let provider = accounts::provider_for_harness(&route.harness_key);
    report_pool_without_sources(tx, route, provider)?;
    let state_dir = tx_state_dir(tx);
    let now_secs = tx.now.timestamp();
    let verdicts = std::cell::RefCell::new(std::collections::HashMap::<String, bool>::new());
    let eligible = |source: &accounts::AccountSource| {
        if let Some(&known) = verdicts.borrow().get(&source.account_id) {
            return known;
        }
        let verdict = leaving != Some(source.account_id.as_str())
            && tx
                .internal_ref()
                .accounts
                .get(&source.account_id)
                .is_some_and(|meta| meta.pool_key == route.pool_key)
            && !login_rejected(tx, &source.account_id)
            && account_admits(tx.state(), in_flight, &source.account_id, now)
            && supports_binding(source)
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
    Ok(ordered)
}

pub(super) fn resolve_route_account(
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
            let model = &target_route.model_key;
            let Some(source) = account_source(tx, key)? else {
                let reason = governance::RejectReason::AccountNotRegistered;
                let why = account_wait_reason(tx, key, model, &reason);
                return Err(reject_reason_rejection(reason).with_reason(&why));
            };
            let admitted = admitting_accounts(tx, &in_flight, target_route, None, None)?
                .iter()
                .any(|admitted| admitted == key);
            let why = if let Some(kind) = crate::routing::accounts::unsupported_binding(&source) {
                unsupported_binding_reason(tx, key, kind)
            } else if account.sign_in_required.is_some() {
                let label = account_label(tx, key);
                format!(
                    "the provider rejected the login of account {label}. Sign in to {label} again, or choose another account for this agent."
                )
            } else if !admitted {
                let reason = governance::RejectReason::AccountIneligible;
                account_wait_reason(tx, key, model, &reason)
            } else if !crate::routing::accounts::usable::may_serve(tx.state(), key, target_route) {
                let label = account_label(tx, key);
                format!(
                    "account {label} does not offer {model}. Choose another model or account for this agent."
                )
            } else {
                return Ok(key.to_owned());
            };
            let author = reviewer_author(tx.state(), agent_id);
            Err(cross_family_wait(tx.state(), author.as_deref())
                .unwrap_or_else(|| issue(IssueCode::GateBlocked).with_reason(&why)))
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
    let window = meta.aimd_window;
    blockers::account_freed(tx, account_key, None);
    Ok(window)
}
