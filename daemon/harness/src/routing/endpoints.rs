// SPDX-License-Identifier: AGPL-3.0-only
//! Startup reconciliation of each account's stored endpoint against the configured route flags.

use std::collections::{BTreeMap, BTreeSet};

use akort_accounts::account_slug::validate_account_slug;
use akort_proto::v1;
use rusqlite::params;

use crate::daemon::AkortDaemon;
use crate::error::{Rejection, invalid, issue};
use crate::mission::blockers;
use crate::routing::accounts::endpoint::{PROVIDER, resolve_endpoint, set_route_endpoint};
use crate::routing::accounts::{get, list, rejection};
use crate::state::AccountEndpoint;
use crate::storage::Tx;

fn sql_rejection(error: rusqlite::Error) -> Rejection {
    tracing::error!(%error, "route endpoint account source sync failed");
    issue(v1::IssueCode::Unsupported)
}

/// The account id of a `--route-endpoint` value: it is logged, so it must be a slug and never a piece of a pasted URL.
pub fn flag_account_id(raw: &str) -> Result<String, &'static str> {
    validate_account_slug(raw)
}

/// Refuses a flag for another provider's account; one that names no account only warns, never with its URL or secret.
fn check_flags(tx: &Tx, flags: &BTreeMap<String, AccountEndpoint>) -> Result<(), Rejection> {
    for account_id in flags.keys() {
        match get(tx.sql, account_id).map_err(rejection)? {
            Some(row) if row.provider != PROVIDER => {
                let provider = &row.provider;
                tracing::error!(
                    code = "route_endpoint_wrong_provider",
                    %account_id,
                    %provider,
                    "--route-endpoint names an account of another provider"
                );
                return Err(invalid().with_reason(&format!(
                    "--route-endpoint names account {account_id} of provider {provider}, but only a Local /v1 account takes an endpoint"
                )));
            }
            Some(_) => {}
            None => tracing::warn!(
                code = "route_endpoint_without_account",
                %account_id,
                "--route-endpoint names no account; add a Local /v1 account with this id in Settings, Accounts"
            ),
        }
    }
    Ok(())
}

/// Stales the approvals of an account whose flag or endpoint changed.
fn bump_generation(tx: &Tx, account_id: &str) -> Result<(), Rejection> {
    tx.sql
        .prepare_cached(
            "UPDATE account_sources SET generation = generation + 1, updated_at_ms = ?2
             WHERE account_id = ?1",
        )
        .and_then(|mut update| update.execute(params![account_id, tx.now.timestamp_millis()]))
        .map(drop)
        .map_err(sql_rejection)
}

fn reconcile_in_tx(
    tx: &mut Tx,
    flags: BTreeMap<String, AccountEndpoint>,
) -> Result<usize, Rejection> {
    check_flags(tx, &flags)?;
    let mut resolved = BTreeMap::new();
    for row in list(tx.sql, PROVIDER).map_err(rejection)? {
        if !tx.internal_ref().accounts.contains_key(&row.account_id) {
            tracing::error!(
                code = "account_source_without_account",
                account_id = %row.account_id,
                "a Local /v1 account source has no routable account; it has no endpoint"
            );
            continue;
        }
        if let Some(endpoint) = resolve_endpoint(flags.get(&row.account_id), &row) {
            resolved.insert(row.account_id, endpoint);
        }
    }
    let internal = tx.internal();
    let mut moved = BTreeSet::new();
    for (account_id, meta) in &mut internal.accounts {
        if set_route_endpoint(meta, resolved.get(account_id).cloned()) {
            moved.insert(account_id.clone());
        }
    }
    let previous = std::mem::replace(&mut internal.route_endpoints, flags.clone());
    let reflagged = previous
        .keys()
        .chain(flags.keys())
        .filter(|account_id| previous.get(*account_id) != flags.get(*account_id));
    let stale: BTreeSet<&String> = moved.iter().chain(reflagged).collect();
    for account_id in stale {
        bump_generation(tx, account_id)?;
    }
    for account_id in moved.iter().filter(|id| resolved.contains_key(*id)) {
        blockers::account_usable_again(tx, account_id);
    }
    Ok(moved.len())
}

