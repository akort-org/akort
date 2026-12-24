//! Signed release manifests, staging and self-update.

pub mod updater;

use akort_daemon_kernel::{error, file_lock, fsutil, ipc, storage};

// Paths that moved files still name; the modules of these names live in higher crates.
mod daemon {
    pub(crate) use akort_daemon_kernel::ipc::LOCK_FILE;
}
