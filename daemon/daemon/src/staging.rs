//! Staged batches of the kernel, plus their retention sweep.

pub use akort_daemon_kernel::staging::{MAX_CHUNK, STAGED_BATCH_KIND, digest, target_key};
pub use akort_daemon_supervisor::maintenance::gc_staged;
