//! Session supervision, dispatch, hibernation and the provider adapter registry, beside the harness decisions of the mission crate.

pub mod adapters;
pub mod agent_sockets;
pub mod discovery;
#[doc(hidden)]
pub mod doc_hints;
#[cfg(test)]
mod domain_tests;
pub mod hibernation;
pub mod memory;
#[doc(hidden)]
pub mod observers;
pub mod outage;
pub mod permissions;
#[doc(hidden)]
pub mod provider_wiring;
pub mod restart;
pub mod routing;
pub mod runner;
pub mod settle;
#[cfg(unix)]
pub mod shim_reaper;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
pub mod transcript;
pub mod turn_attachments;
#[cfg(test)]
mod wrapper_forwarding_tests;

use akort_daemon_containment::{containment, process};
#[cfg(windows)]
use akort_daemon_kernel::ipc;
use akort_daemon_kernel::{Io, clock, error, session, state, storage};
#[cfg(test)]
use akort_daemon_kernel::{staging, usage};
use akort_daemon_mcp::mcp;
pub(crate) use akort_daemon_mission::harness::*;
use akort_daemon_mission::{dispatch_gate, handoff, mission, restart_keys, scheduler, turns};
#[cfg(test)]
use akort_daemon_runtime::{bound, daemon::DaemonConfig, fixture};
use akort_daemon_runtime::{daemon, internal};
use akort_daemon_workspace::docs;

// Paths that moved files still name: modules of lower crates, plus the items above them.
mod authz {
    pub(crate) use akort_daemon_authz::authz::*;
}

pub(crate) mod pool {
    pub(crate) use akort_providers::pool::*;
    pub(crate) use akort_providers::registry::RuntimeTable;
}
pub(crate) mod session_store {
    pub use akort_daemon_mission::harness::session_store::*;
    pub(crate) use akort_daemon_runtime::bound::harness::write;
}
mod providers {
    pub(crate) use {akort_provider_types as types, akort_providers as core};
}
