// SPDX-License-Identifier: AGPL-3.0-only
//! Design engine and gate of the workspace crate, plus the preview bridge that needs a daemon.

pub mod akd_bridge;
pub mod gate;

pub use akort_daemon_workspace::design::{binary, engine};
