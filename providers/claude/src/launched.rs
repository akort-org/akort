//! What each session was started with: a file beside its shim's socket, or memory for a session that ends with the daemon.

use akort_providers::pool::AccountStamp;

use super::*;

#[cfg(unix)]
use akort_providers::launch_record::LaunchRecord;
#[cfg(unix)]
use akort_providers::private_dir::{
    list_names_at, open_pinned_private_dir, read_private_file_at, remove_file_at,
    write_private_file_at,
};
#[cfg(unix)]
use std::os::fd::AsFd;

const NOT_READABLE: &str = "restart this agent to open attachments";
#[cfg(unix)]
const MAX_RECORD_BYTES: u64 = 256 * 1024;
/// Far above the time a starting shim needs to create its socket.
#[cfg(unix)]
const LEFTOVER_AGE: Duration = Duration::from_secs(600);

/// The part of a launch record the runner asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Launched {
    pub(super) attachments_readable: bool,
    pub(super) account: Option<AccountStamp>,
}

#[cfg(unix)]
fn record_name(shim_id: &akort_shim::ShimId) -> String {
    format!("{}.json", shim_id.as_str())
}

/// A written launch record; dropping it before [`Self::keep`] removes the file, so a failed launch leaves none.
#[cfg(unix)]
pub(super) struct RecordFile {
    shims_dir: PathBuf,
    name: String,
    record: LaunchRecord,
    kept: bool,
}

#[cfg(unix)]
impl RecordFile {
    pub(super) fn write(
        shims_dir: &Path,
        shim_id: &akort_shim::ShimId,
        record: LaunchRecord,
    ) -> Result<Self, PoolError> {
        let file = Self {
            shims_dir: shims_dir.to_owned(),
            name: record_name(shim_id),
            record,
            kept: false,
        };
        file.store()?;
        Ok(file)
    }

    fn store(&self) -> Result<(), PoolError> {
        let bytes = serde_json::to_vec(&self.record)
            .map_err(|error| PoolError::Launch(format!("claude: launch record: {error}")))?;
        let dir = open_pinned_private_dir(&self.shims_dir, &[], false)?
            .ok_or_else(|| PoolError::Launch("claude: the shims folder is gone".into()))?;
        write_private_file_at(dir.as_fd(), &self.name, &bytes)
    }

    /// Corrects the record when the sandbox was there or gone against what was expected before the spawn.
    pub(super) fn set_attachments_readable(&mut self, readable: bool) -> Result<(), PoolError> {
        if self.record.attachments_readable == readable {
            return Ok(());
        }
        self.record.attachments_readable = readable;
        self.store()
    }

    pub(super) fn keep(mut self) {
        self.kept = true;
    }
}

#[cfg(unix)]
impl Drop for RecordFile {
    fn drop(&mut self) {
        if !self.kept {
            remove(&self.shims_dir, &self.name);
        }
    }
}

/// A record left behind only costs disk space until [`sweep_leftovers`], so a failure is logged.
#[cfg(unix)]
fn remove(shims_dir: &Path, name: &str) {
    let removed = open_pinned_private_dir(shims_dir, &[], false).and_then(|dir| match dir {
        Some(dir) => remove_file_at(dir.as_fd(), name),
        None => Ok(()),
    });
    if let Err(error) = removed {
        tracing::warn!(code = "claude_launch_record_left", %name, %error, "could not remove a launch record");
    }
}

/// Removes records whose shim is gone: a session that ended by itself is never terminated.
#[cfg(unix)]
pub(super) fn sweep_leftovers(shims_dir: &Path) {
    if let Err(error) = try_sweep(shims_dir) {
        tracing::warn!(code = "claude_launch_record_sweep_failed", %error, "could not look for leftover launch records");
    }
}

