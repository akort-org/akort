use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_mission::harness::workspace::WorkspaceResolver;

use super::transport::{ExternalHttpClient, HyperStreamableHttpClient};
use super::{DEFAULT_DRAIN_TIMEOUT, DEFAULT_RPC_TIMEOUT, protected};
use crate::containment::ContainmentPolicy;
use crate::daemon::AkortDaemon;

#[derive(Clone)]
pub struct ExternalPoolConfig {
    pub rpc_timeout: Duration,
    pub drain_timeout: Duration,
    pub containment: Option<ContainmentPolicy>,
    pub state_dir: Option<PathBuf>,
    pub http_client: Arc<dyn ExternalHttpClient>,
    /// Maps a pool key's `workspace_scope` to the stdio worker's cwd; unknown scopes get none.
    pub workspaces: Arc<WorkspaceResolver>,
    /// Never launched from a workspace, where agents could replace it.
    pub(super) protected_executable: Option<protected::ProtectedExecutable>,
    #[cfg(any(test, feature = "test-support"))]
    extra_root_der: Vec<Vec<u8>>,
}

impl Default for ExternalPoolConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl ExternalPoolConfig {
    pub fn new() -> Self {
        Self {
            rpc_timeout: DEFAULT_RPC_TIMEOUT,
            drain_timeout: DEFAULT_DRAIN_TIMEOUT,
            containment: None,
            state_dir: None,
            http_client: Arc::new(HyperStreamableHttpClient::new()),
            workspaces: Arc::default(),
            protected_executable: None,
            #[cfg(any(test, feature = "test-support"))]
            extra_root_der: Vec::new(),
        }
    }

    pub fn from_daemon(daemon: &AkortDaemon) -> Self {
        let state_dir =
            (!daemon.state_dir().as_os_str().is_empty()).then(|| daemon.state_dir().to_path_buf());
        Self {
            rpc_timeout: DEFAULT_RPC_TIMEOUT,
            drain_timeout: DEFAULT_DRAIN_TIMEOUT,
            containment: Some(
                ContainmentPolicy::new()
                    .with_allow_uncontained_local_workers(daemon.allow_uncontained_local_workers()),
            ),
            state_dir,
            http_client: Arc::new(HyperStreamableHttpClient::new()),
            workspaces: Arc::default(),
            protected_executable: Some(protected::ProtectedExecutable::own()),
            #[cfg(any(test, feature = "test-support"))]
            extra_root_der: Vec::new(),
        }
    }

    pub fn with_rpc_timeout(mut self, timeout: Duration) -> Self {
        self.rpc_timeout = timeout;
        self
    }

    pub fn with_drain_timeout(mut self, timeout: Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }

    pub fn with_containment(mut self, policy: ContainmentPolicy, state_dir: PathBuf) -> Self {
        self.containment = Some(policy);
        self.state_dir = Some(state_dir);
        self
    }

    pub fn with_http_client(mut self, client: Arc<dyn ExternalHttpClient>) -> Self {
        self.http_client = client;
        self
    }

    pub fn with_workspaces(mut self, workspaces: Arc<WorkspaceResolver>) -> Self {
        self.workspaces = workspaces;
        self
    }

    /// Resolves `path` now, so that later changes to the file cannot lift the protection.
    pub fn with_protected_executable(mut self, path: impl AsRef<Path>) -> Self {
        self.protected_executable = Some(protected::ProtectedExecutable::at(path.as_ref()));
        self
    }

    /// Trusts an additional DER root certificate in the default HTTP client; test-only.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_extra_root_der(mut self, der: Vec<u8>) -> Self {
        self.extra_root_der.push(der);
        self.http_client = Arc::new(HyperStreamableHttpClient::with_extra_root_der(
            &self.extra_root_der,
        ));
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn extra_root_der(&self) -> &[Vec<u8>] {
        &self.extra_root_der
    }
}
