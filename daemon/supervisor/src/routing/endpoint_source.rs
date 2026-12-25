// SPDX-License-Identifier: AGPL-3.0-only
//! Where the local-v1 adapter looks up an account's address on every request.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::daemon::AkortDaemon;
use crate::harness::settle::TurnLedger;
use crate::providers::core::provider::{EndpointSource, RouteMoved};
use crate::routing::accounts::endpoint::refused_address_text;
use crate::routing::accounts::{AccountError, get, open_login_database};
use crate::state::AccountEndpoint;

/// A refusal is built on an executor thread, so it gives up on a locked database quickly.
const REFUSAL_READ_LIMIT: Duration = Duration::from_millis(50);

/// The `--route-endpoint` flags first, then the endpoint stored for the account; an account with neither has no route.
pub struct RouteEndpoints {
    daemon: Arc<AkortDaemon>,
    flags: BTreeMap<String, AccountEndpoint>,
    ledger: Arc<TurnLedger>,
}

impl RouteEndpoints {
    pub fn new(
        daemon: Arc<AkortDaemon>,
        flags: BTreeMap<String, AccountEndpoint>,
        ledger: Arc<TurnLedger>,
    ) -> Self {
        Self {
            daemon,
            flags,
            ledger,
        }
    }
}

fn stored_refusal(database: &Path, account_key: &str) -> Option<&'static str> {
    let read = || -> Result<_, AccountError> {
        let sql = open_login_database(database)?;
        sql.busy_timeout(REFUSAL_READ_LIMIT)?;
        get(&sql, account_key)
    };
    match read() {
        Ok(row) => refused_address_text(&row?),
        Err(error) => {
            tracing::warn!(code = "local_endpoint_row_unreadable", account_id = account_key, %error, "the refusal cannot say why the account has no endpoint");
            None
        }
    }
}

impl EndpointSource for RouteEndpoints {
    fn endpoint(&self, account_key: &str) -> Option<AccountEndpoint> {
        self.flags.get(account_key).cloned().or_else(|| {
            self.daemon.read(|state| {
                let meta = state.internal.accounts.get(account_key)?;
                meta.endpoint.clone()
            })
        })
    }

    fn admitted_endpoint(
        &self,
        account_key: &str,
        intent_key: &str,
    ) -> Result<Option<AccountEndpoint>, RouteMoved> {
        let endpoint = self.endpoint(account_key);
        if self.ledger.admitted_to(intent_key, endpoint.as_ref()) {
            return Ok(endpoint);
        }
        tracing::warn!(
            code = "route_moved_after_admission",
            account_id = account_key,
            intent_key,
            "a turn was not sent: the account's endpoint is not the one it was admitted to"
        );
        Err(RouteMoved)
    }

    fn refusal(&self, account_key: &str) -> Option<&'static str> {
        stored_refusal(self.daemon.database_path(), account_key)
    }

    fn route_epoch(&self, account_key: &str) -> u64 {
        self.daemon
            .read(|state| crate::scheduler::account_probe_epoch(state, account_key))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn a_locked_database_costs_a_refusal_its_reason_not_seconds() {
        let path = std::env::temp_dir().join(format!("akort-refusal-{}", uuid::Uuid::now_v7()));
        let writer = rusqlite::Connection::open(&path).expect("database");
        writer
            .execute_batch(
                "CREATE TABLE account_sources (account_id, provider, provider_account_id, source_kind,
                   priority, enabled, home_path, base_url, secret_ref, generation, label);
                 INSERT INTO account_sources VALUES ('gpu', 'local_v1', 'own', 'custom', 0, 1, NULL,
                   'http://localhost:11434', NULL, 1, '');",
            )
            .expect("row");
        assert!(stored_refusal(&path, "gpu").is_some_and(|why| why.contains("127.0.0.1")));
        writer.execute_batch("BEGIN EXCLUSIVE").expect("lock");
        let asked = Instant::now();
        assert_eq!(stored_refusal(&path, "gpu"), None);
        assert!(asked.elapsed() < Duration::from_secs(1));
        drop(writer);
        let _ = std::fs::remove_file(&path);
    }
}
