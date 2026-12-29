//! Unit tests that need a crate above the module they test; one file per module.

mod authz_cross_read;
#[cfg(target_os = "linux")]
mod harness_codex;
mod harness_pool;
pub(crate) mod outage;
mod telemetry;
