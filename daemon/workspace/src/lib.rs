//! Projects, git worktrees, pull request sync, docs and design sources.

pub mod artifacts;
pub mod design;
pub mod docs;
pub mod harness;
pub mod projects;

use akort_daemon_authz::authz;
use akort_daemon_containment::{containment, exec_path};
#[cfg(windows)]
use akort_daemon_kernel::ipc;
#[cfg(test)]
use akort_daemon_kernel::test_support;
use akort_daemon_kernel::{clock, error, ledger, state, storage};

// Paths that moved files still name; the modules of these names live in higher crates.
mod daemon {
    pub(crate) use akort_daemon_kernel::identity::Actor;
}
mod import {
    pub(crate) use akort_daemon_kernel::fsutil::{
        Uncontained, contained_path, contained_repo, strip_windows_verbatim,
    };
}
mod mission {
    pub(crate) use akort_daemon_kernel::ledger::{
        bump, expect_revision, meta, required, revision, target,
    };
}
mod plan_engine {
    pub(crate) use akort_daemon_kernel::ledger::{canonical_scope, node_target};
}
mod providers {
    pub(crate) use akort_provider_types as types;
}
#[cfg(windows)]
mod routing {
    pub(crate) mod accounts {
        pub(crate) use akort_daemon_kernel::fsutil::is_unique_file_id;
    }
}
mod updater {
    pub(crate) mod stage {
        pub(crate) use akort_daemon_kernel::fsutil::atomic_write_secure_file;
    }
}
