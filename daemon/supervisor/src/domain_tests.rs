//! Unit tests that need a crate above the module they test; one file per module.

mod authz_cross_read;
mod docs;
#[cfg(target_os = "linux")]
mod harness_codex;
mod harness_pool;
mod harness_workspace;
mod import;
mod ipc;
mod mcp_catalog;
mod mcp_pipelining;
mod mesh_interlock;
mod mission;
pub(crate) mod outage;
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
mod telemetry;
mod transcript_scale;
mod transcript_write;
mod updater_control;
mod watchers;
