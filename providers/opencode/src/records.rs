//! A host's durable records: who it is, what it was started with, and which sessions it proved gone, also after it was stopped.

use super::host::read_own_file;
use super::*;

/// A session hold older than this has been settled by boot recovery or by the owner.
const TOMBSTONE_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// An idle host by its records alone.
pub(super) struct IdleHost {
    pub(super) slot: String,
    pub(super) uri: String,
}

pub(super) fn write_record(dir: &Path, record: &HostRecord) -> Result<(), PoolError> {
    let bytes = serde_json::to_vec(record)
        .map_err(|err| PoolError::Launch(format!("encoding host record: {err}")))?;
    write_durably(dir, HOST_FILE, &bytes)
}

/// Reads a host's record, refusing one that is incomplete or of another isolation version.
pub(super) fn read_record(dir: &Path) -> Result<HostRecord, PoolError> {
    let bytes = read_own_file(dir, HOST_FILE)?
        .ok_or_else(|| PoolError::Launch(format!("no host record in {}", dir.display())))?;
    serde_json::from_slice::<HostRecord>(&bytes)
        .map_err(|err| err.to_string())
        .and_then(|record| match record.isolation_version {
            HOST_ISOLATION_VERSION if record.agent_id.is_some() && record.worktree.is_none() => {
                Err("per-agent host names no worktree".to_owned())
            }
            HOST_ISOLATION_VERSION => Ok(record),
            found => Err(format!(
                "isolation version {found}, expected {HOST_ISOLATION_VERSION}"
            )),
        })
        .map_err(|reason| {
            tracing::warn!(
                code = "opencode_host_record_refused",
                dir = %dir.display(),
                %reason,
                "refusing an opencode host whose record is not usable"
            );
            PoolError::Launch(format!(
                "unusable host record in {}: {reason}",
                dir.display()
            ))
        })
}

/// Removes a host's private instance dir, control-socket dir, and any external shared runtime home.
pub(super) fn remove_instance(
    dir: Option<&Path>,
    socket_dir: Option<&Path>,
    shared_runtime_home: Option<&Path>,
) -> Option<std::io::Error> {
    dir.into_iter()
        .chain(socket_dir)
        .chain(shared_runtime_home)
        .filter_map(|dir| std::fs::remove_dir_all(dir).err())
        .find(|err| err.kind() != std::io::ErrorKind::NotFound)
}

/// Gives up a stopped host's folders; one that recorded an unbind keeps those records, the only proof that its sessions are gone.
pub(super) fn cleanup_host_instance(
    dir: &Path,
    socket_dir: Option<&Path>,
    shared_runtime_home: Option<&Path>,
    preserve_runtime_home: Option<&Path>,
) -> Option<std::io::Error> {
    let keep_dir = preserve_runtime_home.is_some_and(|rt| rt.starts_with(dir));
    let keep_shared = preserve_runtime_home
        .is_some_and(|rt| shared_runtime_home.is_some_and(|shared| rt.starts_with(shared)));
    if keep_dir {
        return socket_dir
            .and_then(|d| std::fs::remove_dir_all(d).err())
            .filter(|err| err.kind() != std::io::ErrorKind::NotFound);
    }
    let bury = holds_unbound(dir);
    if bury && let Err(err) = strip_to_tombstone(dir) {
        return Some(err);
    }
    remove_instance(
        (!bury).then_some(dir),
        socket_dir,
        (!keep_shared).then_some(shared_runtime_home).flatten(),
    )
}

pub(super) fn binding_matches_launch(
    stored: &StoredBinding,
    uri: &str,
    launch: &SessionLaunch,
) -> bool {
    stored.control_channel_uri.as_deref() == Some(uri)
        && stored.session_bind_token == launch.session_bind_token
        && stored
            .external_session_id
            .as_deref()
            .is_none_or(|id| id == launch.external_session_id)
}

impl OpenCodeLauncher {
    /// The instance folder and record of the host at `uri`; the record must name exactly this URI.
    pub(super) fn recorded_host(&self, uri: &str) -> Result<(PathBuf, HostRecord), PoolError> {
        let (_, instance_id) = parse_host_uri(uri)
            .ok_or_else(|| PoolError::Launch(format!("not an opencode host uri: {uri}")))?;
        let dir = self.config.state_dir.join(&instance_id);
        let record = read_record(&dir)?;
        match record.control_channel_uri == uri {
            true => Ok((dir, record)),
            false => Err(PoolError::Launch(format!(
                "host instance {instance_id} answers at another endpoint"
            ))),
        }
    }

