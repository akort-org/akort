// SPDX-License-Identifier: AGPL-3.0-only
//! Startup reconciliation of each account's stored endpoint against the configured route flags.

use std::collections::{BTreeMap, BTreeSet};

use akort_proto::v1;
use rusqlite::{OptionalExtension, params};

use crate::daemon::AkortDaemon;
use crate::error::{Rejection, issue};
use crate::routing::accounts::endpoint::{
    managed_endpoint_rows, route_endpoint, set_route_endpoint,
};
use crate::routing::accounts::rejection;
use crate::routing::governance;
use crate::state::AccountEndpoint;

fn sql_rejection(error: rusqlite::Error) -> Rejection {
    tracing::error!(%error, "route endpoint account source sync failed");
    issue(v1::IssueCode::Unsupported)
}

type SourceRow = (String, String, Option<String>, Option<String>, i64);

fn existing_source(
    sql: &rusqlite::Connection,
    account_id: &str,
) -> Result<Option<SourceRow>, Rejection> {
    sql.prepare_cached(
        "SELECT provider, source_kind, base_url, secret_ref, enabled FROM account_sources WHERE account_id = ?1",
    )
    .and_then(|mut statement| {
        statement
            .query_row(params![account_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .optional()
    })
    .map_err(sql_rejection)
}

/// F244: atomically bumps `account_sources.generation` for every endpoint mutation in the same writer tx.
fn sync_account_sources(
    tx: &mut crate::storage::Tx,
    wanted: &BTreeMap<String, AccountEndpoint>,
    managed: &BTreeSet<String>,
    meta_changed: &BTreeSet<String>,
    accounts: &BTreeSet<String>,
    now_ms: i64,
) -> Result<(), Rejection> {
    for account_id in accounts {
        let old = existing_source(tx.sql, account_id)?;
        // A flag never overwrites the owner's own row, or its address would outlive the flag.
        match wanted
            .get(account_id)
            .filter(|_| !managed.contains(account_id))
        {
            Some(endpoint) => {
                let new_secret = governance::endpoint_secret_ref(&endpoint.secret);
                match old {
                    Some((_old_provider, old_kind, old_base_url, old_secret_ref, old_enabled)) => {
                        let changed = old_base_url.as_deref() != Some(endpoint.url.as_str())
                            || old_secret_ref != new_secret
                            || meta_changed.contains(account_id);
                        if !changed {
                            continue;
                        }
                        let keep_enabled = old_enabled;
                        if old_kind == "local" {
                            tx.sql
                                .prepare_cached(
                                    "UPDATE account_sources
                                     SET source_kind = 'custom', refresh_owner = 'none', home_path = NULL,
                                         home_dev = NULL, home_ino = NULL, home_chain_pins = NULL,
                                         base_url = ?2, secret_ref = ?3, enabled = ?5,
                                         generation = generation + 1, updated_at_ms = ?4
                                     WHERE account_id = ?1",
                                )
                                .and_then(|mut statement| {
                                    statement.execute(params![
                                        account_id,
                                        endpoint.url,
                                        new_secret,
                                        now_ms,
                                        keep_enabled,
                                    ])
                                })
                                .map_err(sql_rejection)?;
                        } else {
                            tx.sql
                                .prepare_cached(
                                    "UPDATE account_sources
                                     SET base_url = ?2, secret_ref = ?3, enabled = ?5,
                                         generation = generation + 1, updated_at_ms = ?4
                                     WHERE account_id = ?1",
                                )
                                .and_then(|mut statement| {
                                    statement.execute(params![
                                        account_id,
                                        endpoint.url,
                                        new_secret,
                                        now_ms,
                                        keep_enabled,
                                    ])
                                })
                                .map_err(sql_rejection)?;
                        }
                    }
                    None => {
                        let exists = tx.get::<v1::Account>(account_id).is_some()
                            || tx.internal_ref().accounts.contains_key(account_id);
                        if !exists {
                            continue;
                        }
                        tx.sql
                            .prepare_cached(
                                "INSERT INTO account_sources (account_id, provider, provider_account_id,
                                   source_kind, priority, enabled, refresh_owner, home_path, base_url,
                                   secret_ref, generation, created_at_ms, updated_at_ms)
                                 VALUES (?1, 'local_v1', ?2, 'custom', 100, 1, 'none', NULL, ?3, ?4,
                                         1, ?5, ?5)",
                            )
                            .and_then(|mut statement| {
                                statement.execute(params![
                                    account_id,
                                    format!("legacy:{account_id}"),
                                    endpoint.url,
                                    new_secret,
                                    now_ms,
                                ])
                            })
                            .map_err(sql_rejection)?;
                    }
                }
            }
            None => {
                // F555: retiring a flag only clears the endpoint and stales approvals; `enabled` stays the owner's switch.
                if old.is_some() && meta_changed.contains(account_id) {
                    tx.sql
                        .prepare_cached(
                            "UPDATE account_sources
                             SET generation = generation + 1, updated_at_ms = ?2
                             WHERE account_id = ?1",
                        )
                        .and_then(|mut statement| statement.execute(params![account_id, now_ms]))
                        .map_err(sql_rejection)?;
                }
            }
        }
    }
    Ok(())
}

/// Makes every account's stored endpoint match the current flags, else its owner-added local endpoint: sets, replaces and clears, so a retired route is never probed.
/// Also records the flags so an account connected after boot starts with its route.
pub async fn reconcile_route_endpoints(
    daemon: &AkortDaemon,
    routes: &BTreeMap<String, AccountEndpoint>,
) -> Result<usize, String> {
    let wanted = routes.clone();
    daemon
        .host(move |tx| {
            let now_ms = tx.now.timestamp_millis();
            let mut endpoints = wanted.clone();
            let mut managed = BTreeSet::new();
            for row in managed_endpoint_rows(tx.sql).map_err(rejection)? {
                if let Some(endpoint) = route_endpoint(wanted.get(&row.account_id), &row) {
                    endpoints.insert(row.account_id.clone(), endpoint);
                }
                managed.insert(row.account_id);
            }
            let internal = tx.internal();
            let previous_routes = std::mem::replace(&mut internal.route_endpoints, wanted.clone());
            let mut accounts: BTreeSet<String> = wanted.keys().cloned().collect();
            let mut meta_changed = BTreeSet::new();
            for (account, meta) in internal.accounts.iter_mut() {
                if meta.endpoint.is_some() {
                    accounts.insert(account.clone());
                }
                if set_route_endpoint(meta, endpoints.get(account).cloned()) {
                    meta_changed.insert(account.clone());
                }
            }
            let changed = meta_changed.len();
            let flag_changed = previous_routes
                .keys()
                .chain(wanted.keys())
                .filter(|account| previous_routes.get(*account) != wanted.get(*account));
            meta_changed.extend(flag_changed.cloned());
            let routed: Vec<String> = tx
                .sql
                .prepare_cached(
                    "SELECT account_id FROM account_sources WHERE provider = 'local_v1'",
                )
                .and_then(|mut statement| {
                    statement
                        .query_map([], |row| row.get::<_, String>(0))?
                        .collect::<Result<Vec<_>, _>>()
                })
                .map_err(sql_rejection)?;
            accounts.extend(routed);
            sync_account_sources(tx, &wanted, &managed, &meta_changed, &accounts, now_ms)?;
            Ok(changed)
        })
        .await
        .map_err(|status| status.to_string())?
        .map_err(|rejection| format!("{rejection:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::DaemonConfig;

    const ACCOUNT: &str = "acct-route";

    fn routes(url: Option<&str>) -> BTreeMap<String, AccountEndpoint> {
        url.map(|url| {
            (
                ACCOUNT.to_owned(),
                AccountEndpoint {
                    url: url.to_owned(),
                    secret: None,
                },
            )
        })
        .into_iter()
        .collect()
    }

    async fn source(daemon: &AkortDaemon) -> (i64, i64) {
        daemon
            .query_ledger(|conn| {
                conn.query_row(
                    "SELECT enabled, generation FROM account_sources WHERE account_id = ?1",
                    [ACCOUNT],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(Into::into)
            })
            .await
            .expect("source row")
    }

    #[tokio::test]
    async fn f555_retiring_a_route_flag_never_disables_the_source_and_restoring_it_reenables_routing()
     {
        let dir = std::env::temp_dir().join(format!("akort-f555-{}", uuid::Uuid::now_v7()));
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("daemon");
        daemon
            .host(|tx| {
                tx.internal()
                    .accounts
                    .entry(ACCOUNT.to_owned())
                    .or_default();
                Ok(())
            })
            .await
            .expect("host")
            .expect("account meta");
        let reconcile = |url: Option<&'static str>| {
            let daemon = &daemon;
            async move {
                reconcile_route_endpoints(daemon, &routes(url))
                    .await
                    .expect("reconcile");
                let endpoint = daemon.read(|state| {
                    state.internal.accounts[ACCOUNT]
                        .endpoint
                        .as_ref()
                        .map(|endpoint| endpoint.url.clone())
                });
                (source(daemon).await, endpoint)
            }
        };
        let url = "https://gpu.example/v1";
        assert_eq!(reconcile(Some(url)).await, ((1, 1), Some(url.to_owned())));
        assert_eq!(
            reconcile(None).await,
            ((1, 2), None),
            "retired, still enabled"
        );
        assert_eq!(
            reconcile(None).await,
            ((1, 2), None),
            "no bump while retired"
        );
        assert_eq!(
            reconcile(Some(url)).await,
            ((1, 3), Some(url.to_owned())),
            "restoring the same flag routes again under a new generation"
        );
        assert_eq!(reconcile(None).await, ((1, 4), None));
        daemon
            .host(|tx| {
                tx.sql
                    .execute(
                        "UPDATE account_sources SET enabled = 0 WHERE account_id = ?1",
                        [ACCOUNT],
                    )
                    .map(|_| ())
                    .map_err(sql_rejection)
            })
            .await
            .expect("host")
            .expect("owner disables");
        assert_eq!(
            reconcile(Some(url)).await,
            ((0, 5), Some(url.to_owned())),
            "an owner-disabled source stays disabled"
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
