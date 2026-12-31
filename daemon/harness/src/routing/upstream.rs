// SPDX-License-Identifier: AGPL-3.0-only
//! Which proxy one launch of an account talks to, with the key it shows there.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use akort_daemon_kernel::mesh::SecretVault;

use crate::Io;
use crate::pool::UpstreamGrant;
use crate::routing::accounts::read_client_key;

const HTTP_PORT: u16 = 80;

/// Resolves the proxy of an account; `None` only for an account that provably launches on its own login or endpoint.
pub trait UpstreamSource: Send + Sync {
    fn resolve<'a>(
        &'a self,
        account_key: &'a str,
    ) -> Io<'a, Result<Option<Arc<UpstreamGrant>>, String>>;
}

/// Resolves no proxy; the Claude adapter still refuses a CLIProxy account that comes without one.
pub(crate) struct NoUpstreams;

impl UpstreamSource for NoUpstreams {
    fn resolve<'a>(
        &'a self,
        _account_key: &'a str,
    ) -> Io<'a, Result<Option<Arc<UpstreamGrant>>, String>> {
        Box::pin(async { Ok(None) })
    }
}

/// Reads the account's row and its client key from the secret store on every call.
pub struct VaultUpstreams {
    state_dir: PathBuf,
    vault: Arc<dyn SecretVault>,
}

impl VaultUpstreams {
    pub fn new(state_dir: PathBuf, vault: Arc<dyn SecretVault>) -> Self {
        Self { state_dir, vault }
    }
}

impl UpstreamSource for VaultUpstreams {
    fn resolve<'a>(
        &'a self,
        account_key: &'a str,
    ) -> Io<'a, Result<Option<Arc<UpstreamGrant>>, String>> {
        Box::pin(async move {
            let read = read_client_key(&self.state_dir, self.vault.as_ref(), account_key)
                .await
                .map_err(|error| error.to_string())?;
            let Some(read) = read else {
                return Ok(None);
            };
            let loopback = loopback_address(&read.base_url).map_err(|reason| {
                format!("the proxy address of account {account_key} cannot be used: {reason}")
            })?;
            Ok(Some(Arc::new(UpstreamGrant {
                account_key: account_key.to_owned(),
                generation: read.generation,
                base_url: read.base_url,
                client_key: read.key,
                loopback,
            })))
        })
    }
}

/// The exact address of an `http` base on a loopback IP literal; an `https` base has none, wherever it points.
fn loopback_address(base_url: &str) -> Result<Option<SocketAddr>, String> {
    let uri = akort_accounts::endpoint_uri::local_v1_uri(base_url, "messages")?;
    if uri.scheme_str() != Some("http") {
        return Ok(None);
    }
    let ip = uri
        .host()
        .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok())
        .filter(IpAddr::is_loopback)
        .ok_or("http is only allowed to a loopback IP address")?;
    let port = uri.port_u16().unwrap_or(HTTP_PORT);
    Ok(Some(SocketAddr::new(ip, port)))
}

#[cfg(all(test, unix))]
#[path = "upstream_tests.rs"]
mod tests;
