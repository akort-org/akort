// SPDX-License-Identifier: AGPL-3.0-only
//! Where the local-v1 adapter looks up an account's address on every request.

use std::sync::Arc;

use crate::daemon::AkortDaemon;
use crate::providers::core::provider::{EndpointSource, RouteMoved};
use crate::settle::TurnLedger;
use crate::state::AccountEndpoint;

/// Reads only the resolved `AccountMeta.endpoint`; an account without one has no route.
pub struct RouteEndpoints {
    daemon: Arc<AkortDaemon>,
    ledger: Arc<TurnLedger>,
}

impl RouteEndpoints {
    pub fn new(daemon: Arc<AkortDaemon>, ledger: Arc<TurnLedger>) -> Self {
        Self { daemon, ledger }
    }
}

impl EndpointSource for RouteEndpoints {
    fn endpoint(&self, account_key: &str) -> Option<AccountEndpoint> {
        self.daemon.read(|state| {
            let meta = state.internal.accounts.get(account_key)?;
            meta.endpoint.clone()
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

    fn route_epoch(&self, account_key: &str) -> u64 {
        self.daemon
            .read(|state| crate::scheduler::account_probe_epoch(state, account_key))
    }
}
