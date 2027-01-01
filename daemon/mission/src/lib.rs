//! Mission, agent and scheduler domain logic.

// Tests may read files and the clock; clippy.toml bans both for decisions.
#![cfg_attr(test, allow(clippy::disallowed_methods))]

#[doc(hidden)]
pub mod dispatch_gate;
#[doc(hidden)]
pub mod effects;
pub mod handoff;
pub mod harness;
pub mod mission;
#[doc(hidden)]
pub mod model_approval;
#[doc(hidden)]
pub mod pr_evidence;
#[doc(hidden)]
pub mod preset_provenance;
pub mod remote;
#[doc(hidden)]
pub mod restart_keys;
pub mod scheduled_tasks;
pub mod scheduler;
#[doc(hidden)]
pub mod spawn_admission;
#[doc(hidden)]
pub mod turns;
#[doc(hidden)]
pub mod usage_record;

use akort_daemon_authz::{authz, mcp_config, role_config};
use akort_daemon_containment::process;
#[cfg(any(test, feature = "test-support"))]
use akort_daemon_kernel::test_support;
use akort_daemon_kernel::{
    Io, clock, error, ledger, outbox, pipelining, session, staging, state, storage, transcript,
};
use akort_daemon_routing::{capacity, routing};
use akort_daemon_workspace::{design, projects};

use state::DaemonState;