#[cfg(unix)]
fn try_sweep(shims_dir: &Path) -> Result<(), PoolError> {
    let Some(dir) = open_pinned_private_dir(shims_dir, &[], false)? else {
        return Ok(());
    };
    for name in list_names_at(dir.as_fd())? {
        let Some(name) = name.to_str().filter(|name| name.ends_with(".json")) else {
            continue;
        };
        let path = shims_dir.join(name);
        // A socket that cannot be looked up counts as live.
        if path.with_extension("sock").try_exists().unwrap_or(true) {
            continue;
        }
        let old = std::fs::symlink_metadata(&path)
            .and_then(|found| found.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > LEFTOVER_AGE));
        if old {
            remove_file_at(dir.as_fd(), name)?;
        }
    }
    Ok(())
}

impl ClaudeCli {
    /// Whether the agent will see its socket folder: the sandbox mounts it only with both sockets, and without a sandbox nothing hides it.
    #[cfg(unix)]
    pub(super) fn socket_dir_visible(&self) -> bool {
        self.config.egress_proxy
            || akort_daemon_containment::containment::probe_containment_available(
                &self.config.containment,
            )
            .is_err()
    }

    /// Remembers a session that no later daemon can reattach.
    pub(super) fn remember_direct(&self, launch: &SessionLaunch, launched: Launched) {
        self.direct
            .lock()
            .insert(launch.session_bind_token.clone(), launched);
    }

    /// Reads what `launch` was started with; `None` when no record says so.
    pub(super) fn launched(&self, launch: &SessionLaunch) -> Option<Launched> {
        match launch.control_channel_uri.as_deref() {
            None => self.direct.lock().get(&launch.session_bind_token).copied(),
            #[cfg(unix)]
            Some(uri) => match self.read_record(uri) {
                Ok(record) => record.map(|record| Launched {
                    attachments_readable: record.attachments_readable,
                    account: record.account(),
                }),
                Err(error) => {
                    tracing::warn!(
                        code = "claude_launch_record_unreadable",
                        session = %launch.external_session_id,
                        %error,
                        "a launch record cannot be read; the session must be relaunched"
                    );
                    None
                }
            },
            #[cfg(not(unix))]
            Some(_) => None,
        }
    }

    pub(super) fn attachments_visible_to(&self, launch: &SessionLaunch) -> Result<(), String> {
        match self.launched(launch) {
            Some(launched) if launched.attachments_readable => Ok(()),
            _ => Err(NOT_READABLE.into()),
        }
    }

    /// Drops the record of a session that is proven gone.
    pub(super) fn forget_launch(&self, launch: &SessionLaunch) {
        self.direct.lock().remove(&launch.session_bind_token);
        #[cfg(unix)]
        if let Some((shims_dir, name)) = launch
            .control_channel_uri
            .as_deref()
            .and_then(|uri| self.record_place(uri))
        {
            remove(&shims_dir, &name);
        }
    }

    #[cfg(unix)]
    fn record_place(&self, uri: &str) -> Option<(PathBuf, String)> {
        let shim_id = akort_shim::parse_shim_uri(uri).ok()?;
        let state_dir = self.config.state_dir.as_deref()?;
        Some((state_dir.join(akort_shim::SHIMS_DIR), record_name(&shim_id)))
    }

    #[cfg(unix)]
    fn read_record(&self, uri: &str) -> Result<Option<LaunchRecord>, PoolError> {
        let Some((shims_dir, name)) = self.record_place(uri) else {
            return Ok(None);
        };
        let Some(dir) = open_pinned_private_dir(&shims_dir, &[], false)? else {
            return Ok(None);
        };
        read_private_file_at(dir.as_fd(), &name, MAX_RECORD_BYTES)?
            .map(|bytes| {
                serde_json::from_slice(&bytes)
                    .map_err(|error| PoolError::Launch(format!("claude: launch record: {error}")))
            })
            .transpose()
    }
}

#[cfg(all(test, unix))]
#[path = "launched_tests.rs"]
mod tests;
