//! Updater of the updater crate, plus the update commands that need a daemon.

pub mod activate;
pub mod control;

pub use akort_daemon_updater::updater::{PENDING_RPCS, manifest, stage};
