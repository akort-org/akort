//! Lets the owner free a session of an older build, whose host ran on the user's own login and is never adopted again.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_daemon_containment::process::{Liveness, ProcessHost, ProcfsHost};
use akort_daemon_kernel::Io;
use akort_providers::pool::{
    PoolError, SessionBinding, SessionKey, SessionLaunch, TerminateOutcome, in_process_launch,
    terminate_verified,
};
use akort_providers::provider::Lifecycle;
use akort_providers::shared_host::HostProof;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::{
    AcpConfig, BINDINGS_FILE, BindingRecord, HOST_FILE, HOSTS_DIR, HostRecord, dir_of,
    session_slot, shared_slot, write_durably,
};

/// A retired record is marked, not deleted, so a retirement cut off by a crash can be repeated.
#[derive(Serialize, Deserialize)]
struct OldBinding {
    #[serde(flatten)]
    record: BindingRecord,
    #[serde(default)]
    retired: bool,
}

pub(crate) struct UnisolatedHosts {
    /// `None` without a state dir, where no host can exist.
    root: Option<PathBuf>,
    /// One retirement at a time: each rewrites the host's whole binding file.
    retiring: tokio::sync::Mutex<()>,
}

impl UnisolatedHosts {
    pub(crate) fn new(state_dir: Option<&Path>, adapter_key: &str) -> Self {
        Self {
            root: state_dir.map(|dir| dir.join(HOSTS_DIR).join(adapter_key)),
            retiring: tokio::sync::Mutex::new(()),
        }
    }

    /// The host folder `binding` names, only when it is an unisolated one that `key` may own.
    fn host_dir(&self, key: &SessionKey, binding: &SessionBinding) -> Option<PathBuf> {
        let dir = dir_of(binding.control_channel_uri.as_deref()?)?;
        let root = self.root.as_ref()?;
        [shared_slot(&key.account_key), session_slot(key)]
            .iter()
            .filter_map(|slot| dir.strip_prefix(root.join(slot)).ok())
            .any(|instance| instance.components().count() == 1)
            .then_some(dir)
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
        let dir = self
            .host_dir(key, binding)
            .ok_or_else(|| mismatch("the binding names no unisolated host of this account"))?;
        let _one_at_a_time = self.retiring.lock().await;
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
        stop(host, process, binding).await
    }
}

/// `NotRunning` only once the exit is proven.
async fn stop(
    host: &dyn ProcessHost,
    process: HostRecord,
    binding: &SessionBinding,
) -> Result<TerminateOutcome, PoolError> {
    let launch = SessionLaunch {
        pid: Some(process.pid),
        start_identity: Some(process.start_identity.clone()),
        ..in_process_launch("host".into(), binding)
    };
    if terminate_verified(host, &launch)? == TerminateOutcome::NotRunning {
        return Ok(TerminateOutcome::NotRunning);
    }
    let proof = HostProof {
        host: Arc::new(ProcfsHost),
        pid: process.pid,
        start_identity: process.start_identity,
        grace: AcpConfig::default().term_grace,
    };
    if proof.exited().await {
        return Ok(TerminateOutcome::NotRunning);
    }
    Err(PoolError::Unverified(format!(
        "antigravity: host pid {} did not exit after SIGTERM",
        process.pid
    )))
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, PoolError> {
    let failed =
        |error: String| PoolError::Launch(format!("antigravity: read {}: {error}", path.display()));
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| failed(error.to_string())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed(error.to_string())),
    }
}

impl Lifecycle for UnisolatedHosts {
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
