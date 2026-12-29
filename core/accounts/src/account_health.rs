//! Which account health lets new work start; the daemon, the shadow client and the desktop share this check.

use akort_proto::v1;

/// Healthy, or not verified yet as a fresh account is.
pub fn account_health_admits(account: &v1::Account) -> bool {
    let health = account
        .health
        .and_then(|h| v1::AccountHealth::try_from(h).ok());
    matches!(
        health,
        Some(v1::AccountHealth::Healthy | v1::AccountHealth::Unknown)
    )
}
