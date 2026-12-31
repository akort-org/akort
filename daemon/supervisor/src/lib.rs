//! Background workers of akortd: watchers, pollers, schedules, plan verification and pipelining.

mod checkouts;
#[doc(hidden)]
pub mod cliproxy_refresh;
#[doc(hidden)]
pub mod docs_watch;
#[cfg(test)]
mod domain_tests;
pub mod maintenance;
pub mod plan_engine;
#[doc(hidden)]
pub mod pr_poller;
#[doc(hidden)]
pub mod process_effects;
#[doc(hidden)]
pub mod rotation_sink;
#[doc(hidden)]
pub mod schedule_loop;
#[doc(hidden)]
pub mod update_check;
#[doc(hidden)]
pub mod watchers;

#[cfg(test)]
use akort_daemon_authz::mcp_config;
#[cfg(test)]
use akort_daemon_import::import;
#[cfg(test)]
use akort_daemon_kernel::{
    Io, clock, fsutil, ipc, ledger, pipelining, session, test_support, tokens, transcript,
    transcript_work, usage,
};
use akort_daemon_kernel::{error, outbox, state, storage};
use akort_daemon_mcp::mcp;
#[cfg(test)]
use akort_daemon_mission::handoff;
#[cfg(test)]
use akort_daemon_plan_engine::release_files;
use akort_daemon_routing::routing;
use akort_daemon_runtime::{bound, daemon, internal, retention};
#[cfg(test)]
use akort_daemon_runtime::{
    daemon::{AkortDaemon, DaemonConfig},
    fixture, server,
};
#[cfg(test)]
use akort_daemon_workspace::projects;
#[cfg(test)]
use akort_proto::v1;