    /// Whether `uri` names a host this daemon started for exactly this account and, per-agent, this agent.
    pub(super) fn owned_by(&self, uri: &str, account_key: &str, agent_id: Option<&str>) -> bool {
        self.recorded_host(uri).is_ok_and(|(_, record)| {
            record.account_key == account_key && record.agent_id.as_deref() == agent_id
        })
    }

    /// True only when the recorded process, by pid and start identity, is proven gone.
    pub(super) fn process_gone(&self, record: &HostRecord) -> bool {
        record.launcher.as_ref().is_some_and(|pid| {
            matches!(
                self.backend.liveness(pid),
                Liveness::Exited | Liveness::Reused
            )
        })
    }

    /// Whether the records in `dir` hold an unbind that `matches`; unreadable ones prove nothing.
    pub(super) fn recorded_unbind(
        &self,
        dir: &Path,
        matches: impl Fn(&StoredBinding) -> bool,
    ) -> bool {
        let _sidecar = self.sidecar.lock();
        match read_bindings_in_dir(dir) {
            Ok(held) => held.iter().any(|held| held.unbound && matches(held)),
            Err(error) => {
                tracing::warn!(code = "opencode_binding_record_unreadable", dir = %dir.display(), %error, "an opencode host's bindings cannot be read, so they prove nothing");
                false
            }
        }
    }

    /// Records the binding that `matches` as unbound; false when there is none. The caller proves that its session is gone.
    pub(super) fn mark_unbound(
        &self,
        dir: &Path,
        matches: impl Fn(&StoredBinding) -> bool,
    ) -> Result<bool, PoolError> {
        let _sidecar = self.sidecar.lock();
        let mut held = read_bindings_in_dir(dir)?;
        let Some(found) = held.iter_mut().find(|held| matches(held)) else {
            return Ok(false);
        };
        if !std::mem::replace(&mut found.unbound, true) {
            let bytes = serde_json::to_vec(&held)
                .map_err(|err| PoolError::Launch(format!("encoding bindings: {err}")))?;
            write_durably(dir, BINDINGS_FILE, &bytes)?;
        }
        Ok(true)
    }

    /// Finishes the teardown of a host whose process is gone: tokens go back to the account first, then its folders are given up.
    pub(super) fn settle_exited(&self, uri: &str) -> Result<(), PoolError> {
        let (endpoint, instance_id) = parse_host_uri(uri)
            .ok_or_else(|| PoolError::Launch(format!("not an opencode host uri: {uri}")))?;
        if !self.config.state_dir.join(&instance_id).exists() {
            return Ok(());
        }
        let (dir, record) = self.recorded_host(uri)?;
        let lease = match &record.account_home {
            Some(account_home) => self.oauth_leases.lease_record_for_runtime(
                account_home,
                &record.runtime_home,
                &instance_id,
                record.launcher.as_ref(),
            )?,
            None => None,
        };
        if lease.is_none() && is_tombstone(&dir) {
            return Ok(());
        }
        if !self.process_gone(&record) {
            return Err(PoolError::Unverified(format!(
                "opencode: host instance {instance_id} is not proven gone"
            )));
        }
        let deferred = match &lease {
            Some((lease, _)) => {
                self.oauth_leases.release_after_stop(lease)?
                    == oauth_lease::WriteBackOutcome::DeferredReloginActive
            }
            None => false,
        };
        let socket_dir = match &endpoint {
            Endpoint::Unix(sock) => sock.parent(),
            Endpoint::Tcp(_) => None,
        };
        let runtime_home = record.runtime_home.as_path();
        let shared =
            (record.agent_id.is_none() && !runtime_home.starts_with(&dir)).then_some(runtime_home);
        match cleanup_host_instance(&dir, socket_dir, shared, deferred.then_some(runtime_home)) {
            Some(err) => Err(PoolError::Launch(format!("removing host directory: {err}"))),
            None => Ok(()),
        }
    }

