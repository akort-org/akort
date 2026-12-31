use super::*;
use crate::resources::{LaunchPrefix, Placements};

#[derive(Debug, Clone)]
pub struct ContainmentPolicy {
    pub allow_uncontained_local_workers: bool,
    pub bwrap_binary: PathBuf,
    pub enable_seccomp: bool,
    pub disable_userns: bool,
    pub extra_ro_paths: Vec<PathBuf>,
    /// How long a launcher may take to acknowledge its lease scope join.
    pub scope_join_timeout: std::time::Duration,
    /// Set: every launch needs a permit and starts in its project's memory group. `None`: neither.
    pub placements: Option<Placements>,
}

impl Default for ContainmentPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl ContainmentPolicy {
    pub fn new() -> Self {
        Self {
            allow_uncontained_local_workers: false,
            bwrap_binary: PathBuf::from(DEFAULT_BWRAP_BINARY),
            enable_seccomp: true,
            disable_userns: true,
            extra_ro_paths: Vec::new(),
            scope_join_timeout: LAUNCH_READY_TIMEOUT,
            placements: None,
        }
    }

    pub fn with_placements(mut self, placements: Placements) -> Self {
        self.placements = Some(placements);
        self
    }

    /// The same policy for work that belongs to no session, such as a model list or a version probe.
    pub fn outside_placements(&self) -> Self {
        Self {
            placements: None,
            ..self.clone()
        }
    }

    /// Whether launches under this policy start in memory groups on this computer.
    pub fn places_launches(&self) -> bool {
        self.placements.as_ref().is_some_and(Placements::supported)
    }

    /// What goes in front of `agent_id`'s whole command; `None` runs it outside a memory group, no permit refuses it.
    pub fn launch_prefix(&self, agent_id: &str) -> Result<Option<LaunchPrefix>, ContainmentError> {
        let Some(placements) = &self.placements else {
            return Ok(None);
        };
        placements
            .take(agent_id)
            .map_err(|reason| ContainmentError::LaunchRefused { reason })
    }

    pub fn with_allow_uncontained_local_workers(mut self, allow: bool) -> Self {
        self.allow_uncontained_local_workers = allow;
        self
    }

    pub fn with_scope_join_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.scope_join_timeout = timeout;
        self
    }

    pub fn with_bwrap_binary(mut self, path: impl Into<PathBuf>) -> Self {
        self.bwrap_binary = path.into();
        self
    }

    pub fn with_seccomp(mut self, enable: bool) -> Self {
        self.enable_seccomp = enable;
        self
    }

    pub fn with_disable_userns(mut self, disable: bool) -> Self {
        self.disable_userns = disable;
        self
    }

    pub fn with_extra_ro_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.extra_ro_paths.push(path.into());
        self
    }
}
