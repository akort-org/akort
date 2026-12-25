//! Lets the owner free a session whose host is never adopted again, such as one an older build ran on the user's own login.

use std::path::Path;
use std::time::Duration;

use akort_daemon_containment::process::{Liveness, ProcessHost};
use akort_daemon_kernel::Io;
use akort_providers::pool::{
    PoolError, SessionBinding, SessionKey, SessionLaunch, TerminateOutcome, in_process_launch,
    terminate_verified,
};
use akort_providers::provider::Lifecycle;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::host_files::{self, BINDINGS_FILE, HOST_FILE, HostFolder, HostRoot, write_durably};
use crate::{BindingRecord, HostRecord, session_slot, shared_slot};

/// A retired record is marked, not deleted, so a retirement cut off by a crash can be repeated.
#[derive(Serialize, Deserialize)]
struct OldBinding {
    #[serde(flatten)]
    record: BindingRecord,
    #[serde(default)]
    retired: bool,
}

pub(crate) struct AbandonedHosts {
    /// Only roots whose hosts no runtime uses: both sides would rewrite the same binding file.
    roots: Vec<HostRoot>,
    /// One retirement at a time: each rewrites the host's whole binding file.
    retiring: tokio::sync::Mutex<()>,
    /// How long a host may take to exit after SIGTERM.
    grace: Duration,
}

impl AbandonedHosts {
    pub(crate) fn new(roots: Vec<HostRoot>, grace: Duration) -> Self {
        Self {
            roots,
            retiring: tokio::sync::Mutex::new(()),
            grace,
        }
    }

    /// The host folder `binding` names, only when it is an abandoned one that `key` may own.
    fn host_folder(
        &self,
        key: &SessionKey,
        binding: &SessionBinding,
    ) -> Option<(&HostRoot, HostFolder)> {
        let uri = binding.control_channel_uri.as_deref()?;
        let own = [shared_slot(&key.account_key), session_slot(key)];
        self.roots
            .iter()
            .find_map(|root| Some((root, root.parse(uri)?)))
            .filter(|(_, folder)| own.contains(&folder.slot))
    }

    async fn retire(
        &self,
        host: &dyn ProcessHost,
        key: &SessionKey,
        binding: &SessionBinding,
        external_session_id: &str,
    ) -> Result<TerminateOutcome, PoolError> {
        let mismatch = |detail: &str| {
            PoolError::BindingMismatch(format!(
                "antigravity: {detail}; refusing to retire the session"
            ))
        };
        let (root, folder) = self
            .host_folder(key, binding)
            .ok_or_else(|| mismatch("the binding names no abandoned host of this account"))?;
        let _one_at_a_time = self.retiring.lock().await;
        root.check(&folder)?;
        let dir = folder.path;
        let process: HostRecord = read(&dir.join(HOST_FILE))?
            .ok_or_else(|| PoolError::Unverified("antigravity: the host has no record".into()))?;
        let bindings_path = dir.join(BINDINGS_FILE);
        let mut bindings: Vec<OldBinding> = read(&bindings_path)?.unwrap_or_default();
        let held = bindings
            .iter_mut()
            .find(|held| held.record.session_bind_token == binding.session_bind_token);
        if let Some(held) = &held {
            let stored = held.record.host_binding();
            if stored.binding != *binding {
                return Err(mismatch("the stored binding differs"));
            }
            if stored
                .external_session_id
                .is_some_and(|stored| stored != external_session_id)
            {
                return Err(mismatch("the stored binding names another session"));
            }
        }
        match host.inspect(process.pid, &process.start_identity) {
            Liveness::Exited | Liveness::Reused => return Ok(TerminateOutcome::NotRunning),
            Liveness::Unknown => {
                return Err(PoolError::Unverified(format!(
                    "antigravity: liveness of host pid {} is unknown",
                    process.pid
                )));
            }
            Liveness::Alive => {}
        }
        let held = held.ok_or_else(|| {
            PoolError::Unverified("antigravity: the live host has no record of the binding".into())
        })?;
        if !std::mem::replace(&mut held.retired, true) {
            let bytes = serde_json::to_vec(&bindings)
                .map_err(|error| PoolError::Launch(format!("antigravity: bindings: {error}")))?;
            write_durably(&bindings_path, &bytes)
                .map_err(|error| PoolError::Launch(format!("antigravity: bindings: {error}")))?;
        }
        if bindings.iter().any(|held| !held.retired) {
            return Ok(TerminateOutcome::Unbound);
        }
        stop(host, process, binding, self.grace).await
    }
}

/// `NotRunning` only once the exit is proven.
async fn stop(
    host: &dyn ProcessHost,
    process: HostRecord,
    binding: &SessionBinding,
    grace: Duration,
) -> Result<TerminateOutcome, PoolError> {
    let launch = SessionLaunch {
        pid: Some(process.pid),
        start_identity: Some(process.start_identity.clone()),
        ..in_process_launch("host".into(), binding)
    };
    if terminate_verified(host, &launch)? == TerminateOutcome::NotRunning {
        return Ok(TerminateOutcome::NotRunning);
    }
    if exited(host, &process, grace).await {
        return Ok(TerminateOutcome::NotRunning);
    }
    Err(PoolError::Unverified(format!(
        "antigravity: host pid {} did not exit after SIGTERM",
        process.pid
    )))
}

/// `HostProof::exited` for a borrowed host, which alone says what the process is.
async fn exited(host: &dyn ProcessHost, process: &HostRecord, grace: Duration) -> bool {
    let inspect = || host.inspect(process.pid, &process.start_identity);
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{Pid, PidfdFlags, pidfd_open};
        use tokio::io::{Interest, unix::AsyncFd};

        let pidfd = i32::try_from(process.pid)
            .ok()
            .and_then(Pid::from_raw)
            .and_then(|pid| pidfd_open(pid, PidfdFlags::empty()).ok());
        // Checked after opening, so the pidfd cannot name a process that took over the pid.
        if let Some(pidfd) = pidfd
            && inspect() == Liveness::Alive
        {
            #[allow(deprecated)]
            let Ok(watch) = AsyncFd::with_interest(pidfd, Interest::READABLE) else {
                return false;
            };
            return matches!(
                tokio::time::timeout(grace, watch.readable()).await,
                Ok(Ok(_))
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = grace;
    matches!(inspect(), Liveness::Exited | Liveness::Reused)
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, PoolError> {
    let failed =
        |error: String| PoolError::Launch(format!("antigravity: read {}: {error}", path.display()));
    match host_files::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| failed(error.to_string())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed(error.to_string())),
    }
}

impl Lifecycle for AbandonedHosts {
    fn retire_for_owner<'a>(
        &'a self,
        host: &'a dyn ProcessHost,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
        external_session_id: &'a str,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(self.retire(host, key, binding, external_session_id))
    }
}

#[cfg(all(test, unix))]
#[path = "lifecycle_tests.rs"]
mod tests;