    /// Every instance folder that is not a tombstone; one whose record cannot be read is logged by [`read_record`] and left out.
    fn recorded_hosts(&self) -> Result<Vec<(PathBuf, HostRecord)>, PoolError> {
        Ok(instance_dirs(&self.config.state_dir)
            .map_err(|err| {
                PoolError::Launch(format!(
                    "listing {}: {err}",
                    self.config.state_dir.display()
                ))
            })?
            .into_iter()
            .filter(|dir| !is_tombstone(dir))
            .filter_map(|dir| read_record(&dir).ok().map(|record| (dir, record)))
            .collect())
    }

    /// Hosts of one agent each, on `account_key`, whose sessions are all gone: an earlier stop failed, or the daemon ended before it.
    pub(super) fn idle_hosts(&self, account_key: &str) -> Result<Vec<IdleHost>, PoolError> {
        Ok(self
            .recorded_hosts()?
            .into_iter()
            .filter(|(_, record)| record.account_key == account_key)
            .filter(|(dir, _)| {
                self.open_bindings_in_dir(dir)
                    .is_ok_and(|open| open.is_empty())
            })
            .filter_map(|(_, record)| {
                Some(IdleHost {
                    slot: agent_slot(account_key, record.agent_id.as_deref()?),
                    uri: record.control_channel_uri,
                })
            })
            .collect())
    }

    /// Another instance on `runtime_home` whose process is not proven gone.
    pub(super) fn other_host_on(
        &self,
        runtime_home: &Path,
        instance_id: &str,
    ) -> Result<Option<String>, PoolError> {
        let own = self.config.state_dir.join(instance_id);
        Ok(self
            .recorded_hosts()?
            .into_iter()
            .filter(|(dir, record)| *dir != own && record.runtime_home == runtime_home)
            .find(|(_, record)| !self.process_gone(record))
            .map(|(_, record)| record.control_channel_uri))
    }
}

/// The supervisor slot of a host that belongs to one agent.
pub(super) fn agent_slot(account_key: &str, agent_id: &str) -> String {
    format!("{account_key}\u{0}{agent_id}")
}

/// The folders in `state_dir` that hold a host record.
fn instance_dirs(state_dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    let entries = match std::fs::read_dir(state_dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(dirs),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let dir = entry.path();
        if entry.file_type()?.is_dir() && dir.join(HOST_FILE).exists() {
            dirs.push(dir);
        }
    }
    Ok(dirs)
}

fn is_record(name: &std::ffi::OsStr) -> bool {
    name == HOST_FILE || name == BINDINGS_FILE
}

/// Whether nothing but records is left in `dir`, so its host was torn down.
fn is_tombstone(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut entries| {
        entries.all(|entry| entry.is_ok_and(|entry| is_record(&entry.file_name())))
    })
}

fn holds_unbound(dir: &Path) -> bool {
    match read_bindings_in_dir(dir) {
        Ok(held) => held.iter().any(|held| held.unbound),
        Err(error) => {
            tracing::warn!(code = "opencode_binding_record_unreadable", dir = %dir.display(), %error, "a stopped host's bindings cannot be read; they are removed with it");
            false
        }
    }
}

fn strip_to_tombstone(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if is_record(&entry.file_name()) {
            continue;
        }
        match entry.file_type()?.is_dir() {
            true => std::fs::remove_dir_all(entry.path())?,
            false => std::fs::remove_file(entry.path())?,
        }
    }
    Ok(())
}

/// Removes the records of hosts that ended long ago.
pub(super) fn prune_tombstones(state_dir: &Path) {
    let old = |dir: &PathBuf| {
        std::fs::metadata(dir.join(BINDINGS_FILE))
            .and_then(|found| found.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > TOMBSTONE_AGE))
    };
    let pruned = instance_dirs(state_dir).and_then(|dirs| {
        dirs.iter()
            .filter(|dir| old(dir) && is_tombstone(dir))
            .try_for_each(std::fs::remove_dir_all)
    });
    if let Err(error) = pruned {
        tracing::warn!(code = "opencode_tombstones_not_pruned", %error, "could not remove the records of long-gone opencode hosts");
    }
}

#[cfg(all(test, unix))]
#[path = "records_tests.rs"]
mod tests;
