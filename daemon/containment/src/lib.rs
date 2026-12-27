//! Worker containment and contained process execution.

pub mod containment;
#[doc(hidden)]
pub mod daemon {
    pub mod instance;

    pub(crate) use akort_daemon_kernel::ipc::{SESSION_TOKEN_FILE, UNIX_SOCKET_FILE};
}
#[doc(hidden)]
pub mod exec_path;
#[doc(hidden)]
pub mod private_dirs;
pub mod process;

use akort_daemon_kernel::{
    DaemonError, clock, error, file_lock, outbox, state, storage, telemetry,
};

// Paths that moved files still name; the modules of these names live in higher crates.
mod design {
    pub(crate) mod binary {
        pub(crate) use crate::exec_path::canonical_executable_file;
    }
}
mod harness {
    pub(crate) mod session_store {
        pub(crate) use akort_daemon_kernel::session::{HandleState, LaunchMarker, list_for_agent};
    }
    pub(crate) mod workspace {
        pub(crate) use crate::containment::LAUNCH_CONTEXT_DIR;
    }
}
mod mission {
    pub(crate) use akort_daemon_kernel::ledger::required;
}
mod plan_engine {
    pub(crate) use akort_daemon_kernel::fsutil::canonical_path;
    pub(crate) use akort_daemon_kernel::ledger::is_node_archived;
}
#[cfg(unix)]
mod server {
    pub(crate) use akort_daemon_kernel::ipc::bind_uds;
}
