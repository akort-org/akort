//! The mesh handlers that need the command layer: caller authentication, command submission and the served router.

pub mod coord;
#[cfg(any(test, feature = "mesh-test-hooks"))]
pub mod coord_test_support;
pub mod forward;
pub mod peer_message;
pub mod remote_command;
pub mod serve;
pub mod service;
pub mod signed_read;
#[cfg(test)]
mod tests;
