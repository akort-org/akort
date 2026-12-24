//! Crate-private daemon state for the worker loops and MCP handlers; never part of the public API.

use std::sync::Arc;

use rusqlite::Connection;
use tokio::sync::{Notify, watch};
use tonic::Status;

use crate::authz::{ReadScope, UnknownBridge, Viewer};
use crate::clock::Clock;
use crate::daemon::{Actor, AkortDaemon};
use crate::state::DaemonState;
use crate::storage::Store;

pub(crate) fn store(daemon: &AkortDaemon) -> &Store {
    &daemon.store
}

pub(crate) fn clock(daemon: &AkortDaemon) -> &Arc<dyn Clock> {
    &daemon.clock
}

pub(crate) fn outbox_notify(daemon: &AkortDaemon) -> &Arc<Notify> {
    &daemon.outbox_notify
}

pub(crate) fn shutdown_tx(daemon: &AkortDaemon) -> &watch::Sender<bool> {
    &daemon.shutdown_tx
}

/// See [`AkortDaemon::read_pinned`].
pub(crate) async fn read_pinned<A, R: Send + 'static>(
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
