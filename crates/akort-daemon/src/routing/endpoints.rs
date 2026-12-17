// SPDX-License-Identifier: AGPL-3.0-only
//! Startup reconciliation of each account's stored endpoint against the configured route flags.

use std::collections::BTreeMap;

use crate::daemon::AkortDaemon;
use crate::state::AccountEndpoint;

/// Makes every account's stored endpoint match the current flags: sets, replaces and clears, so a retired route is never probed.
/// Also records the flags so an account connected after boot starts with its route.
pub async fn reconcile_route_endpoints(
    daemon: &AkortDaemon,
    routes: &BTreeMap<String, AccountEndpoint>,
) -> Result<usize, String> {
    let wanted = routes.clone();
    daemon
        .host(move |tx| {
            let mut changed = 0;
            tx.internal().route_endpoints = wanted.clone();
            for (account, meta) in tx.internal().accounts.iter_mut() {
                let endpoint = wanted.get(account).cloned();
                if meta.endpoint != endpoint {
                    meta.endpoint = endpoint;
                    changed += 1;
                }
            }
            Ok(changed)
        })
        .await
        .map_err(|status| status.to_string())?
        .map_err(|rejection| format!("{rejection:?}"))
}
