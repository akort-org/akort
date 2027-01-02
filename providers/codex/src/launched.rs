//! What an agent's host was started with, read from its durable record.

use super::*;
#[cfg(unix)]
use akort_providers::launch_record::LaunchRecord;

const NOT_READABLE: &str = "restart this agent to open attachments";

/// The parts of a launch its host is started for and later compared by.
pub(super) fn host_start(spec: &LaunchSpec) -> LaunchSpec {
    LaunchSpec {
        cwd: spec.cwd.clone(),
        env: [ENV_CHECKOUT_RW_DIRS, ENV_CHECKOUT_FENCE]
            .into_iter()
            .filter_map(|name| Some((name.to_owned(), spec.env.get(name)?.clone())))
            .collect(),
        account: spec.account,
        ..LaunchSpec::default()
    }
}

/// The checkout's extra writable folders; one that overlaps the daemon's state is refused with or without a sandbox.
pub(super) fn checkout_mounts(
    env: &BTreeMap<String, String>,
    daemon_state: &Path,
) -> Result<Vec<PathBuf>, PoolError> {
    let dirs = checkout_rw_dirs(env)
        .map_err(|reason| PoolError::LaunchRefused(format!("codex: {reason}")))?;
    if dirs.is_empty() {
        return Ok(dirs);
    }
    let resolve = |path: &Path| {
        std::fs::canonicalize(path).map_err(|error| {
            PoolError::LaunchRefused(format!(
                "codex: {ENV_CHECKOUT_RW_DIRS}: {}: {error}",
                path.display()
            ))
        })
    };
    let state = resolve(daemon_state)?;
    for dir in &dirs {
        let found = resolve(dir)?;
        if found.starts_with(&state) || state.starts_with(&found) {
            return Err(PoolError::LaunchRefused(format!(
                "codex: {ENV_CHECKOUT_RW_DIRS}: {} overlaps the daemon's state folder",
                dir.display()
            )));
        }
    }
    Ok(dirs)
}

impl CodexLauncher {
    /// Why the host recorded in `meta` cannot serve `spec` with the folders as they are now.
    #[cfg(unix)]
    pub(super) fn stale_host(
        &self,
        meta: &Path,
        spec: &LaunchSpec,
    ) -> Result<Option<String>, PoolError> {
        let record = Self::record_of(meta)?;
        if record.kept_off != launcher::kept_off() {
            return Ok(Some("it was started with other settings of Akort's".into()));
        }
        let started = record.launch;
        let now = LaunchRecord::capture(&host_start(spec), started.attachments_readable)?;
        Ok(started.stale_mounts(&now))
    }

    #[cfg(not(unix))]
    pub(super) fn stale_host(
        &self,
        _meta: &Path,
        _spec: &LaunchSpec,
    ) -> Result<Option<String>, PoolError> {
        Err(PoolError::Unsupported("codex hosts need unix sockets"))
    }

    /// The record of the host at `uri`, which must name the same control socket.
    pub(super) fn recorded_host(&self, uri: &str) -> Result<HostRecord, PoolError> {
        let dirs = self.locate(uri)?;
        let record = Self::record_of(&dirs.meta)?;
        match record.socket == dirs.address.socket {
            true => Ok(record),
            false => Err(PoolError::Unverified(
                "codex host record names another control socket".into(),
            )),
        }
    }

    #[cfg(unix)]
    fn launch_record(&self, launch: &SessionLaunch) -> Option<LaunchRecord> {
        let uri = launch.control_channel_uri.as_deref()?;
        match self.recorded_host(uri) {
            Ok(record) if record.kept_off == launcher::kept_off() => Some(record.launch),
            Ok(record) => {
                tracing::warn!(code = "codex_host_settings_outdated", %uri, kept_off = ?record.kept_off, "a host was started with other settings of Akort's; its session must be relaunched");
                None
            }
            Err(error) => {
                tracing::warn!(
                    code = "codex_launch_record_unreadable",
                    %uri,
                    %error,
                    "a host's launch record cannot be read; its session must be relaunched"
                );
                None
            }
        }
    }

    #[cfg(unix)]
    pub(super) fn attachments_visible_to(&self, launch: &SessionLaunch) -> Result<(), String> {
        match self.launch_record(launch) {
            Some(record) if record.attachments_readable => Ok(()),
            _ => Err(NOT_READABLE.into()),
        }
    }

    #[cfg(not(unix))]
    pub(super) fn attachments_visible_to(&self, _launch: &SessionLaunch) -> Result<(), String> {
        Err(NOT_READABLE.into())
    }

    /// The numbers the host process was started under: it keeps its login for life, whatever the account became since.
    #[cfg(unix)]
    pub(super) fn account_of(&self, launch: &SessionLaunch) -> Option<AccountStamp> {
        self.launch_record(launch)?.account()
    }

    #[cfg(not(unix))]
    pub(super) fn account_of(&self, _launch: &SessionLaunch) -> Option<AccountStamp> {
        None
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "launched_tests.rs"]
mod tests;
