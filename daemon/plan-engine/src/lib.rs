//! Plan graph, verification, review gates and pipelining.

#[doc(hidden)]
pub mod adopt_command;
pub mod plan_engine;
#[doc(hidden)]
pub mod pr_links;
pub mod pr_sync;
#[doc(hidden)]
pub mod release_files;
#[cfg(all(test, target_os = "linux"))]
mod shim_tests;

use akort_daemon_authz::{authz, review_binding, selection, waiver};
use akort_daemon_containment::{containment, process};
#[cfg(test)]
use akort_daemon_kernel::test_support;
use akort_daemon_kernel::{
    Io, clock, error, fsutil, ledger, pipelining, staging, state, storage, telemetry, transcript,
};
use akort_daemon_mission::{effects, pr_evidence};
use akort_daemon_routing::families;
use akort_daemon_workspace::{design, docs, harness};
use akort_proto::v1;

/// The test [`mesh::lane_process::test_launcher`] re-enters this crate's test binary through.
#[cfg(all(test, target_os = "linux"))]
const SHIM_ENTRY: &str = "shim_tests::shim_entry";

// Paths that moved files still name; the modules of these names live in higher crates.
mod daemon {
    pub(crate) use akort_daemon_kernel::identity::Actor;
}
mod mcp {
    pub(crate) use akort_daemon_authz::mcp::catalog;
}
mod mesh {
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) use akort_daemon_kernel::mesh::{MeshRuntime, clock};
    pub(crate) use akort_daemon_kernel::mesh::{SecretVault, interlock};
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) use akort_daemon_lanes::mesh::lane_process;
    pub(crate) use akort_daemon_lanes::mesh::{bundle, git};
}
mod mission {
    pub(crate) use crate::pr_links::withdraw_merge;
    pub(crate) use akort_daemon_mission::mission::*;
}
