//! Session supervision, beside the harness decisions of the mission crate.

pub mod adapters;
pub mod agent_sockets;
pub mod discovery;
#[doc(hidden)]
pub mod doc_hints;
pub mod hibernation;
pub mod memory;
pub mod outage;
pub mod restart;
pub mod runner;
pub mod settle;
pub mod transcript;

pub(crate) use akort_daemon_mission::harness::*;

pub(crate) mod pool {
    pub(crate) use akort_providers::pool::*;
    pub(crate) use akort_providers::registry::RuntimeTable;
}
pub(crate) mod session_store {
    #[cfg(test)]
    pub(crate) use crate::session::require;
    pub use akort_daemon_mission::harness::session_store::*;
    pub(crate) use akort_daemon_runtime::bound::harness::write;
}
