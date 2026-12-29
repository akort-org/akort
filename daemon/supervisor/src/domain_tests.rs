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
