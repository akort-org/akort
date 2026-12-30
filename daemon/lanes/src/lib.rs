//! Lane bundles, worktree pool and contained lane processes for mesh dispatch.

#[doc(hidden)]
pub mod lane;
pub mod mesh;

use akort_daemon_containment::containment;
use akort_daemon_kernel::{Io, error, fsutil};
use akort_proto::v1;

/// The test [`mesh::lane_process::test_launcher`] re-enters this crate's test binary through.
#[cfg(all(test, target_os = "linux"))]
const SHIM_ENTRY: &str = "mesh::lane_process::tests::shim_entry";
