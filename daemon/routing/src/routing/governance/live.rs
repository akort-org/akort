use super::*;

/// Live dispatch facts read from the daemon projection inside the caller's Tx, including local-v1 endpoints.
#[doc(hidden)]
pub struct DaemonLiveState<'a> {
    pub state: &'a DaemonState,
    pub in_flight: &'a InFlight,
    pub now_ms: i64,
}

impl LiveDispatchState for DaemonLiveState<'_> {
    fn account(&self, account_id: &str) -> LiveAccount {
        live_account_from_state(self.state, account_id, self.now_ms, Some(self.in_flight))
    }
}

/// Existing-pin dispatch facts: slot and AIMD admissions gate new pins only, not warm delivery.
#[doc(hidden)]
pub struct DispatchLiveState<'a> {
    pub state: &'a DaemonState,
    pub now_ms: i64,
}

impl LiveDispatchState for DispatchLiveState<'_> {
    fn account(&self, account_id: &str) -> LiveAccount {
        live_account_from_state(self.state, account_id, self.now_ms, None)
    }
}

fn live_account_from_state(
    state: &DaemonState,
    account_id: &str,
    now_ms: i64,
    new_pin: Option<&InFlight>,
) -> LiveAccount {
    let eligible = match new_pin {
        None => crate::capacity::account_dispatch_eligible(state, account_id, now_ms),
        Some(in_flight) => crate::capacity::account_admits(state, in_flight, account_id, now_ms),
    };
    let mut any_quota = false;
    let mut worst_used = 0.0_f64;
    for quota in state
        .tables
        .quotas
        .values()
        .filter(|quota| quota.account_key == account_id)
    {
        any_quota = true;
        worst_used = worst_used.max(quota.used_fraction);
    }
    let (remaining_quota_pct, sub_percent_remaining) =
        remaining_quota(any_quota.then_some(worst_used));
    let endpoint_fingerprint = state
        .get::<v1::Account>(account_id)
        .filter(|account| account.harness_key == LOCAL_V1_ADAPTER)
        .and_then(|_| state.internal.accounts.get(account_id)?.endpoint.as_ref())
        .map(endpoint_fingerprint);
    LiveAccount {
        eligible,
        remaining_quota_pct,
        sub_percent_remaining,
        endpoint_fingerprint,
    }
}

/// F556: whole remaining percent, floored so it never rounds up past a quota floor; under 1% left reads `(Some(0), true)`.
pub(super) fn remaining_quota(worst_used: Option<f64>) -> (Option<u8>, bool) {
    let Some(used) = worst_used else {
        return (None, false);
    };
    let used = used.clamp(0.0, 1.0);
    if used >= 1.0 {
        return (Some(0), false);
    }
    let remaining = (1.0 - used) * 100.0;
    // Only IEEE-754 subtraction noise (1 - 0.93 = 6.99…99e-2) snaps up; real sub-whole headroom stays floored.
    let snapped = remaining.round();
    let whole = if (remaining - snapped).abs() < 1e-10 {
        snapped
    } else {
        remaining.floor()
    };
    if whole < 1.0 {
        (Some(0), true)
    } else {
        (Some(whole as u8), false)
    }
}

fn account_error(error: AccountError) -> GovernanceError {
    match error {
        AccountError::Sql(error) => GovernanceError::Db(error),
        other => {
            tracing::error!(%other, "account source read failed");
            GovernanceError::Db(rusqlite::Error::InvalidQuery)
        }
    }
}

/// Live eligibility, also refused when the account's `account_sources` row is disabled; `Err` without a usable row.
pub(super) fn live_account(
    sql: &Connection,
    live: &dyn LiveDispatchState,
    account_id: &str,
) -> Result<Result<LiveAccount, RejectReason>, GovernanceError> {
    let Some(source) = accounts::get(sql, account_id).map_err(account_error)? else {
        tracing::error!(
            code = "account_without_source",
            %account_id,
            "dispatch refused: the account has no source row"
        );
        return Ok(Err(RejectReason::AccountNotRegistered));
    };
    if let Some(kind) = accounts::unsupported_binding(&source) {
        let provider = akort_proto::ACCOUNT_PROVIDERS
            .into_iter()
            .find(|provider| *provider == source.provider);
        let harness = provider.map_or("CLI", accounts::harness_for_provider);
        tracing::warn!(
            code = "account_binding_unsupported",
            %account_id,
            kind,
            harness,
            "dispatch refused: no agent of this harness can run on the account's binding"
        );
        return Ok(Err(RejectReason::UnsupportedBinding { kind, harness }));
    }
    let mut account = live.account(account_id);
    account.eligible &= source.enabled;
    Ok(Ok(account))
}

#[cfg(test)]
mod eligibility_tests;
