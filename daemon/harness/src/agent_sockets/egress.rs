//! One agent's way out of its sandbox: the daemon's policy, plus the loopback proxy its account runs through.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::socket_error;
use crate::containment::egress::{
    EgressPolicy, EgressProxyHandle, EgressResolveError, SystemDnsResolver,
    resolve_and_validate_pinned, spawn_egress_proxy, validate_connect_target,
};
use crate::pool::{PoolError, UpstreamGrant};

/// Covers the wait for response headers, which a model may take minutes to send.
const UPSTREAM_REQUEST_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const HTTPS_PORT: u16 = 443;

pub(super) struct AgentEgress {
    pub(super) proxy: EgressProxyHandle,
    upstream: Option<SocketAddr>,
}

/// Serves `socket` with `wanted` as the only extra address. False when a live proxy trusts another one and `replace` is off.
pub(super) async fn follow(
    slot: &mut Option<AgentEgress>,
    base: &EgressPolicy,
    socket: PathBuf,
    wanted: Option<SocketAddr>,
    replace: bool,
) -> Result<bool, PoolError> {
    if let Some(live) = slot.as_ref() {
        if live.upstream == wanted {
            return Ok(true);
        }
        if !replace {
            return Ok(false);
        }
    }
    if let Some(old) = slot.take() {
        old.proxy.shutdown().await;
    }
    let proxy = spawn_egress_proxy(
        socket,
        policy_for(base, wanted),
        Arc::new(SystemDnsResolver),
    )
    .await
    .map_err(socket_error)?;
    *slot = Some(AgentEgress {
        proxy,
        upstream: wanted,
    });
    Ok(true)
}

pub(super) fn policy_for(base: &EgressPolicy, upstream: Option<SocketAddr>) -> EgressPolicy {
    let Some(upstream) = upstream else {
        return base.clone();
    };
    let mut policy = base.clone().with_trusted_upstream(upstream);
    policy.request_timeout = UPSTREAM_REQUEST_TIMEOUT;
    policy
}

/// Refuses an `https` proxy the agent could not reach, before it starts; only the operator can open a private address.
pub(super) async fn check_https_proxy(
    policy: &EgressPolicy,
    grant: &UpstreamGrant,
) -> Result<(), PoolError> {
    let account = &grant.account_key;
    let uri = akort_accounts::endpoint_uri::local_v1_uri(&grant.base_url, "messages").map_err(
        |error| {
            PoolError::LaunchRefused(format!(
                "the proxy address of account {account} cannot be used: {error}"
            ))
        },
    )?;
    let host = uri.host().unwrap_or_default();
    let port = uri.port_u16().unwrap_or(HTTPS_PORT);
    let resolved = tokio::time::timeout(
        policy.connect_timeout,
        resolve_and_validate_pinned(host, port, policy, &SystemDnsResolver),
    )
    .await;
    let unchecked = match resolved {
        Ok(checked) => match checked.and_then(|addresses| {
            addresses
                .into_iter()
                .try_for_each(|address| validate_connect_target(address, policy))
        }) {
            Ok(()) => return Ok(()),
            Err(EgressResolveError::Denied { addr, reason }) => {
                return Err(PoolError::LaunchRefused(format!(
                    "the proxy of account {account} is at {addr}, which agents may not reach ({reason}); to allow it, start akortd with --egress-trusted {addr}"
                )));
            }
            Err(error) => error.to_string(),
        },
        Err(_) => format!("looking up {host} took too long"),
    };
    tracing::warn!(
        code = "upstream_proxy_unchecked",
        account_id = %account,
        reason = %unchecked,
        "could not check whether agents may reach the account's proxy; launching anyway"
    );
    Ok(())
}
