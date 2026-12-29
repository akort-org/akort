//! The state every daemon service shares, below the command layer.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use tokio::sync::{broadcast, watch};
use tonic::Status;

use super::{AccountPoolFence, MeshHost};
use crate::error::{DaemonError, Rejection};
use crate::file_lock::HeldFileLock;
use crate::state::DaemonState;
use crate::storage::{CommitBatch, Store, Tx};
use akort_daemon_kernel::clock::Clock;

/// The ledger, its clock, the mesh host and the state-dir lock.
pub struct DaemonCore {
    store: Arc<Store>,
    clock: Arc<dyn Clock>,
    shutdown_tx: watch::Sender<bool>,
    state_dir: PathBuf,
    mesh: MeshHost,
    mesh_work_root: Option<PathBuf>,
    account_fence: Arc<dyn AccountPoolFence>,
    /// Declared after `store`: the writer must stop before a successor can take the lock.
    state_lock: parking_lot::Mutex<Option<HeldFileLock>>,
    /// Keeps the verified state directory pinned for the daemon's lifetime.
    _state_dir_pin: Option<crate::ipc::VerifiedDir>,
}

/// Every field of [`DaemonCore`] by name, with no defaults, so a missing part is a compile error.
pub struct CoreParts {
    pub store: Arc<Store>,
    pub clock: Arc<dyn Clock>,
    pub shutdown_tx: watch::Sender<bool>,
    pub state_dir: PathBuf,
    pub mesh: MeshHost,
    pub mesh_work_root: Option<PathBuf>,
    pub account_fence: Arc<dyn AccountPoolFence>,
    pub state_lock: Option<HeldFileLock>,
    pub state_dir_pin: Option<crate::ipc::VerifiedDir>,
}

impl DaemonCore {
    pub fn new(parts: CoreParts) -> Self {
        Self {
            store: parts.store,
            clock: parts.clock,
            shutdown_tx: parts.shutdown_tx,
            state_dir: parts.state_dir,
            mesh: parts.mesh,
            mesh_work_root: parts.mesh_work_root,
            account_fence: parts.account_fence,
            state_lock: parking_lot::Mutex::new(parts.state_lock),
            _state_dir_pin: parts.state_dir_pin,
        }
    }

    pub fn mesh(&self) -> &MeshHost {
        &self.mesh
    }

    /// Pattern A work dirs; dispatch refuses with `Containment` when akortd has no `--mesh-work-root`.
    pub fn mesh_work_root(&self) -> Result<&Path, DaemonError> {
        self.mesh_work_root.as_deref().ok_or_else(|| {
            DaemonError::Containment(
                "mesh lanes need a work root: start akortd with --mesh-work-root".into(),
            )
        })
    }

    pub(crate) fn account_fence(&self) -> &Arc<dyn AccountPoolFence> {
        &self.account_fence
    }

    pub fn environment_id(&self) -> &str {
        &self.store.env
    }

    pub fn stream_epoch(&self) -> &str {
        &self.store.epoch
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn database_path(&self) -> &Path {
        &self.store.path
    }

    pub fn head(&self) -> u64 {
        self.store.head()
    }

    pub fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    /// Runs a short host-internal read against the live projection. Never await inside `read`.
    pub fn read<R>(&self, read: impl FnOnce(&DaemonState) -> R) -> R {
        read(&self.store.state.read())
    }

    /// Host-internal, unauthorized: rows for a caller go through the daemon's authorized reads.
    pub async fn query_ledger<R: Send + 'static>(
        &self,
        read: impl FnOnce(&rusqlite::Connection) -> Result<R, DaemonError> + Send + 'static,
    ) -> Result<R, Status> {
        Ok(self.store.read_sql(read).await?)
    }

    pub async fn host<R: Send + 'static>(
        &self,
        decide: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> Result<Result<R, Rejection>, Status> {
        Ok(self
            .store
            .run(move |writer| writer.internal(decide))
            .await??)
    }

    /// Every batch committed from now on.
    pub(crate) fn commits(&self) -> broadcast::Receiver<Arc<CommitBatch>> {
        self.store.events.subscribe()
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    #[doc(hidden)]
    pub fn shutdown_receiver(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    /// Tells every worker to stop; the writer and the state lock stay held so that they can finish what they began.
    pub fn signal_shutdown(&self) {
        self.shutdown_tx.send_replace(true);
    }

    /// Drains credentials, stops the writer, then releases the state lock; it does not wake the daemon's schedule loop, so use `AkortDaemon::shutdown` when there is a daemon.
    pub fn shutdown(&self) {
        self.signal_shutdown();
        if let Some(credentials) = self.mesh.credentials() {
            credentials.drain();
        }
        self.store.shutdown();
        self.state_lock.lock().take();
    }
}
