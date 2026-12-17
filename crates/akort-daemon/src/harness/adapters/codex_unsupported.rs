use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::Observed;
use crate::Io;
use crate::harness::pool::{
    LaunchSpec, PoolError, Prepared, ReattachRefused, Reattached, RuntimeAdapter, RuntimeClass,
    SessionBinding, SessionKey, SessionLaunch, TerminateOutcome, TurnObserver,
};
use crate::process::ProcessHost;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexConfig {
    pub binary: PathBuf,
    pub state_dir: PathBuf,
    pub env: BTreeMap<String, String>,
    pub startup_timeout: Duration,
    pub request_timeout: Duration,
}

impl Default for CodexConfig {
    fn default() -> Self {
        let state_root = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/state")))
            .unwrap_or_else(std::env::temp_dir);
        Self {
            binary: PathBuf::from("codex"),
            state_dir: state_root.join("akort/codex"),
            env: BTreeMap::new(),
            startup_timeout: Duration::from_secs(30),
            request_timeout: Duration::from_secs(30),
        }
    }
}

pub struct CodexAppServer {
    observer: Option<Arc<dyn TurnObserver>>,
}

impl CodexAppServer {
    pub fn new(_host: Arc<dyn ProcessHost>, _config: CodexConfig) -> Self {
        Self { observer: None }
    }

    pub fn with_observer(mut self, observer: Arc<dyn TurnObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    pub fn observer(&self) -> Option<&Arc<dyn TurnObserver>> {
        self.observer.as_ref()
    }
}

impl Observed for CodexAppServer {
    fn with_observer(self, observer: Arc<dyn TurnObserver>) -> Self {
        self.with_observer(observer)
    }
}

impl RuntimeAdapter for CodexAppServer {
    fn adapter_key(&self) -> &'static str {
        "codex"
    }

    fn runtime_class(&self) -> RuntimeClass {
        RuntimeClass::Multiplexed
    }

    fn prepare<'a>(
        &'a self,
        _key: &'a SessionKey,
        _spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        Box::pin(async { Err(PoolError::Unsupported("codex app-server transport")) })
    }

    fn spawn<'a>(
        &'a self,
        _key: &'a SessionKey,
        _spec: &'a LaunchSpec,
        _binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async { Err(PoolError::Unsupported("codex app-server transport")) })
    }

    fn resume<'a>(
        &'a self,
        _key: &'a SessionKey,
        _spec: &'a LaunchSpec,
        _external_session_id: &'a str,
        _binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async { Err(PoolError::Unsupported("codex app-server transport")) })
    }

    fn reattach<'a>(
        &'a self,
        _key: &'a SessionKey,
        _binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(async {
            Err(ReattachRefused::NotWired(
                "codex app-server transport unsupported on this platform",
            ))
        })
    }

    fn terminate<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async { Err(PoolError::Unsupported("codex app-server transport")) })
    }
}
