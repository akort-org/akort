//! Which accounts of a harness count as its usable ones: neither disabled, disconnected, nor awaiting sign-in.

use akort_daemon_kernel::ledger::bump;

use crate::state::{DaemonState, account_status};
use crate::storage::Tx;
use crate::v1;

pub fn is_usable(account: &v1::Account) -> bool {
    use v1::AccountLifecycleStatus::{AccountStatusDisabled, AccountStatusDisconnected};
    !matches!(
        account_status(account),
        Some(AccountStatusDisabled | AccountStatusDisconnected)
    ) && account
        .sign_in_required
        .as_deref()
        .is_none_or(str::is_empty)
}

/// The keys of the harness's usable accounts, sorted.
pub fn usable_accounts<'a>(
    state: &'a DaemonState,
    harness_key: &'a str,
) -> impl Iterator<Item = &'a str> {
    state
        .rows::<v1::Account>()
        .iter()
        .filter(move |(_, account)| account.harness_key == harness_key && is_usable(account))
        .map(|(key, _)| key.as_str())
}

/// Whether the account may take a new pin on `route`: only one known not to serve the model on this host may not.
pub fn may_serve(state: &DaemonState, account_key: &str, route: &v1::RouteTarget) -> bool {
    let remote = v1::RouteExecutionMode::RemoteInferenceLocalExecution as i32;
    if route.model_key.is_empty() || route.execution_mode == Some(remote) {
        return true;
    }
    let meta = state.internal.accounts.get(account_key);
    let partial = meta
        .and_then(|meta| meta.served_models.as_ref())
        .is_some_and(|served| served.partial);
    meta.and_then(|meta| meta.known_models())
        .is_none_or(|models| partial || models.contains_key(&route.model_key))
}

/// Whether the account itself listed the route's model.
pub fn listed_model(state: &DaemonState, account_key: &str, route: &v1::RouteTarget) -> bool {
    let meta = state.internal.accounts.get(account_key);
    meta.and_then(|meta| meta.known_models())
        .is_some_and(|models| models.contains_key(&route.model_key))
}

/// Stores the harness's usable account count; writes nothing when it is already right.
pub fn sync_account_count(tx: &mut Tx, harness_key: &str) {
    let count = usable_accounts(tx.state(), harness_key).count() as u64;
    if let Some(mut harness) = tx.get::<v1::Harness>(harness_key).cloned()
        && harness.account_count != count
    {
        harness.account_count = count;
        bump(&mut harness.r#ref);
        tx.put(harness);
    }
}
