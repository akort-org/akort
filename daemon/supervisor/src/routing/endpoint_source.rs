// SPDX-License-Identifier: AGPL-3.0-only
//! Where the local-v1 adapter looks up an account's address on every request.

use std::collections::BTreeMap;
use std::sync::Arc;

use rusqlite::Connection;

use crate::daemon::AkortDaemon;
use crate::providers::core::provider::EndpointSource;
use crate::routing::accounts::endpoint::refused_address_text;
use crate::routing::accounts::{AccountError, get, open_login_database};
use crate::state::AccountEndpoint;

/// The `--route-endpoint` flags first, then the endpoint stored for the account; an account with neither has no route.
pub struct RouteEndpoints {
    daemon: Arc<AkortDaemon>,
    flags: BTreeMap<String, AccountEndpoint>,
}

impl RouteEndpoints {
    pub fn new(daemon: Arc<AkortDaemon>, flags: BTreeMap<String, AccountEndpoint>) -> Self {
        Self { daemon, flags }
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

    fn refusal(&self, account_key: &str) -> Option<&'static str> {
        let row = open_login_database(self.daemon.database_path())
            .map_err(AccountError::from)
            .and_then(|sql: Connection| get(&sql, account_key));
        match row {
            Ok(row) => refused_address_text(&row?),
            Err(error) => {
                tracing::warn!(code = "local_endpoint_row_unreadable", account_id = account_key, %error, "the refusal cannot say why the account has no endpoint");
                None
            }
        }
    }

    fn route_epoch(&self, account_key: &str) -> u64 {
        self.daemon
            .read(|state| crate::scheduler::account_probe_epoch(state, account_key))
    }
}
