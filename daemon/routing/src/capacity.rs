use akort_proto::v1;
use akort_proto::v1::{AccountHealth, AccountLifecycleStatus as Status};

use crate::state::{AccountMeta, DaemonState, account_health, account_status};
use crate::storage::Tx;

pub const DEFAULT_ACCOUNT_CAPACITY: u32 = 8;

pub fn aimd_admits(meta: &AccountMeta, now_ms: i64) -> bool {
    let retry_clear = meta
        .retry_after_until_ms
        .is_none_or(|until| now_ms >= until);
    retry_clear && meta.launches_in_window < meta.aimd_window.max(1)
}

#[doc(hidden)]
pub fn now_ms(tx: &Tx) -> i64 {
    tx.now.timestamp_millis()
}

#[doc(hidden)]
pub fn account_health_admits(account: &v1::Account) -> bool {
    matches!(
        account_health(account),
        Some(AccountHealth::Healthy | AccountHealth::Unknown)
    )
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

/// The state dir of a disk-backed writer: `akortd.sqlite3` sits directly in it.
#[doc(hidden)]
pub fn tx_state_dir<'t>(tx: &'t Tx) -> Option<&'t std::path::Path> {
    tx.sql
        .path()
        .filter(|path| !path.is_empty())
        .and_then(|path| std::path::Path::new(path).parent())
}
