// SPDX-License-Identifier: AGPL-3.0-only
//! Where the local-v1 adapter looks up an account's address on every request.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::daemon::AkortDaemon;
use crate::providers::core::provider::EndpointSource;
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

    fn route_epoch(&self, account_key: &str) -> u64 {
        self.daemon
            .read(|state| crate::scheduler::account_probe_epoch(state, account_key))
    }
}
