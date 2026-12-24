mod adapter_registry;
pub mod artifacts;
pub mod authz;
pub mod browser;
mod cliproxy_refresh;
pub mod daemon;
pub mod design;
pub mod docs;
mod docs_watch;
#[cfg(test)]
mod domain_tests;
pub mod fixture;
pub mod handoff;
pub mod harness;
pub mod import;
pub mod ipc;
pub mod maintenance;
pub mod mcp;
pub mod mesh;
pub mod mission;
mod observers;
pub mod plan_engine;
mod pr_poller;
pub mod pr_sync;
pub mod process;
mod process_effects;
pub mod projects;
mod providers {
    pub(crate) use {akort_provider_types as types, akort_providers as core};
}
pub mod remote;
mod rotation_sink;
pub mod routing;
mod schedule_loop;
pub mod scheduled_tasks;
pub mod scheduler;
pub mod server;
pub mod staging;
pub mod storage;
pub mod stream;
pub mod telemetry;
mod update_check;
pub mod updater;
mod watchers;

#[cfg(test)]
use akort_daemon_authz::role_config;
use akort_daemon_authz::{agent_tokens, mcp_config, mcp_error};
pub use akort_daemon_containment::containment;
#[cfg(any(test, feature = "test-support"))]
use akort_daemon_kernel::test_support;
#[cfg(test)]
use akort_daemon_kernel::transcript_work;
pub use akort_daemon_kernel::{Io, failpoint, failpoint_async};
pub use akort_daemon_kernel::{clock, error, file_lock, paging, state, transcript};
#[cfg(test)]
use akort_daemon_kernel::{fsutil, ledger, pipelining};
use akort_daemon_kernel::{outbox, session, tokens, usage};
use akort_daemon_mission::{
    dispatch_gate, preset_provenance, restart_keys, spawn_admission, turns, usage_record,
};
#[cfg(test)]
use akort_daemon_plan_engine::{pr_links, release_files};
use akort_daemon_runtime::{bound, internal, retention};
pub use akort_daemon_runtime::{mesh_router, router, router_with};
pub use akort_proto::v1;
pub use authz::ActorKind;
pub use daemon::{Actor, AkortDaemon, Command, DaemonConfig, PeerTransport};
pub use error::DaemonError;
pub use mission::{AgentRunner, DispatchAck, ReconcileOutcome};
#[cfg(unix)]
pub use server::serve_uds_with_shutdown;
pub use server::{serve, serve_with_shutdown};
pub use state::DaemonState;
