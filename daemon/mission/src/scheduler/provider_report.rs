use akort_proto::v1;
use akort_proto::v1::{
    AccountHealth, AccountLifecycleStatus as Status, ErrorClass, FailbackPolicy,
};

use super::accounts::{ErrorOutcome, Reaction, react, source_enabled};
use super::outage::{
    cool_account, mark_outage_since, network_hold_remains, retry_at, throttle_account,
};
use super::overlay::{clear_overlay, set_overlay};
use super::policy::{failback_mode, policy_id};
use super::review_family::{cross_family_route_recovered, waits_on_cross_family_quota};
use super::rollover::rollover;
use crate::capacity::{InFlight, now_ms};
use crate::clock::{from_ts, ts};
use crate::error::not_found;
use crate::mission::{blockers, bump, enum_field, mission_of_agent, refresh_mission};
use crate::state::account_status;
use crate::storage::Tx;

/// The outage failover threshold of one of `policy`'s triggers; a stored value no write accepts never fails over.
pub(super) fn outage_threshold_secs(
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
/// An account without a source is refused: nothing may run on it, so nothing about it recovers.
#[doc(hidden)]
pub fn report_green(
    tx: &mut Tx,
    account_key: &str,
) -> Result<Vec<String>, crate::error::Rejection> {
    let mut account = tx
        .get::<v1::Account>(account_key)
        .cloned()
        .ok_or_else(not_found)?;
    if source_enabled(tx, account_key)?.is_none() {
        return Err(not_found());
    }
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
                && !cross_family_route_recovered(tx, &in_flight, agent_id)?
        {
            continue;
        }
        clear_overlay(tx, agent_id);
    }
    if !active_after || network_held {
        return Ok(Vec::new());
    }
    blockers::account_freed(tx, account_key, None);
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
