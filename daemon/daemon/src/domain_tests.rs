//! Unit tests that need a crate above the module they test; one file per module.

mod authz_cross_read;
#[cfg(target_os = "linux")]
mod harness_codex;
mod harness_pool;
mod ipc;
mod mcp_catalog;
mod mesh_interlock;
#[cfg(unix)]
mod routing_accounts;
mod staging;
mod state_agents;
mod telemetry;
mod transcript_write;
