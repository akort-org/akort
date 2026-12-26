//! One model listing: what the provider is given, and how long it may take.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_kernel::provider_catalog::ProviderMeta;
use akort_daemon_mission::harness::catalog_sync::AccountSet;
use akort_providers::provider::{
    DiscoveryAccount, DiscoveryRequest, EndpointSource, ModelListing, Provider,
};
use tonic::Status;

use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::process::ProcessHost;
use crate::routing::accounts::{Binding, list};

pub(super) const LISTING_LIMIT: Duration = Duration::from_secs(120);
const MAX_REASON_BYTES: usize = 1024;

pub(super) async fn list_models(
    daemon: Arc<AkortDaemon>,
    provider: Arc<dyn Provider>,
    host: Arc<dyn ProcessHost>,
    endpoints: Arc<dyn EndpointSource>,
    accounts: AccountSet,
) -> Result<ModelListing, String> {
    let mut homes = account_homes(&daemon, provider.meta())
        .await
        .map_err(|error| {
            tracing::warn!(harness_key = provider.meta().harness_key, %error, "account homes unreadable");
            "the account homes could not be read".to_owned()
        })?;
    let accounts = accounts
        .into_iter()
        .map(|(account_key, _)| DiscoveryAccount {
            endpoint: endpoints.endpoint(&account_key),
            home: homes.remove(&account_key),
            account_key,
        })
        .collect();
    let request = DiscoveryRequest { host, accounts };
    match tokio::time::timeout(LISTING_LIMIT, provider.models().discover(&request)).await {
        Ok(listed) => listed.map_err(|error| error.0),
        Err(_) => Err(format!(
            "the provider did not list its models within {} seconds",
            LISTING_LIMIT.as_secs()
        )),
    }
}

async fn account_homes(
    daemon: &AkortDaemon,
    meta: &ProviderMeta,
) -> Result<BTreeMap<String, PathBuf>, Status> {
    let provider = meta.account_key;
    let rows = daemon
        .query_ledger(move |sql| {
            list(sql, provider).map_err(|error| DaemonError::Invalid(error.to_string()))
        })
        .await?;
    let home = |binding| match binding {
        Binding::Local { home_path } => Some(home_path),
        Binding::Cliproxy { .. } | Binding::Custom { .. } => None,
    };
    Ok(rows
        .into_iter()
        .filter_map(|row| Some((row.account_id, home(row.binding)?)))
        .collect())
}

/// A reason as a receipt carries it.
pub(super) fn shorten(reason: &str) -> &str {
    &reason[..reason.floor_char_boundary(MAX_REASON_BYTES)]
}
