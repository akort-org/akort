//! Dev-only seeded daemon host (feature `host`) for tests and captures; never shipped. [`FaultClient`] adds faults of the connection to it.

mod fault_client;
#[cfg(feature = "host")]
mod faults;
#[cfg(feature = "host")]
mod folder;
#[cfg(feature = "host")]
mod host;
#[cfg(feature = "host")]
mod traces;

#[cfg(feature = "host")]
pub use akort_daemon_kernel::error::{DaemonError, Rejection};
#[cfg(feature = "host")]
pub use akort_daemon_kernel::storage::Tx;
#[cfg(feature = "host")]
pub use akort_daemon_runtime::daemon::DaemonConfig;
#[cfg(feature = "host")]
pub use akort_daemon_runtime::fixture::ids;
pub use fault_client::{FaultClient, PausedReply};
#[cfg(feature = "host")]
pub use host::{DEVICE, DemoHost};
