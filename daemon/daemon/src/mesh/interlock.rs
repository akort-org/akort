//! The S8 interlock of the kernel.

pub use akort_daemon_kernel::mesh::interlock::{
    check_writes, dispatch_active, ownership_settled, promotion_reserved,
};
