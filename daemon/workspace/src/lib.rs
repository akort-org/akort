//! Projects, git worktrees, pull request sync, docs and design sources.

pub mod artifacts;
pub mod design;
pub mod docs;
pub mod harness;
pub mod projects;

use akort_daemon_authz::authz;
use akort_daemon_containment::containment;
#[cfg(windows)]
use akort_daemon_kernel::ipc;
#[cfg(test)]
use akort_daemon_kernel::test_support;
use akort_daemon_kernel::{clock, error, ledger, state, storage};
