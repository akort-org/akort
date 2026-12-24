use std::path::PathBuf;

use crate::error::DaemonError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneLaunch {
    pub dispatch_id: String,
    pub origin_env_id: String,
    pub agent_id: String,
    pub worktree_path: PathBuf,
    pub trust_profile: String,
}

/// Builds the contained launch spec for a peer lane (D11); B0 runs it under a per-run cgroup.
pub trait RemoteLaneRunner: Send + Sync {
    fn launch_spec(
        &self,
        launch: &LaneLaunch,
    ) -> Result<crate::containment::WorkerSandboxSpec, DaemonError>;
}
