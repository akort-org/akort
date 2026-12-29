//! What a shared mesh fixture needs from the crate that runs it: a way to open a daemon's core.

use std::path::PathBuf;
use std::sync::Arc;

use super::credentials::CredentialConfig;
use super::{BootClock, DaemonCore, clock};
use akort_daemon_kernel::clock::{Clock, SystemClock};

/// The daemon settings the mesh reads, with the daemon's defaults.
pub struct CoreConfig {
    pub state_dir: PathBuf,
    pub environment_id: Option<String>,
    pub environment_name: String,
    pub clock: Arc<dyn Clock>,
    pub mesh_clock: Arc<dyn BootClock>,
    pub credentials: CredentialConfig,
    pub mesh_work_root: Option<PathBuf>,
}

impl CoreConfig {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
            environment_id: None,
            environment_name: "Local".to_owned(),
            clock: Arc::new(SystemClock),
            mesh_clock: Arc::new(clock::SystemBootClock),
            credentials: Default::default(),
            mesh_work_root: None,
        }
    }

    pub fn with_environment(mut self, id: impl Into<String>, name: impl Into<String>) -> Self {
        self.environment_id = Some(id.into());
        self.environment_name = name.into();
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_mesh_clock(mut self, clock: Arc<dyn BootClock>) -> Self {
        self.mesh_clock = clock;
        self
    }

    pub fn with_credentials(mut self, credentials: CredentialConfig) -> Self {
        self.credentials = credentials;
        self
    }

    pub fn with_mesh_work_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.mesh_work_root = Some(root.into());
        self
    }
}

/// Opens every daemon of a fixture, and names the test its lanes re-enter the test binary through.
#[derive(Clone)]
pub struct TestHost {
    open: Arc<dyn Fn(CoreConfig) -> Arc<DaemonCore> + Send + Sync>,
    pub shim_entry: &'static str,
}

impl TestHost {
    pub fn new(
        open: impl Fn(CoreConfig) -> Arc<DaemonCore> + Send + Sync + 'static,
        shim_entry: &'static str,
    ) -> Self {
        Self {
            open: Arc::new(open),
            shim_entry,
        }
    }

    pub fn open(&self, config: CoreConfig) -> Arc<DaemonCore> {
        (self.open)(config)
    }
}
