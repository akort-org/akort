//! Staged batches of the kernel, plus their retention sweep.

pub use crate::maintenance::gc_staged;
pub(crate) use akort_daemon_kernel::staging::*;
pub use akort_daemon_kernel::staging::{MAX_CHUNK, STAGED_BATCH_KIND, digest, target_key};
