//! What a host was started with, read from its durable record.

#[cfg(unix)]
use akort_providers::launch_record::LaunchRecord;

use super::*;

const NOT_READABLE: &str = "restart this agent to open attachments";

/// Read before the process starts, so a change during the start shows as a difference later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum HostStart {
    #[cfg(unix)]
    Agent(LaunchRecord),
    /// Serves many agents, so it was started for the folders of none.
    Shared {
        #[serde(deserialize_with = "Option::deserialize")]
        account_generation: Option<u64>,
        #[serde(deserialize_with = "Option::deserialize")]
        credential_epoch: Option<u64>,
        /// Sees every file the daemon's user sees.
        unsandboxed: bool,
    },
}

impl HostStart {
    pub(super) fn shared(account: Option<AccountStamp>, unsandboxed: bool) -> Self {
        Self::Shared {
            account_generation: account.map(|stamp| stamp.generation),
            credential_epoch: account.map(|stamp| stamp.credential_epoch),
            unsandboxed,
        }
    }

    /// Whether attachments are visible is known only once the sandbox is planned.
    #[cfg(unix)]
    pub(super) fn agent(spec: &LaunchSpec) -> Result<Self, PoolError> {
        LaunchRecord::capture(spec, false).map(Self::Agent)
    }

    #[cfg(not(unix))]
    pub(super) fn agent(_spec: &LaunchSpec) -> Result<Self, PoolError> {
        Err(PoolError::Unsupported("opencode hosts need Unix folders"))
    }

    pub(super) fn with_attachments(self, readable: bool) -> Self {
        match self {
            #[cfg(unix)]
            Self::Agent(record) => Self::Agent(LaunchRecord {
                attachments_readable: readable,
                ..record
            }),
            shared => shared,
        }
    }

    /// Why the host cannot serve `spec` with the folders as they are now.
    pub(super) fn stale_for(&self, spec: &LaunchSpec) -> Result<Option<String>, PoolError> {
        match self {
            #[cfg(unix)]
            Self::Agent(started) => {
                let now = LaunchRecord::capture(spec, started.attachments_readable)?;
                Ok(started.stale_mounts(&now))
            }
            Self::Shared { .. } => {
                let _ = spec;
                Ok(None)
            }
        }
    }

    /// Whether this host was started before the login `spec` was built for; a launch without numbers compares nothing.
    pub(super) fn older_login(&self, spec: &LaunchSpec) -> bool {
        spec.account.is_some_and(|now| {
            self.account().is_none_or(|started| {
                started.generation < now.generation
                    || started.credential_epoch < now.credential_epoch
            })
        })
    }

    fn attachments_readable(&self) -> bool {
        match self {
            #[cfg(unix)]
            Self::Agent(started) => started.attachments_readable,
            Self::Shared { unsandboxed, .. } => *unsandboxed,
        }
    }

    fn account(&self) -> Option<AccountStamp> {
        match self {
            #[cfg(unix)]
            Self::Agent(started) => started.account(),
            Self::Shared {
                account_generation,
                credential_epoch,
                ..
            } => Some(AccountStamp {
                generation: (*account_generation)?,
                credential_epoch: (*credential_epoch)?,
            }),
        }
    }
}

/// The checkout's extra writable folders; one that overlaps the daemon's state is refused with or without a sandbox.
pub(super) fn checkout_mounts(
    env: &BTreeMap<String, String>,
    daemon_state: &Path,
) -> Result<Vec<PathBuf>, PoolError> {
    let refused = |reason: String| PoolError::LaunchRefused(format!("opencode: {reason}"));
    let dirs = checkout_rw_dirs(env).map_err(refused)?;
    if dirs.is_empty() {
        return Ok(dirs);
    }
    let resolve = |path: &Path| {
        std::fs::canonicalize(path).map_err(|error| {
            refused(format!(
                "{ENV_CHECKOUT_RW_DIRS}: {}: {error}",
                path.display()
            ))
        })
    };
    let state = resolve(daemon_state)?;
    for dir in &dirs {
        let found = resolve(dir)?;
        if found.starts_with(&state) || state.starts_with(&found) {
            return Err(refused(format!(
                "{ENV_CHECKOUT_RW_DIRS}: {} overlaps the daemon's state folder",
                dir.display()
            )));
        }
    }
    Ok(dirs)
}

impl OpenCodeLauncher {
    fn start_of(&self, launch: &SessionLaunch) -> Option<HostStart> {
        let uri = launch.control_channel_uri.as_deref()?;
        match self.recorded_host(uri) {
            Ok((_, record)) => Some(record.start),
            Err(error) => {
                tracing::warn!(code = "opencode_launch_record_unreadable", %uri, %error, "a host's launch record cannot be read; its session must be relaunched");
                None
            }
        }
    }

    pub(super) fn attachments_visible_to(&self, launch: &SessionLaunch) -> Result<(), String> {
        match self.start_of(launch) {
            Some(start) if start.attachments_readable() => Ok(()),
            _ => Err(NOT_READABLE.into()),
        }
    }

    pub(super) fn account_of(&self, launch: &SessionLaunch) -> Option<AccountStamp> {
        self.start_of(launch)?.account()
    }
}

#[cfg(all(test, unix))]
#[path = "host_start_tests.rs"]
mod tests;
