use super::*;

#[derive(Debug, Clone)]
pub struct ContainmentPolicy {
    pub allow_uncontained_local_workers: bool,
    pub bwrap_binary: PathBuf,
    pub enable_seccomp: bool,
    pub disable_userns: bool,
    pub extra_ro_paths: Vec<PathBuf>,
    /// How long a launcher may take to acknowledge its lease scope join.
    pub scope_join_timeout: std::time::Duration,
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
        }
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