/// Resolves every account's stored endpoint against `flags` and records them, in one transaction, so a retired route is
/// never used and an account added later starts with its flag. Returns how many endpoints changed.
pub async fn reconcile_route_endpoints(
    daemon: &AkortDaemon,
    flags: &BTreeMap<String, AccountEndpoint>,
) -> Result<usize, String> {
    let flags = flags.clone();
    daemon
        .host(move |tx| reconcile_in_tx(tx, flags))
        .await
        .map_err(|status| status.to_string())?
        .map_err(|rejection| match &rejection.issue().provider {
            Some(provider) => provider.reason_code.clone(),
            None => format!("{rejection:?}"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::DaemonConfig;
    use crate::routing::accounts::{
        AccountSource, SourceBinding, load, register_source, sync_routable_account_in_tx,
    };

    const ACCOUNT: &str = "acct-route";
    const URL: &str = "https://gpu.example/v1";

    fn flags(url: Option<&str>) -> BTreeMap<String, AccountEndpoint> {
        let endpoint = url.map(|url| AccountEndpoint {
            url: url.to_owned(),
            secret: None,
        });
        endpoint
            .map(|endpoint| (ACCOUNT.to_owned(), endpoint))
            .into_iter()
            .collect()
    }

    async fn write<R: Send + 'static>(
        daemon: &AkortDaemon,
        change: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> R {
        daemon.host(change).await.expect("host").expect("accepted")
    }

    async fn source(daemon: &AkortDaemon) -> AccountSource {
        write(daemon, |tx| load(tx.sql, ACCOUNT).map_err(rejection)).await
    }

    fn endpoint(daemon: &AkortDaemon) -> Option<String> {
        daemon.read(|state| {
            let endpoint = state.internal.accounts[ACCOUNT].endpoint.as_ref();
            endpoint.map(|endpoint| endpoint.url.clone())
        })
    }

    /// Switches the source as the owner does in Settings.
    async fn switch(daemon: &AkortDaemon, enabled: bool) {
        write(daemon, move |tx| {
            tx.sql
                .execute(
                    "UPDATE account_sources SET enabled = ?2 WHERE account_id = ?1",
                    params![ACCOUNT, enabled],
                )
                .map_err(sql_rejection)?;
            let row = load(tx.sql, ACCOUNT).map_err(rejection)?;
            sync_routable_account_in_tx(tx, &row);
            Ok(())
        })
        .await;
    }

    #[tokio::test]
    async fn f555_a_flag_routes_only_an_enabled_source_and_never_switches_it() {
        let dir = std::env::temp_dir().join(format!("akort-f555-{}", uuid::Uuid::now_v7()));
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("daemon");
        let registered = write(&daemon, |tx| {
            let own = SourceBinding::KeyedEndpoint("https://own.example/v1");
            let row = register_source(tx, PROVIDER, ACCOUNT, "", 0, own).map_err(rejection)?;
            sync_routable_account_in_tx(tx, &row);
            Ok(row)
        })
        .await;
        assert_eq!(endpoint(&daemon), None, "a keyed row has no endpoint");

        let reconcile = |url: Option<&'static str>| {
            let daemon = &daemon;
            async move {
                reconcile_route_endpoints(daemon, &flags(url))
                    .await
                    .expect("reconcile");
                let row = source(daemon).await;
                (row.enabled, row.generation, endpoint(daemon))
            }
        };
        let routed = || Some(URL.to_owned());
        assert_eq!(reconcile(Some(URL)).await, (true, 2, routed()));
        assert_eq!(reconcile(Some(URL)).await, (true, 2, routed()), "unchanged");
        assert_eq!(reconcile(None).await, (true, 3, None), "retired");
        assert_eq!(reconcile(None).await, (true, 3, None), "no second bump");
        assert_eq!(reconcile(Some(URL)).await, (true, 4, routed()), "restored");

        switch(&daemon, false).await;
        assert_eq!(endpoint(&daemon), None, "off has no endpoint");
        assert_eq!(reconcile(Some(URL)).await, (false, 4, None), "stays off");
        assert_eq!(reconcile(None).await, (false, 5, None));
        assert_eq!(reconcile(Some(URL)).await, (false, 6, None));

        switch(&daemon, true).await;
        assert_eq!(
            endpoint(&daemon),
            routed(),
            "turning it on applies the flag"
        );
        assert_eq!(reconcile(Some(URL)).await, (true, 6, routed()));
        let row = source(&daemon).await;
        assert_eq!(row.binding, registered.binding, "the row keeps its address");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
