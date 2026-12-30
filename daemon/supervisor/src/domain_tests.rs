//! Unit tests that need a crate above the module they test; one file per module.

mod docs;
mod harness_workspace;
mod import;
mod ipc;
mod mcp_catalog;
mod mcp_pipelining;
mod mesh_interlock;
mod mission;
mod pipelining;
mod plan_engine;
mod pr_sync;
mod projects;
mod retention;
mod revoked_reads;
mod rotation;
#[cfg(unix)]
mod routing_accounts;
mod scheduled_tasks;
mod scheduler;
mod session_store;
mod staging;
mod state_agents;
mod transcript_scale;
mod transcript_write;
mod updater_control;
mod watchers;

use std::sync::Arc;

use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::error::DaemonError;

/// Opens a daemon that checks every queue after every commit. Domain tests open theirs only here or below.
fn open(config: DaemonConfig) -> Result<Arc<AkortDaemon>, DaemonError> {
    crate::mission::test_support::check_queues_on_commit();
    AkortDaemon::open(config)
}

fn open_seeded(dir: &crate::daemon::test_support::TempDir) -> Arc<AkortDaemon> {
    crate::mission::test_support::check_queues_on_commit();
    crate::daemon::test_support::open_seeded(dir)
}

#[test]
fn every_domain_test_opens_a_checked_daemon() {
    let mut folders =
        vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/domain_tests")];
    let (mut files, mut unchecked) = (0, Vec::new());
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).expect("read folder") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            files += 1;
            let text = std::fs::read_to_string(&path).expect("source");
            if text.contains(concat!("AkortDaemon::", "open(")) {
                unchecked.push(path);
            }
        }
    }
    assert!(files > 20, "found {files} files");
    assert_eq!(unchecked, Vec::<std::path::PathBuf>::new());
}
