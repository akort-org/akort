//! MCP gateway, tool handlers and agent preambles.

pub mod mcp;

#[cfg(test)]
use akort_daemon_authz::role_config;
use akort_daemon_authz::{agent_tokens, mcp_config, mcp_error};
use akort_daemon_containment::{containment, process};
use akort_daemon_kernel::{
    clock, error, failpoint_async, outbox, staging, state, storage, tokens, transcript, usage,
};
use akort_daemon_mission::{preset_provenance, scheduled_tasks, scheduler, spawn_admission};
#[cfg(test)]
use akort_daemon_runtime::daemon::DaemonConfig;
#[cfg(any(test, feature = "test-support"))]
use akort_daemon_runtime::fixture;
#[cfg(test)]
use akort_daemon_runtime::retention;
use akort_daemon_runtime::{browser, daemon, internal, server, stream};
use akort_daemon_workspace::{design, docs};
