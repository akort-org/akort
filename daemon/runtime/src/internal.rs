//! Crate-private daemon state for the worker loops and MCP handlers; never part of the public API.

use std::sync::Arc;

use rusqlite::Connection;
use tokio::sync::{Notify, watch};
use tonic::Status;

use crate::authz::{ReadScope, UnknownBridge, Viewer};
use crate::clock::Clock;
use crate::daemon::{Actor, AkortDaemon};
#[cfg(any(test, feature = "test-support"))]
use crate::error::DaemonError;
#[cfg(any(test, feature = "test-support"))]
use crate::paging::ReadCut;
use crate::state::DaemonState;
use crate::storage::Store;

pub fn store(daemon: &AkortDaemon) -> &Store {
    &daemon.store
}

pub fn clock(daemon: &AkortDaemon) -> &Arc<dyn Clock> {
    &daemon.clock
}

pub fn outbox_notify(daemon: &AkortDaemon) -> &Arc<Notify> {
    &daemon.outbox_notify
}

pub fn shutdown_tx(daemon: &AkortDaemon) -> &watch::Sender<bool> {
    &daemon.shutdown_tx
}

/// See [`AkortDaemon::read_pinned`].
pub async fn read_pinned<A, R: Send + 'static>(
    daemon: &AkortDaemon,
    actor: &Actor,
    scope: ReadScope,
    unknown_bridge: UnknownBridge,
    under_state: impl FnOnce(&DaemonState, &Viewer<'_>, &Connection) -> Result<A, Status>
    + Send
    + 'static,
    after: impl FnOnce(A, &Connection) -> Result<R, Status> + Send + 'static,
) -> Result<R, Status> {
    daemon
        .read_pinned(actor, scope, unknown_bridge, under_state, after)
        .await
}

/// See [`AkortDaemon::read_snapshot`]; it authorizes nobody, so only tests of higher crates get it.
#[cfg(any(test, feature = "test-support"))]
pub async fn read_snapshot<A, R: Send + 'static>(
    daemon: &AkortDaemon,
    under_state: impl FnOnce(&DaemonState, &Connection) -> A + Send + 'static,
    after: impl FnOnce(A, &Connection) -> Result<R, DaemonError> + Send + 'static,
) -> Result<R, DaemonError> {
    daemon.read_snapshot(under_state, after).await
}

/// See [`AkortDaemon::cut`].
#[cfg(any(test, feature = "test-support"))]
pub fn cut(daemon: &AkortDaemon) -> ReadCut {
    daemon.cut()
}
