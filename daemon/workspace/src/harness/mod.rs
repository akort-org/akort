//! Workspace resolution of an agent launch.

pub mod workspace;

mod pool {
    pub(crate) use akort_daemon_kernel::session::SessionKey;
    pub(crate) use akort_provider_types::launch::LaunchSpec;
}
#[cfg(test)]
pub(crate) mod session_store {
    pub(crate) use akort_daemon_kernel::test_support;
}
