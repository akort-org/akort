use std::sync::Arc;

use akort_daemon_mission::harness::valid_identifier_key;
use akort_daemon_mission::mission::revision;
use akort_proto::v1;
use parking_lot::Mutex;

use crate::daemon::AkortDaemon;
use crate::role_config::{ROLE_CONFIG_META_PREFIX, RoleConfigOverride};
use crate::session::StoreError;
use crate::storage::{Tx, read_meta};

#[doc(hidden)]
pub fn committed_mcp_server(daemon: &AkortDaemon, server_key: &str) -> Option<(bool, u64)> {
    daemon.read(|state| {
        state.get::<v1::McpServer>(server_key).map(|server| {
            (
                server.state == Some(v1::McpServerState::Enabled as i32),
                revision(&server.r#ref),
            )
        })
    })
}

pub async fn read_role_config(
    daemon: &AkortDaemon,
    role_key: &str,
) -> Result<Option<RoleConfigOverride>, crate::DaemonError> {
    if !valid_identifier_key(role_key) {
        return Ok(None);
    }
    let meta_key = format!("{ROLE_CONFIG_META_PREFIX}{role_key}");
    let raw = daemon
        .query_ledger(move |conn| read_meta(conn, &meta_key))
        .await
        .map_err(|status| crate::DaemonError::Invalid(status.message().to_owned()))?;
    match raw {
        Some(text) => Ok(Some(serde_json::from_str(&text)?)),
        None => Ok(None),
    }
}

/// Runs `decide` under the daemon's SQLite writer; any `Err` rolls the whole transaction back.
pub async fn write<R: Send + 'static>(
    daemon: &AkortDaemon,
    decide: impl FnOnce(&mut Tx) -> Result<R, StoreError> + Send + 'static,
) -> Result<R, StoreError> {
    let failure = Arc::new(Mutex::new(None));
    let slot = failure.clone();
    let outcome = daemon
        .host(move |tx| {
            decide(tx).map_err(|error| {
                *slot.lock() = Some(error);
                crate::error::issue(v1::IssueCode::RevisionConflict)
            })
        })
        .await
        .map_err(|status| StoreError::Writer(status.to_string()))?;
    match outcome {
        Ok(value) => Ok(value),
        Err(rejection) => Err(failure
            .lock()
            .take()
            .unwrap_or_else(|| StoreError::Writer(format!("{rejection:?}")))),
    }
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(test)]
mod tests;
