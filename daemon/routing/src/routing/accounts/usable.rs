//! Which accounts of a harness count as its usable ones: every account neither disabled nor disconnected.

use crate::mission::bump;
use crate::state::{DaemonState, account_status};
use crate::storage::Tx;
use crate::v1;

/// The keys of the harness's usable accounts, sorted.
pub fn usable_accounts<'a>(
    state: &'a DaemonState,
    harness_key: &'a str,
) -> impl Iterator<Item = &'a str> {
    use v1::AccountLifecycleStatus::{AccountStatusDisabled, AccountStatusDisconnected};
    state
        .rows::<v1::Account>()
        .iter()
        .filter(move |(_, account)| {
            account.harness_key == harness_key
                && !matches!(
                    account_status(account),
                    Some(AccountStatusDisabled | AccountStatusDisconnected)
                )
        })
        .map(|(key, _)| key.as_str())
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
