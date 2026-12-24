//! Contained git, lane processes, quarantine, bundles, worktree slots and the vault gate.

pub mod bundle;
pub mod git;
pub mod lane_process;
pub mod quarantine;
pub mod vault;
pub mod worktree_pool;

#[cfg(all(test, target_os = "linux"))]
pub(crate) use akort_daemon_kernel::mesh::clock;
#[cfg(any(test, feature = "mesh-test-hooks"))]
pub(crate) use akort_daemon_kernel::mesh::failpoint;
pub(crate) use akort_daemon_kernel::mesh::{
    BootClock, ConnCtx, MeshRuntime, ProcIdentity, ProcState, QuarantineDirection, QuarantineState,
    SecretVault, memory_vault,
};
